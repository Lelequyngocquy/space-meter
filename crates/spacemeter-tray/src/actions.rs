use crate::toast::{parse_action_uri, ToastAction};
use spacemeter_core::ipc::{IpcClient, IpcRequest, IpcResponse};
use spacemeter_core::ntfs::volume::to_wide_null;
use spacemeter_core::{AlertEvent, CoreError, Result};
use std::path::PathBuf;
use std::process::Command;
use windows::core::PCWSTR;
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, SetForegroundWindow, ShowWindow, SW_RESTORE};

/// Parameters passed when opening or focusing the on-demand `spacemeter-ui` process.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UiLaunchRequest {
    pub open_settings: bool,
    pub focus_drive: Option<String>,
    pub focus_path: Option<String>,
}

/// Abstraction for spawning or focusing `spacemeter-ui` (enables deterministic testing).
pub trait UiLauncher: Send + Sync {
    /// Launches `spacemeter-ui` or restores an already-open window to foreground.
    fn launch_or_focus(&self, req: &UiLaunchRequest) -> Result<()>;
}

/// Native Windows UI launcher that focuses an existing SpaceMeter window or spawns `spacemeter-ui.exe`.
#[derive(Debug, Default, Clone)]
pub struct WindowsUiLauncher;

impl UiLauncher for WindowsUiLauncher {
    fn launch_or_focus(&self, req: &UiLaunchRequest) -> Result<()> {
        if !req.open_settings && req.focus_path.is_none() {
            let title_w = to_wide_null("SpaceMeter");
            if let Ok(hwnd) = unsafe { FindWindowW(None, PCWSTR(title_w.as_ptr())) } {
                if !hwnd.0.is_null() {
                    unsafe {
                        let _ = ShowWindow(hwnd, SW_RESTORE);
                        let _ = SetForegroundWindow(hwnd);
                    }
                    return Ok(());
                }
            }
        }
        let ui_exe = resolve_ui_executable();
        let mut cmd = Command::new(ui_exe);
        if req.open_settings {
            cmd.arg("--settings");
        }
        if let Some(drive) = &req.focus_drive {
            cmd.args(["--drive", drive]);
        }
        if let Some(path) = &req.focus_path {
            cmd.args(["--path", path]);
        }
        let _ = cmd.spawn()?;
        Ok(())
    }
}

fn resolve_ui_executable() -> PathBuf {
    if let Ok(curr) = std::env::current_exe() {
        if let Some(dir) = curr.parent() {
            let sibling = dir.join("spacemeter-ui.exe");
            if sibling.exists() {
                return sibling;
            }
        }
    }
    PathBuf::from("spacemeter-ui.exe")
}

/// Coordinates Tray menu actions, Toast action callbacks, and Named Pipe IPC calls.
pub struct TrayController<L: UiLauncher> {
    pipe_name: String,
    launcher: L,
}

impl<L: UiLauncher> TrayController<L> {
    /// Creates a new tray controller communicating over `pipe_name`.
    pub fn new(pipe_name: impl Into<String>, launcher: L) -> Self {
        Self { pipe_name: pipe_name.into(), launcher }
    }

    /// Opens the main SpaceMeter window or Settings screen on demand.
    pub fn open_ui(&self, open_settings: bool) -> Result<()> {
        self.launcher.launch_or_focus(&UiLaunchRequest { open_settings, focus_drive: None, focus_path: None })
    }

    /// Triggers an immediate live sync for `drive` (or all tracked drives if omitted).
    pub fn scan_now(&self, drive: Option<&str>) -> Result<()> {
        let drives = if let Some(d) = drive {
            vec![d.to_string()]
        } else {
            match IpcClient::send_oneshot(&self.pipe_name, &IpcRequest::GetStatus)? {
                IpcResponse::Status(st) => st.volumes.into_iter().map(|v| v.drive_letter).collect(),
                _ => vec!["C:".to_string()],
            }
        };
        for drv in drives {
            let _ = IpcClient::send_oneshot(&self.pipe_name, &IpcRequest::TriggerSync { drive: drv, exact: false })?;
        }
        Ok(())
    }

    /// Toggles monitoring pause state on the background service and returns the new paused state.
    pub fn toggle_pause(&self) -> Result<bool> {
        let paused_now = match IpcClient::send_oneshot(&self.pipe_name, &IpcRequest::GetStatus)? {
            IpcResponse::Status(st) => st.paused,
            IpcResponse::Error(msg) => return Err(CoreError::Storage(msg)),
            _ => false,
        };
        let next = !paused_now;
        match IpcClient::send_oneshot(&self.pipe_name, &IpcRequest::SetPaused { paused: next })? {
            IpcResponse::Ok => Ok(next),
            IpcResponse::Error(msg) => Err(CoreError::Storage(msg)),
            other => Err(CoreError::Storage(format!("unexpected IPC response: {other:?}"))),
        }
    }

    /// Polls any new alerts emitted by the background service since `last_alert_id`.
    pub fn poll_alerts(&self, last_alert_id: i64) -> Result<Vec<AlertEvent>> {
        match IpcClient::send_oneshot(&self.pipe_name, &IpcRequest::PollAlerts { since_id: last_alert_id })? {
            IpcResponse::Alerts(events) => Ok(events),
            IpcResponse::Error(msg) => Err(CoreError::Storage(msg)),
            _ => Ok(Vec::new()),
        }
    }

    /// Parses and executes a `spacemeter://` Toast button URI against the background service.
    pub fn handle_toast_uri(&self, uri: &str) -> Result<ToastAction> {
        let action = parse_action_uri(uri).ok_or_else(|| CoreError::Storage(format!("invalid toast action URI: {uri}")))?;
        match &action {
            ToastAction::OpenDetails { drive, path } => {
                self.launcher.launch_or_focus(&UiLaunchRequest {
                    open_settings: false,
                    focus_drive: Some(drive.clone()),
                    focus_path: if path.is_empty() { None } else { Some(path.clone()) },
                })?;
            }
            ToastAction::IgnoreFolder { pattern } => {
                let resp = IpcClient::send_oneshot(&self.pipe_name, &IpcRequest::AddIgnoreRule { pattern: pattern.clone(), ttl_secs: None })?;
                ensure_ok(resp)?;
            }
            ToastAction::Snooze { pattern, ttl_secs } => {
                let resp = IpcClient::send_oneshot(&self.pipe_name, &IpcRequest::AddIgnoreRule { pattern: pattern.clone(), ttl_secs: Some(*ttl_secs) })?;
                ensure_ok(resp)?;
            }
        }
        Ok(action)
    }
}

fn ensure_ok(resp: IpcResponse) -> Result<()> {
    match resp {
        IpcResponse::Ok => Ok(()),
        IpcResponse::AccessDenied(msg) | IpcResponse::Error(msg) => Err(CoreError::Storage(msg)),
        other => Err(CoreError::Storage(format!("unexpected IPC response: {other:?}"))),
    }
}
