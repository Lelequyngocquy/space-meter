use crate::idle::WindowsIdleDetector;
use crate::pipe_server::{PipeServer, ServiceRuntime};
use crate::scheduler::MultiVolumeScheduler;
use spacemeter_core::ipc::DEFAULT_PIPE_NAME;
use spacemeter_core::{
    default_config_path, default_data_dir, default_rules_path, enumerate_fixed_ntfs_volumes, AppConfig,
    BackgroundPriorityGuard, CoreError, NtfsBackend, PathExcluder, Result, RootCauseMatcher, SemVer, Storage,
    SystemCurlTransport, UpdateManager, DEFAULT_MANIFEST_URL,
};
use std::ffi::OsString;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use windows_service::service::{
    ServiceAccess, ServiceControl, ServiceControlAccept, ServiceErrorControl, ServiceExitCode, ServiceInfo,
    ServiceStartType, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};

/// Canonical Windows Service identifier registered with SCM.
pub const SERVICE_NAME: &str = "SpaceMeterService";
/// Display name shown in Windows Services (`services.msc`).
pub const SERVICE_DISPLAY_NAME: &str = "SpaceMeter Background Monitor";

define_windows_service!(ffi_service_main, windows_service_main);

/// Starts the Windows Service Control Manager dispatcher.
pub fn run_service_dispatcher() -> Result<()> {
    service_dispatcher::start(SERVICE_NAME, ffi_service_main).map_err(|e| CoreError::Storage(format!("SCM start failed: {e}")))
}

/// Registers `SpaceMeterService` under `LocalSystem` with Automatic (Delayed Start) (requires Admin).
pub fn install_service() -> Result<()> {
    let exe_path = std::env::current_exe()?;
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)
        .map_err(|e| CoreError::Storage(format!("SCM open failed (run PowerShell as Administrator): {e:?}")))?;
    let info = ServiceInfo {
        name: OsString::from(SERVICE_NAME),
        display_name: OsString::from(SERVICE_DISPLAY_NAME),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: exe_path,
        launch_arguments: vec![OsString::from("--service")],
        dependencies: vec![],
        account_name: None,
        account_password: None,
    };
    let svc = manager.create_service(&info, ServiceAccess::CHANGE_CONFIG).map_err(|e| CoreError::Storage(format!("service install failed: {e}")))?;
    let _ = svc.set_description("Ultra-low overhead NTFS storage delta & root-cause background monitor.");
    let _ = svc.set_delayed_auto_start(true);
    Ok(())
}

/// Stops and removes `SpaceMeterService` cleanly from Windows SCM (requires Admin).
pub fn uninstall_service() -> Result<()> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .map_err(|e| CoreError::Storage(format!("SCM open failed (run PowerShell as Administrator): {e:?}")))?;
    let svc = manager
        .open_service(SERVICE_NAME, ServiceAccess::STOP | ServiceAccess::DELETE | ServiceAccess::QUERY_STATUS)
        .map_err(|e| CoreError::Storage(format!("service open failed: {e}")))?;
    let _ = svc.stop();
    svc.delete().map_err(|e| CoreError::Storage(format!("service delete failed: {e}")))?;
    Ok(())
}

/// Runs the SpaceMeter background engine + Named Pipe server until `stop_flag` is raised.
pub fn run_service_loop(stop_flag: Arc<AtomicBool>, pipe_name: &str) -> Result<()> {
    let wake = Arc::new((Mutex::new(false), Condvar::new()));
    run_service_loop_with_wake(stop_flag, wake, pipe_name)
}

