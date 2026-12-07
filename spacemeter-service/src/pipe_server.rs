use crate::idle::IdleDetector;
use crate::scheduler::MultiVolumeScheduler;
use spacemeter_core::ipc::{read_frame_handle, write_frame_handle, IpcRequest, IpcResponse, ServiceStatusDto, VolumeStatusDto};
use spacemeter_core::ntfs::volume::{to_wide_null, OwnedHandle};
use spacemeter_core::{
    current_process_memory_bytes, normalize_drive_letter, AlertEvent, AppConfig, AutoUpdateMode, CoreError, Result,
    Storage, VolumeBackend,
};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{GetLastError, LocalFree, BOOL, ERROR_PIPE_CONNECTED, HANDLE, HLOCAL, INVALID_HANDLE_VALUE};
use windows::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
use windows::Win32::Security::{
    CheckTokenMembership, CreateWellKnownSid, RevertToSelf, WinBuiltinAdministratorsSid, PSECURITY_DESCRIPTOR,
    SECURITY_ATTRIBUTES, SECURITY_MAX_SID_SIZE, TOKEN_QUERY,
};
use windows::Win32::Storage::FileSystem::{CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_NONE, OPEN_EXISTING, PIPE_ACCESS_DUPLEX};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, ImpersonateNamedPipeClient, PIPE_READMODE_BYTE,
    PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows::Win32::System::Threading::{GetCurrentThread, OpenThreadToken};

/// SDDL granting full access to SYSTEM + Admins and read/write pipe access to Authenticated Users.
const PIPE_SDDL: &str = "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;AU)";
const MAX_BUFFERED_ALERTS: usize = 128;

/// Shared thread-safe service state bridging the scheduler loop and Named Pipe server.
pub struct ServiceRuntime<B: VolumeBackend, I: IdleDetector> {
    pub scheduler: Mutex<MultiVolumeScheduler<B, I>>,
    read_storage: Option<Mutex<Storage>>,
    pub config_path: PathBuf,
    cached_config: Mutex<AppConfig>,
    cached_status: Mutex<Option<ServiceStatusDto>>,
    config_rev: AtomicU64,
    ignore_rev: AtomicU64,
    alerts: Mutex<VecDeque<AlertEvent>>,
}

impl<B: VolumeBackend, I: IdleDetector> ServiceRuntime<B, I> {
    /// Wraps a scheduler and its config file path for concurrent IPC + tick access (with a dedicated WAL read-only connection).
    pub fn new(scheduler: MultiVolumeScheduler<B, I>, config_path: PathBuf) -> Self {
        let initial_cfg = scheduler.config().clone();
        let read_storage = scheduler.storage().db_path().and_then(|p| Storage::open_read_only(p).ok()).map(Mutex::new);
        Self {
            scheduler: Mutex::new(scheduler),
            read_storage,
            config_path,
            cached_config: Mutex::new(initial_cfg),
            cached_status: Mutex::new(None),
            config_rev: AtomicU64::new(1),
            ignore_rev: AtomicU64::new(1),
            alerts: Mutex::new(VecDeque::new()),
        }
    }

    /// Returns the active watchdog interval without locking the scheduler mutex.
    pub fn current_watchdog_secs(&self) -> u64 {
        self.cached_config.lock().unwrap().system.watchdog_interval_secs.max(5)
    }

    /// Returns the active auto-update mode without locking the scheduler mutex.
    pub fn current_auto_update_mode(&self) -> AutoUpdateMode {
        self.cached_config.lock().unwrap().user.auto_update_mode
    }

    fn with_read_storage<T, F: FnOnce(&Storage) -> Result<T>>(&self, f: F) -> Result<T> {
        if let Some(ref ro) = self.read_storage {
            let guard = ro.lock().unwrap();
            return f(&guard);
        }
        let sched = self.scheduler.lock().unwrap();
        f(sched.storage())
    }

    /// Pre-populates `cached_status` from existing DB volumes before startup baseline maintenance runs.
    pub fn prime_cached_status(&self) {
        if let Ok(sched) = self.scheduler.try_lock() {
            if let Ok(dto) = Self::build_status_dto(&sched, self.config_rev.load(Ordering::Relaxed), self.ignore_rev.load(Ordering::Relaxed)) {
                if !dto.volumes.is_empty() {
                    *self.cached_status.lock().unwrap() = Some(dto);
                }
            }
        }
    }

