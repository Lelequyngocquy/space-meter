use spacemeter_core::ntfs::volume::to_wide_null;
use spacemeter_core::{AlertEvent, AppLanguage};
use windows::core::HSTRING;
use windows::Data::Xml::Dom::XmlDocument;
use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Shell::{Shell_NotifyIconW, NIF_INFO, NIIF_WARNING, NIM_MODIFY, NOTIFYICONDATAW};

/// Canonical Windows AppUserModelID for SpaceMeter Toast Notifications.
pub const SPACEMETER_AUMID: &str = "SpaceMeter.Desktop.Monitor";

/// Parsed interactive action triggered from one of the 3 Windows Toast buttons.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToastAction {
    OpenDetails { drive: String, path: String },
    IgnoreFolder { pattern: String },
    Snooze { pattern: String, ttl_secs: i64 },
}

/// Builds a Windows Adaptive Toast XML payload with 3 bilingual interactive action buttons.
pub fn build_toast_xml(alert: &AlertEvent, lang: AppLanguage) -> String {
    let (title, body, btn_view, btn_ignore, btn_snooze) = match lang {
        AppLanguage::Vi => (
            alert.title_vi.as_str(),
            format!("{} ({})", alert.path_hint, format_delta_short(alert.delta_bytes)),
            "Xem chi tiết",
            "Bỏ qua thư mục này",
            "Tạm tắt 1 giờ",
        ),
        AppLanguage::En => (
            alert.title_en.as_str(),
            format!("{} ({})", alert.path_hint, format_delta_short(alert.delta_bytes)),
            "View details",
            "Ignore this folder",
            "Snooze 1 hour",
        ),
    };
    let enc_drive = percent_encode(&alert.drive_letter);
    let enc_path = percent_encode(&alert.path_hint);
    let enc_src = percent_encode(&alert.source_key);
    let open_uri = format!("spacemeter://open?drive={enc_drive}&amp;path={enc_path}");
    let ignore_uri = format!("spacemeter://ignore?pattern={enc_path}");
    let snooze_uri = format!("spacemeter://snooze?pattern={enc_src}&amp;ttl=3600");
    format!(
        "<toast launch=\"{open_uri}\" activationType=\"protocol\">\
         <visual><binding template=\"ToastGeneric\">\
         <text>{}</text><text>{}</text>\
         </binding></visual>\
         <actions>\
         <action content=\"{btn_view}\" activationType=\"protocol\" arguments=\"{open_uri}\" />\
         <action content=\"{btn_ignore}\" activationType=\"protocol\" arguments=\"{ignore_uri}\" />\
         <action content=\"{btn_snooze}\" activationType=\"protocol\" arguments=\"{snooze_uri}\" />\
         </actions></toast>",
        escape_xml(title),
        escape_xml(&body),
    )
}

/// Parses a `spacemeter://` callback URI invoked by a Windows Toast action button.
pub fn parse_action_uri(uri: &str) -> Option<ToastAction> {
    let rest = uri.trim().strip_prefix("spacemeter://")?;
    let (verb, query) = rest.split_once('?').unwrap_or((rest, ""));
    let mut params = Vec::new();
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            params.push((k.to_ascii_lowercase(), percent_decode(v)));
        }
    }
    let get = |key: &str| params.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());
    match verb.to_ascii_lowercase().as_str() {
        "open" => Some(ToastAction::OpenDetails { drive: get("drive").unwrap_or_else(|| "C:".to_string()), path: get("path").unwrap_or_default() }),
        "ignore" => {
            let pattern = get("pattern")?;
            if pattern.is_empty() { None } else { Some(ToastAction::IgnoreFolder { pattern }) }
        }
        "snooze" => {
            let pattern = get("pattern").unwrap_or_else(|| "*".to_string());
            let ttl_secs = get("ttl").and_then(|s| s.parse::<i64>().ok()).unwrap_or(3600).max(60);
            Some(ToastAction::Snooze { pattern, ttl_secs })
        }
        _ => None,
    }
}

/// Dispatches a native WinRT Toast Notification with 3 buttons, falling back to Win32 balloon tip.
pub fn show_alert_toast(alert: &AlertEvent, lang: AppLanguage, tray_hwnd: Option<HWND>, icon_id: u32) -> bool {
    let xml_str = build_toast_xml(alert, lang);
    if dispatch_winrt_toast(&xml_str) {
        return true;
    }
    if let Some(hwnd) = tray_hwnd {
        let title = if lang == AppLanguage::Vi { &alert.title_vi } else { &alert.title_en };
        let body = format!("{} ({})", alert.path_hint, format_delta_short(alert.delta_bytes));
        return show_win32_balloon(hwnd, icon_id, title, &body);
    }
    false
}

fn dispatch_winrt_toast(xml_str: &str) -> bool {
    let Ok(doc) = XmlDocument::new() else { return false; };
    if doc.LoadXml(&HSTRING::from(xml_str)).is_err() {
        return false;
    }
    let Ok(toast) = ToastNotification::CreateToastNotification(&doc) else { return false; };
    let Ok(notifier) = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(SPACEMETER_AUMID)) else {
        return false;
    };
    notifier.Show(&toast).is_ok()
}

fn show_win32_balloon(hwnd: HWND, icon_id: u32, title: &str, body: &str) -> bool {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: icon_id,
        uFlags: NIF_INFO,
        dwInfoFlags: NIIF_WARNING,
        ..Default::default()
    };
    copy_wide_fixed(&to_wide_null(title), &mut nid.szInfoTitle);
    copy_wide_fixed(&to_wide_null(body), &mut nid.szInfo);
    unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid).as_bool() }
}

fn copy_wide_fixed(src: &[u16], dst: &mut [u16]) {
    let limit = src.len().min(dst.len().saturating_sub(1));
    dst[..limit].copy_from_slice(&src[..limit]);
    if !dst.is_empty() {
        dst[limit] = 0;
    }
}

fn format_delta_short(bytes: i64) -> String {
    if bytes == 0 {
        return "low free space".to_string();
    }
    let sign = if bytes > 0 { "+" } else { "-" };
    let abs = bytes.unsigned_abs() as f64;
    if abs >= 1_073_741_824.0 {
        format!("{sign}{:.2} GiB", abs / 1_073_741_824.0)
    } else if abs >= 1_048_576.0 {
        format!("{sign}{:.1} MiB", abs / 1_048_576.0)
    } else {
        format!("{sign}{} B", bytes.unsigned_abs())
    }
}

fn escape_xml(raw: &str) -> String {
    raw.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}

fn percent_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
