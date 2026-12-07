use crate::actions::{TrayController, WindowsUiLauncher};
use crate::toast::{ensure_toast_protocol_registered, show_alert_toast};
use spacemeter_core::ipc::{IpcClient, IpcRequest, IpcResponse};
use spacemeter_core::ntfs::volume::to_wide_null;
use spacemeter_core::{AppLanguage, CoreError, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::Duration;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::HBRUSH;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DispatchMessageW, GetCursorPos,
    GetMessageW, LoadIconW, PostQuitMessage, RegisterClassW, SetForegroundWindow, TrackPopupMenu, TranslateMessage,
    IDI_APPLICATION, MF_SEPARATOR, MF_STRING, MSG, TPM_BOTTOMALIGN, TPM_LEFTALIGN, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_COMMAND, WM_DESTROY, WM_LBUTTONDBLCLK, WM_RBUTTONUP, WM_USER, WNDCLASSW,
};

const TRAY_ICON_ID: u32 = 1;
const WM_TRAY_ICON: u32 = WM_USER + 1;
const CMD_OPEN: usize = 1001;
const CMD_SCAN_NOW: usize = 1002;
const CMD_TOGGLE_PAUSE: usize = 1003;
const CMD_SETTINGS: usize = 1004;
const CMD_EXIT: usize = 1005;

struct TrayRuntimeContext {
    pipe_name: String,
    controller: TrayController<WindowsUiLauncher>,
    paused: AtomicBool,
}

static TRAY_CTX: OnceLock<Arc<TrayRuntimeContext>> = OnceLock::new();

/// Runs the pure-Win32 System Tray message loop (no GPU/wgpu initialization, ~2-3 MB RAM).
pub fn run_tray_loop(pipe_name: String) -> Result<()> {
    if let Err(err) = ensure_toast_protocol_registered() {
        eprintln!("SpaceMeter protocol registration warning: {err}");
    }
    let ctx = Arc::new(TrayRuntimeContext {
        pipe_name: pipe_name.clone(),
        controller: TrayController::new(pipe_name.clone(), WindowsUiLauncher),
        paused: AtomicBool::new(false),
    });
    let _ = TRAY_CTX.set(ctx.clone());
    let hinstance = unsafe { GetModuleHandleW(None).map_err(|e| CoreError::Io(std::io::Error::from_raw_os_error(e.code().0)))? };
    let class_name = to_wide_null("SpaceMeterTrayHiddenWnd");
    let wc = WNDCLASSW {
        lpfnWndProc: Some(tray_wnd_proc),
        hInstance: hinstance.into(),
        hbrBackground: HBRUSH::default(),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    unsafe { RegisterClassW(&wc) };
    let title_w = to_wide_null("SpaceMeterTray");
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            hinstance,
            None,
        )
        .map_err(|e| CoreError::Io(std::io::Error::from_raw_os_error(e.code().0)))?
    };
    install_tray_icon(hwnd)?;
    let stop_poller = Arc::new(AtomicBool::new(false));
    let poller_stop = stop_poller.clone();
    let poller_ctx = ctx;
    let hwnd_raw = hwnd.0 as isize;
    let poller = thread::spawn(move || {
        let mut last_alert_id = 0i64;
        while !poller_stop.load(Ordering::SeqCst) {
            let lang = query_language(&poller_ctx.pipe_name);
            if let Ok(alerts) = poller_ctx.controller.poll_alerts(last_alert_id) {
                for alert in alerts {
                    last_alert_id = last_alert_id.max(alert.id);
                    let _ = show_alert_toast(&alert, lang, Some(HWND(hwnd_raw as *mut _)), TRAY_ICON_ID);
                }
            }
            thread::sleep(Duration::from_secs(5));
        }
    });
    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0).as_bool() } {
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    stop_poller.store(true, Ordering::SeqCst);
    remove_tray_icon(hwnd);
    let _ = poller.join();
    Ok(())
}