    fn build_status_dto(sched: &MultiVolumeScheduler<B, I>, config_rev: u64, ignore_rev: u64) -> Result<ServiceStatusDto> {
        let (ws, peak) = current_process_memory_bytes();
        let vols = sched.storage().list_volumes()?;
        let mut dto_vols = Vec::with_capacity(vols.len());
        for vol in vols {
            let (files, directories, cached_alloc, estimated_entries) = sched.storage().fast_volume_stats(vol.volume_id)?;
            let snap = sched.storage().latest_snapshot(vol.volume_id)?;
            let (last_delta_id, _, _) = sched.storage().history_cursors(vol.volume_id)?;
            let total_bytes = snap.as_ref().map(|s| s.total_bytes).unwrap_or(0);
            let free_bytes = snap.as_ref().map(|s| s.free_bytes).unwrap_or(0);
            let allocated_bytes = if cached_alloc > 0 { cached_alloc } else { total_bytes.saturating_sub(free_bytes) };
            dto_vols.push(VolumeStatusDto {
                drive_letter: vol.drive_letter,
                last_usn: vol.last_usn,
                last_sync_ts: vol.last_sync_ts,
                files,
                directories,
                estimated_entries,
                allocated_bytes,
                total_bytes,
                free_bytes,
                last_hidden_delta_bytes: snap.as_ref().map(|s| s.hidden_delta_bytes).unwrap_or(0),
                last_delta_id,
            });
        }
        Ok(ServiceStatusDto {
            paused: sched.is_paused(),
            db_size_bytes: sched.storage().db_size_bytes()?,
            working_set_bytes: ws,
            peak_ram_bytes: peak,
            volumes: dto_vols,
            config_rev,
            ignore_rev,
        })
    }

