use crate::ipc_client::{IpcError, NamedPipeClient, ServiceClient};
use spacemeter_core::ntfs::volume::{to_wide_null, OwnedHandle};
use spacemeter_core::SystemSettings;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use windows::core::PCWSTR;
use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

/// Outcome of saving system-level configuration (either direct as Admin or via targeted UAC).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyOutcome {
    SavedDirect,
    SavedElevated,
}

/// Dependency-inverted boundary for invoking targeted Windows UAC elevation on `SystemSettings`.
pub trait UacElevationRunner: Send + Sync {
    /// Launches an elevated one-shot helper applying the TOML payload at `payload_path` to `pipe_name`.
    fn run_elevated_apply(&self, payload_path: &Path, pipe_name: &str) -> Result<(), IpcError>;
}

/// Native Windows UAC elevator calling `ShellExecuteExW("runas")` on the current `spacemeter-ui.exe`.
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsUacElevator;

impl UacElevationRunner for WindowsUacElevator {
    fn run_elevated_apply(&self, payload_path: &Path, pipe_name: &str) -> Result<(), IpcError> {
        let exe = std::env::current_exe().map_err(|e| IpcError::Protocol(e.to_string()))?;
        let verb_w = to_wide_null("runas");
        let file_w = to_wide_null(&exe.to_string_lossy());
        let params = format!("--apply-system-config \"{}\" --pipe \"{}\"", payload_path.display(), pipe_name);
        let params_w = to_wide_null(&params);
        let mut info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS,
            lpVerb: PCWSTR(verb_w.as_ptr()),
            lpFile: PCWSTR(file_w.as_ptr()),
            lpParameters: PCWSTR(params_w.as_ptr()),
            nShow: SW_HIDE.0,
            ..Default::default()
        };
        unsafe {
            ShellExecuteExW(&mut info).map_err(|e| IpcError::AccessDenied(format!("UAC cancelled or failed: {e}")))?;
        }
        if info.hProcess.is_invalid() || info.hProcess.0.is_null() {
            return Err(IpcError::AccessDenied("elevated helper did not start".to_string()));
        }
        let proc_guard = OwnedHandle(info.hProcess);
        let _ = unsafe { WaitForSingleObject(proc_guard.0, INFINITE) };
        let mut exit_code = 1u32;
        let _ = unsafe { GetExitCodeProcess(proc_guard.0, &mut exit_code) };
        if exit_code == 0 {
            Ok(())
        } else {
            Err(IpcError::AccessDenied(format!("elevated update failed with exit code {exit_code}")))
        }
    }
}

/// Saves `SystemSettings`: tries direct IPC first, falling back cleanly to targeted UAC only on `AccessDenied`.
pub fn save_system_settings_selective<C: ServiceClient, E: UacElevationRunner>(
    client: &C,
    pipe_name: &str,
    settings: &SystemSettings,
    elevator: &E,
) -> Result<ApplyOutcome, IpcError> {
    match client.update_system_config(settings.clone()) {
        Ok(()) => Ok(ApplyOutcome::SavedDirect),
        Err(IpcError::AccessDenied(_)) => {
            let tmp_path = write_temp_system_config(settings)?;
            let res = elevator.run_elevated_apply(&tmp_path, pipe_name);
            let _ = std::fs::remove_file(&tmp_path);
            res.map(|()| ApplyOutcome::SavedElevated)
        }
        Err(other) => Err(other),
    }
}

/// Headless entrypoint run by the elevated child (`spacemeter-ui --apply-system-config <path> --pipe <pipe>`).
pub fn apply_system_config_file(payload_path: &Path, pipe_name: &str) -> Result<(), IpcError> {
    let raw = std::fs::read_to_string(payload_path).map_err(|e| IpcError::Protocol(format!("read payload failed: {e}")))?;
    let settings: SystemSettings = toml::from_str(&raw).map_err(|e| IpcError::Protocol(format!("invalid system config TOML: {e}")))?;
    let client = NamedPipeClient::new(pipe_name);
    let res = client.update_system_config(settings);
    let _ = std::fs::remove_file(payload_path);
    res
}

fn write_temp_system_config(settings: &SystemSettings) -> Result<PathBuf, IpcError> {
    let body = toml::to_string_pretty(settings).map_err(|e| IpcError::Protocol(e.to_string()))?;
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let path = std::env::temp_dir().join(format!("spacemeter_syscfg_{}_{}.toml", std::process::id(), ts));
    std::fs::write(&path, body).map_err(|e| IpcError::Protocol(e.to_string()))?;
    Ok(path)
}