/// Event-driven background collector loop sleeping on a `Condvar` (zero 1s CPU polling, off-lock updater).
pub fn run_service_loop_with_wake(stop_flag: Arc<AtomicBool>, stop_wake: Arc<(Mutex<bool>, Condvar)>, pipe_name: &str) -> Result<()> {
    let data_dir = default_data_dir();
    let current_ver = SemVer::parse(env!("CARGO_PKG_VERSION")).unwrap_or(SemVer { major: 0, minor: 1, patch: 0 });
    let mut updater = UpdateManager::new(SystemCurlTransport, DEFAULT_MANIFEST_URL, current_ver, &data_dir);
    if updater.launch_verified_installer_if_pending().ok().flatten().is_some() {
        return Ok(());
    }
    let db_path = data_dir.join("spacemeter.db");
    let config_path = default_config_path();
    let config = AppConfig::load_or_default(&config_path);
    let (matcher, _) = RootCauseMatcher::load_with_user_toml(&default_rules_path());
    let drives: Vec<String> = enumerate_fixed_ntfs_volumes()?.into_iter().map(|v| v.drive_letter).collect();
    let storage = Storage::open(&db_path)?;
    let scheduler = MultiVolumeScheduler::new(NtfsBackend::new(), WindowsIdleDetector, storage, config, PathExcluder::with_default_data_dir(), matcher, drives)
        .with_windows_power_aware();
    let runtime = Arc::new(ServiceRuntime::new(scheduler, config_path));
    runtime.prime_cached_status();
    let server = Arc::new(PipeServer::new(pipe_name, stop_flag.clone()));
    let pipe_server_ref = server.clone();
    let runtime_pipe = runtime.clone();
    let pipe_thread = thread::spawn(move || {
        let _ = pipe_server_ref.serve(runtime_pipe);
    });
    {
        let _bg_guard = BackgroundPriorityGuard::enter_thread_background();
        let mut sched = runtime.scheduler.lock().unwrap();
        if let Err(e) = sched.ensure_baselines(unix_now()) {
            eprintln!("spacemeter-service: ensure_baselines failed: {e}");
        }
    }
    let (wake_lock, wake_cvar) = &*stop_wake;
    while !stop_flag.load(Ordering::SeqCst) {
        let watchdog_secs = runtime.current_watchdog_secs();
        let stopped = wake_lock.lock().unwrap();
        if *stopped || stop_flag.load(Ordering::SeqCst) {
            break;
        }
        let (guard, _) = wake_cvar.wait_timeout(stopped, Duration::from_secs(watchdog_secs)).unwrap();
        if *guard || stop_flag.load(Ordering::SeqCst) {
            break;
        }
        drop(guard);
        let now = unix_now();
        let tick_res = {
            let _bg_guard = BackgroundPriorityGuard::enter_thread_background();
            runtime.scheduler.lock().unwrap().tick(now)
        };
        match tick_res {
            Ok(report) => runtime.push_alerts(report.alerts),
            Err(e) => eprintln!("spacemeter-service: tick failed: {e}"),
        }
        let update_mode = runtime.current_auto_update_mode();
        let _ = updater.check_and_stage(update_mode, now);
    }
    server.signal_stop();
    let _ = pipe_thread.join();
    Ok(())
}

fn windows_service_main(_args: Vec<OsString>) {
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_wake = Arc::new((Mutex::new(false), Condvar::new()));
    let handler_stop = stop_flag.clone();
    let handler_wake = stop_wake.clone();
    let Ok(status_handle) = service_control_handler::register(SERVICE_NAME, move |control| match control {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            handler_stop.store(true, Ordering::SeqCst);
            let (lock, cvar) = &*handler_wake;
            if let Ok(mut stopped) = lock.lock() {
                *stopped = true;
                cvar.notify_all();
            }
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    }) else {
        return;
    };
    let _ = status_handle.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::Running,
        controls_accepted: ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint: Duration::default(),
        process_id: None,
    });
    let _ = run_service_loop_with_wake(stop_flag, stop_wake, DEFAULT_PIPE_NAME);
    let _ = status_handle.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::Stopped,
        controls_accepted: ServiceControlAccept::empty(),
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint: Duration::default(),
        process_id: None,
    });
}

fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}