    fn try_lock_scheduler_briefly(&self, max_wait: Duration) -> Option<MutexGuard<'_, MultiVolumeScheduler<B, I>>> {
        let deadline = Instant::now() + max_wait;
        loop {
            if let Ok(guard) = self.scheduler.try_lock() {
                return Some(guard);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    /// Pushes newly fired alerts into the bounded in-memory ring buffer for Tray/UI polling.
    pub fn push_alerts(&self, new_alerts: Vec<AlertEvent>) {
        if new_alerts.is_empty() {
            return;
        }
        let mut queue = self.alerts.lock().unwrap();
        for alert in new_alerts {
            if queue.len() >= MAX_BUFFERED_ALERTS {
                queue.pop_front();
            }
            queue.push_back(alert);
        }
    }

    /// Dispatches a single IPC request while enforcing the 2-tier Admin ACL policy.
    pub fn handle_request(&self, req: IpcRequest, client_is_admin: bool) -> IpcResponse {
        if req.requires_admin() && !client_is_admin {
            return IpcResponse::AccessDenied("administrator privileges required for system configuration changes".to_string());
        }
        match self.dispatch_authorized(req) {
            Ok(resp) => resp,
            Err(err) => IpcResponse::Error(err.to_string()),
        }
    }

    fn dispatch_authorized(&self, req: IpcRequest) -> Result<IpcResponse> {
        let now = unix_now();
        match req {
            IpcRequest::Ping => Ok(IpcResponse::Pong { version: env!("CARGO_PKG_VERSION").to_string() }),
            IpcRequest::GetStatus => {
                let (ws, peak) = current_process_memory_bytes();
                let cfg_rev = self.config_rev.load(Ordering::Relaxed);
                let ign_rev = self.ignore_rev.load(Ordering::Relaxed);
                let Some(sched) = self.try_lock_scheduler_briefly(Duration::from_millis(150)) else {
                    if let Some(mut cached) = self.cached_status.lock().unwrap().clone() {
                        cached.working_set_bytes = ws;
                        cached.peak_ram_bytes = peak;
                        cached.config_rev = cfg_rev;
                        cached.ignore_rev = ign_rev;
                        return Ok(IpcResponse::Status(cached));
                    }
                    return Ok(IpcResponse::Status(ServiceStatusDto {
                        paused: false,
                        db_size_bytes: 0,
                        working_set_bytes: ws,
                        peak_ram_bytes: peak,
                        volumes: Vec::new(),
                        config_rev: cfg_rev,
                        ignore_rev: ign_rev,
                    }));
                };
                let dto = Self::build_status_dto(&sched, cfg_rev, ign_rev)?;
                if !dto.volumes.is_empty() {
                    *self.cached_status.lock().unwrap() = Some(dto.clone());
                }
                Ok(IpcResponse::Status(dto))
            }
            IpcRequest::QueryInterval { drive, range, folder_limit, file_limit } => {
                let norm = normalize_drive_letter(&drive);
                let report = self.with_read_storage(|st| {
                    let vol = st.get_volume_by_drive(&norm)?.ok_or_else(|| CoreError::VolumeNotFound(norm.clone()))?;
                    st.query_interval(vol.volume_id, range, folder_limit, file_limit)
                })?;
                Ok(IpcResponse::Interval(report))
            }
            IpcRequest::QueryTimeline { drive, range, bucket_count } => {
                let norm = normalize_drive_letter(&drive);
                let buckets = self.with_read_storage(|st| {
                    let vol = st.get_volume_by_drive(&norm)?.ok_or_else(|| CoreError::VolumeNotFound(norm.clone()))?;
                    st.query_timeline(vol.volume_id, range, bucket_count)
                })?;
                Ok(IpcResponse::Timeline(buckets))
            }
            IpcRequest::QueryFolderLevel { drive, parent_path, range, bucket_count } => {
                let norm = normalize_drive_letter(&drive);
                let report = self.with_read_storage(|st| {
                    let vol = st.get_volume_by_drive(&norm)?.ok_or_else(|| CoreError::VolumeNotFound(norm.clone()))?;
                    st.query_folder_level(vol.volume_id, &parent_path, range, bucket_count)
                })?;
                Ok(IpcResponse::FolderLevel(Box::new(report)))
            }
            IpcRequest::QueryLevelPatch { drive, query } => {
                let norm = normalize_drive_letter(&drive);
                let patch = self.with_read_storage(|st| {
                    let vol = st.get_volume_by_drive(&norm)?.ok_or_else(|| CoreError::VolumeNotFound(norm.clone()))?;
                    st.query_level_patch(vol.volume_id, query)
                })?;
                Ok(IpcResponse::LevelPatch(patch))
            }
            IpcRequest::QueryExportContext { drive, query } => {
                let norm = normalize_drive_letter(&drive);
                let payload = self.with_read_storage(|st| {
                    let vol = st.get_volume_by_drive(&norm)?.ok_or_else(|| CoreError::VolumeNotFound(norm.clone()))?;
                    st.query_export_context(vol.volume_id, &query)
                })?;
                Ok(IpcResponse::ExportContext(Box::new(payload)))
            }
            IpcRequest::TriggerSync { drive, exact } => {
                let mut sched = self.scheduler.lock().unwrap();
                let (summary, alerts) = sched.trigger_live_sync(&drive, exact, now)?;
                drop(sched);
                self.push_alerts(alerts);
                Ok(IpcResponse::SyncDone(summary))
            }
            IpcRequest::TriggerConfirm { drive, path } => {
                let mut sched = self.scheduler.lock().unwrap();
                let summary = sched.trigger_confirm(&drive, path.as_deref(), now)?;
                Ok(IpcResponse::ConfirmDone(summary))
            }
            IpcRequest::SetPaused { paused } => {
                self.scheduler.lock().unwrap().set_paused(paused);
                Ok(IpcResponse::Ok)
            }
            IpcRequest::ListIgnoreRules => {
                let rules = self.with_read_storage(|st| st.list_active_ignore_rules(now))?;
                Ok(IpcResponse::IgnoreRules(rules))
            }
            IpcRequest::AddIgnoreRule { pattern, ttl_secs } => {
                let mut sched = self.scheduler.lock().unwrap();
                sched.storage_mut().add_ignore_rule(&pattern, now, ttl_secs)?;
                self.ignore_rev.fetch_add(1, Ordering::Relaxed);
                Ok(IpcResponse::Ok)
            }
            IpcRequest::RemoveIgnoreRule { pattern } => {
                let mut sched = self.scheduler.lock().unwrap();
                let _ = sched.storage_mut().remove_ignore_rule(&pattern)?;
                self.ignore_rev.fetch_add(1, Ordering::Relaxed);
                Ok(IpcResponse::Ok)
            }
            IpcRequest::GetConfig => Ok(IpcResponse::Config(self.cached_config.lock().unwrap().clone())),
            IpcRequest::UpdateUserConfig { settings } => {
                let mut sched = self.scheduler.lock().unwrap();
                let mut cfg = sched.config().clone();
                cfg.user = settings;
                cfg.save(&self.config_path)?;
                *self.cached_config.lock().unwrap() = cfg.clone();
                sched.set_config(cfg);
                self.config_rev.fetch_add(1, Ordering::Relaxed);
                Ok(IpcResponse::Ok)
            }
            IpcRequest::UpdateSystemConfig { settings } => {
                let mut sched = self.scheduler.lock().unwrap();
                let mut cfg = sched.config().clone();
                cfg.system = settings;
                cfg.save(&self.config_path)?;
                *self.cached_config.lock().unwrap() = cfg.clone();
                sched.set_config(cfg);
                self.config_rev.fetch_add(1, Ordering::Relaxed);
                Ok(IpcResponse::Ok)
            }
            IpcRequest::PollAlerts { since_id } => {
                let queue = self.alerts.lock().unwrap();
                let matching: Vec<AlertEvent> = queue.iter().filter(|a| a.id > since_id).cloned().collect();
                Ok(IpcResponse::Alerts(matching))
            }
        }
    }
}

struct OwnedSecurityDescriptor(PSECURITY_DESCRIPTOR);

impl Drop for OwnedSecurityDescriptor {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            unsafe {
                let _ = LocalFree(HLOCAL(self.0.0));
            }
        }
    }
}

