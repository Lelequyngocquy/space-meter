pub mod actions;
pub mod toast;
pub mod tray_win32;

pub use actions::{TrayController, UiLaunchRequest, UiLauncher, WindowsUiLauncher};
pub use toast::{
    build_protocol_command, build_toast_xml, ensure_toast_protocol_registered, parse_action_uri,
    register_toast_protocol_for_exe, show_alert_toast, ToastAction, SPACEMETER_AUMID, SPACEMETER_PROTOCOL_SCHEME,
};
pub use tray_win32::run_tray_loop;