fn install_tray_icon(hwnd: HWND) -> Result<()> {
    let icon = unsafe { LoadIconW(None, IDI_APPLICATION).map_err(|e| CoreError::Io(std::io::Error::from_raw_os_error(e.code().0)))? };
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_TRAY_ICON,
        hIcon: icon,
        ..Default::default()
    };
    let tip = to_wide_null("SpaceMeter — Storage Monitor");
    let limit = tip.len().min(nid.szTip.len().saturating_sub(1));
    nid.szTip[..limit].copy_from_slice(&tip[..limit]);
    if !unsafe { Shell_NotifyIconW(NIM_ADD, &nid).as_bool() } {
        return Err(CoreError::Storage("Shell_NotifyIconW(NIM_ADD) failed".to_string()));
    }
    Ok(())
}

fn remove_tray_icon(hwnd: HWND) {
    let nid = NOTIFYICONDATAW { cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32, hWnd: hwnd, uID: TRAY_ICON_ID, ..Default::default() };
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

fn query_language(pipe_name: &str) -> AppLanguage {
    match IpcClient::send_oneshot(pipe_name, &IpcRequest::GetConfig) {
        Ok(IpcResponse::Config(cfg)) => cfg.user.language,
        _ => AppLanguage::Vi,
    }
}

fn show_context_menu(hwnd: HWND) {
    let Some(ctx) = TRAY_CTX.get() else { return; };
    let lang = query_language(&ctx.pipe_name);
    let paused = ctx.paused.load(Ordering::SeqCst);
    let (m_open, m_scan, m_pause, m_settings, m_exit) = match lang {
        AppLanguage::Vi => ("Mở SpaceMeter", "Quét ngay", if paused { "Tiếp tục theo dõi" } else { "Tạm dừng theo dõi" }, "Cài đặt", "Thoát"),
        AppLanguage::En => ("Open SpaceMeter", "Scan Now", if paused { "Resume Monitoring" } else { "Pause Monitoring" }, "Settings", "Exit"),
    };
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return; };
        let w_open = to_wide_null(m_open);
        let w_scan = to_wide_null(m_scan);
        let w_pause = to_wide_null(m_pause);
        let w_settings = to_wide_null(m_settings);
        let w_exit = to_wide_null(m_exit);
        let _ = AppendMenuW(menu, MF_STRING, CMD_OPEN, PCWSTR(w_open.as_ptr()));
        let _ = AppendMenuW(menu, MF_STRING, CMD_SCAN_NOW, PCWSTR(w_scan.as_ptr()));
        let _ = AppendMenuW(menu, MF_STRING, CMD_TOGGLE_PAUSE, PCWSTR(w_pause.as_ptr()));
        let _ = AppendMenuW(menu, MF_STRING, CMD_SETTINGS, PCWSTR(w_settings.as_ptr()));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, CMD_EXIT, PCWSTR(w_exit.as_ptr()));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(menu, TPM_BOTTOMALIGN | TPM_LEFTALIGN, pt.x, pt.y, 0, hwnd, None);
        let _ = DestroyMenu(menu);
    }
}

unsafe extern "system" fn tray_wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY_ICON => {
            let ev = (lparam.0 & 0xFFFF) as u32;
            if ev == WM_RBUTTONUP {
                show_context_menu(hwnd);
            } else if ev == WM_LBUTTONDBLCLK {
                if let Some(ctx) = TRAY_CTX.get() {
                    let _ = ctx.controller.open_ui(false);
                }
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let cmd = wparam.0 & 0xFFFF;
            if let Some(ctx) = TRAY_CTX.get() {
                match cmd {
                    CMD_OPEN => {
                        let _ = ctx.controller.open_ui(false);
                    }
                    CMD_SCAN_NOW => {
                        let _ = ctx.controller.scan_now(None);
                    }
                    CMD_TOGGLE_PAUSE => {
                        if let Ok(next_paused) = ctx.controller.toggle_pause() {
                            ctx.paused.store(next_paused, Ordering::SeqCst);
                        }
                    }
                    CMD_SETTINGS => {
                        let _ = ctx.controller.open_ui(true);
                    }
                    CMD_EXIT => unsafe { PostQuitMessage(0) },
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