fn build_pipe_security_descriptor() -> Result<OwnedSecurityDescriptor> {
    let sddl_w = to_wide_null(PIPE_SDDL);
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(sddl_w.as_ptr()), SDDL_REVISION_1, &mut sd, None)
            .map_err(|e| CoreError::Io(std::io::Error::from_raw_os_error(e.code().0)))?;
    }
    Ok(OwnedSecurityDescriptor(sd))
}

/// Checks via Windows kernel token impersonation whether the connected pipe client is an Administrator.
fn is_pipe_client_admin(pipe_handle: HANDLE) -> bool {
    let Ok(()) = (unsafe { ImpersonateNamedPipeClient(pipe_handle) }) else { return false; };
    let mut token = HANDLE::default();
    let token_res = unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut token) };
    let _ = unsafe { RevertToSelf() };
    if token_res.is_err() {
        return false;
    }
    let _token_guard = OwnedHandle(token);
    let mut sid_buf = vec![0u8; SECURITY_MAX_SID_SIZE as usize];
    let mut sid_size = sid_buf.len() as u32;
    let sid_ptr = windows::Win32::Security::PSID(sid_buf.as_mut_ptr() as *mut c_void);
    if unsafe { CreateWellKnownSid(WinBuiltinAdministratorsSid, None, sid_ptr, &mut sid_size).is_err() } {
        return false;
    }
    let mut is_member = BOOL(0);
    if unsafe { CheckTokenMembership(token, sid_ptr, &mut is_member).is_err() } {
        return false;
    }
    is_member.as_bool()
}

/// Blocking Named Pipe server handling SpaceMeter IPC clients with kernel ACL enforcement.
pub struct PipeServer {
    pipe_name: String,
    stop_flag: Arc<AtomicBool>,
}

impl PipeServer {
    /// Creates a new Named Pipe server bound to `pipe_name` and a shared stop signal.
    pub fn new(pipe_name: impl Into<String>, stop_flag: Arc<AtomicBool>) -> Self {
        Self { pipe_name: pipe_name.into(), stop_flag }
    }

    /// Signals the accept loop to stop and unblocks any pending `ConnectNamedPipe`.
    pub fn signal_stop(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        let wide = to_wide_null(&self.pipe_name);
        if let Ok(h) = unsafe { CreateFileW(PCWSTR(wide.as_ptr()), 0x8000_0000 | 0x4000_0000, FILE_SHARE_NONE, None, OPEN_EXISTING, FILE_FLAGS_AND_ATTRIBUTES(0), None) } {
            drop(OwnedHandle(h));
        }
    }

    /// Runs the multi-instance pipe accept loop with zero gap between client connections.
    pub fn serve<B: VolumeBackend + 'static, I: IdleDetector + 'static>(&self, runtime: Arc<ServiceRuntime<B, I>>) -> Result<()> {
        let sd = build_pipe_security_descriptor()?;
        let pipe_w = to_wide_null(&self.pipe_name);
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0.0,
            bInheritHandle: BOOL(0),
        };
        let mut current = create_pipe_instance(&pipe_w, &sa)?;
        while !self.stop_flag.load(Ordering::SeqCst) {
            let connected = match unsafe { ConnectNamedPipe(current.0, None) } {
                Ok(()) => true,
                Err(_) => unsafe { GetLastError() == ERROR_PIPE_CONNECTED },
            };
            if !connected || self.stop_flag.load(Ordering::SeqCst) {
                let _ = unsafe { DisconnectNamedPipe(current.0) };
                break;
            }
            let next_instance = create_pipe_instance(&pipe_w, &sa)?;
            let client_handle = std::mem::replace(&mut current, next_instance);
            let rt = runtime.clone();
            thread::spawn(move || {
                let req: Result<IpcRequest> = read_frame_handle(client_handle.0);
                if let Ok(request) = req {
                    let is_admin = is_pipe_client_admin(client_handle.0);
                    let resp = rt.handle_request(request, is_admin);
                    let _ = write_frame_handle(client_handle.0, &resp);
                }
                let _ = unsafe { DisconnectNamedPipe(client_handle.0) };
                drop(client_handle);
            });
        }
        Ok(())
    }
}

fn create_pipe_instance(pipe_w: &[u16], sa: &SECURITY_ATTRIBUTES) -> Result<OwnedHandle> {
    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(pipe_w.as_ptr()),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            PIPE_UNLIMITED_INSTANCES,
            65_536,
            65_536,
            0,
            Some(sa),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(CoreError::Io(std::io::Error::last_os_error()));
    }
    Ok(OwnedHandle(handle))
}

fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}
