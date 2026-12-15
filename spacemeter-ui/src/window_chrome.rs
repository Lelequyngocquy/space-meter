use iced::window;
use iced::window::raw_window_handle::RawWindowHandle;

/// Embedded multi-resolution SpaceMeter Windows icon asset (SSOT).
pub const APP_ICON_ICO: &[u8] = include_bytes!("../../assets/spacemeter.ico");

/// Converts RGB bytes into a Win32 `COLORREF` (`0x00BBGGRR`).
pub const fn rgb_to_colorref(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

/// Fluent Dark title bar colors matching `theme::CANVAS_BG`, `INK_PRIMARY`, and `BORDER`.
pub const TITLEBAR_BG_COLORREF: u32 = rgb_to_colorref(0x0D, 0x11, 0x17);
pub const TITLEBAR_TEXT_COLORREF: u32 = rgb_to_colorref(0xE6, 0xED, 0xF3);
pub const TITLEBAR_BORDER_COLORREF: u32 = rgb_to_colorref(0x30, 0x36, 0x3D);

/// Decodes a 32-bit uncompressed DIB frame of `preferred_size` (or nearest available) from an `.ico` blob into top-down RGBA.
pub fn decode_ico_rgba(ico: &[u8], preferred_size: u32) -> Option<(Vec<u8>, u32, u32)> {
    if ico.len() < 6 || u16::from_le_bytes([ico[0], ico[1]]) != 0 || u16::from_le_bytes([ico[2], ico[3]]) != 1 {
        return None;
    }
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    let mut best: Option<(u32, usize, usize, u32, u32)> = None;
    for i in 0..count {
        let dir = 6 + i * 16;
        if dir + 16 > ico.len() {
            break;
        }
        let w = if ico[dir] == 0 { 256 } else { ico[dir] as u32 };
        let h = if ico[dir + 1] == 0 { 256 } else { ico[dir + 1] as u32 };
        let size = u32::from_le_bytes(ico[dir + 8..dir + 12].try_into().ok()?) as usize;
        let offset = u32::from_le_bytes(ico[dir + 12..dir + 16].try_into().ok()?) as usize;
        if offset + size > ico.len() || size < 40 {
            continue;
        }
        // Skip PNG-encoded frames (magic 0x89 'P' 'N' 'G'); decode 32-bit BI_RGB DIB frames directly.
        if &ico[offset..offset + 4] == b"\x89PNG" {
            continue;
        }
        let hdr_len = u32::from_le_bytes(ico[offset..offset + 4].try_into().ok()?) as usize;
        let bpp = u16::from_le_bytes([ico[offset + 14], ico[offset + 15]]);
        let compression = u32::from_le_bytes(ico[offset + 16..offset + 20].try_into().ok()?);
        let pixel_bytes = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
        if hdr_len < 40 || bpp != 32 || compression != 0 || offset + hdr_len + pixel_bytes > ico.len() {
            continue;
        }
        let dist = w.abs_diff(preferred_size);
        if best.is_none_or(|(best_dist, ..)| dist < best_dist) {
            best = Some((dist, offset + hdr_len, pixel_bytes, w, h));
        }
    }
    let (_, px_start, px_len, w, h) = best?;
    let src = &ico[px_start..px_start + px_len];
    let mut rgba = vec![0u8; px_len];
    let row_bytes = (w as usize) * 4;
    for dst_y in 0..(h as usize) {
        let src_y = (h as usize) - 1 - dst_y;
        let src_row = &src[src_y * row_bytes..(src_y + 1) * row_bytes];
        let dst_row = &mut rgba[dst_y * row_bytes..(dst_y + 1) * row_bytes];
        for x in 0..(w as usize) {
            let o = x * 4;
            dst_row[o] = src_row[o + 2];
            dst_row[o + 1] = src_row[o + 1];
            dst_row[o + 2] = src_row[o];
            dst_row[o + 3] = src_row[o + 3];
        }
    }
    Some((rgba, w, h))
}

/// Builds the runtime `iced::window::Icon` from the embedded SpaceMeter icon asset.
pub fn load_window_icon() -> Option<window::Icon> {
    let (rgba, w, h) = decode_ico_rgba(APP_ICON_ICO, 32)?;
    window::icon::from_rgba(rgba, w, h).ok()
}

/// Applies SpaceMeter's Fluent Dark title bar palette and native EXE icon resources to a Win32 window.
pub fn apply_native_window_chrome(win: &dyn window::Window) {
    #[cfg(windows)]
    {
        if let Ok(handle) = win.window_handle() {
            if let RawWindowHandle::Win32(win32) = handle.as_raw() {
                apply_win32_dark_chrome(win32.hwnd.get());
            }
        }
    }
    #[cfg(not(windows))]
    let _ = win;
}

#[cfg(windows)]
fn apply_win32_dark_chrome(hwnd_raw: isize) {
    use std::ffi::c_void;
    use std::mem::size_of;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWINDOWATTRIBUTE, DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR,
        DWMWA_USE_IMMERSIVE_DARK_MODE,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, LoadImageW, SendMessageW, SetWindowPos, ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_DEFAULTCOLOR,
        LR_SHARED, SM_CXICON, SM_CXSMICON, SM_CYICON, SM_CYSMICON, SWP_FRAMECHANGED, SWP_NOMOVE, SWP_NOSIZE,
        SWP_NOZORDER, WM_SETICON,
    };
    let hwnd = HWND(hwnd_raw as *mut c_void);
    let dark_mode: i32 = 1;
    let caption_color: u32 = TITLEBAR_BG_COLORREF;
    let text_color: u32 = TITLEBAR_TEXT_COLORREF;
    let border_color: u32 = TITLEBAR_BORDER_COLORREF;
    unsafe {
        if DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark_mode as *const _ as *const c_void, size_of::<i32>() as u32).is_err() {
            let _ = DwmSetWindowAttribute(hwnd, DWMWINDOWATTRIBUTE(19), &dark_mode as *const _ as *const c_void, size_of::<i32>() as u32);
        }
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_CAPTION_COLOR, &caption_color as *const _ as *const c_void, size_of::<u32>() as u32);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_TEXT_COLOR, &text_color as *const _ as *const c_void, size_of::<u32>() as u32);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, &border_color as *const _ as *const c_void, size_of::<u32>() as u32);
        if let Ok(hinst) = GetModuleHandleW(None) {
            let res_id = PCWSTR(std::ptr::without_provenance::<u16>(1));
            let sm_x = GetSystemMetrics(SM_CXSMICON).max(16);
            let sm_y = GetSystemMetrics(SM_CYSMICON).max(16);
            let big_x = GetSystemMetrics(SM_CXICON).max(32);
            let big_y = GetSystemMetrics(SM_CYICON).max(32);
            if let Ok(small) = LoadImageW(hinst, res_id, IMAGE_ICON, sm_x, sm_y, LR_DEFAULTCOLOR | LR_SHARED) {
                let _ = SendMessageW(hwnd, WM_SETICON, WPARAM(ICON_SMALL as usize), LPARAM(small.0 as isize));
            }
            if let Ok(big) = LoadImageW(hinst, res_id, IMAGE_ICON, big_x, big_y, LR_DEFAULTCOLOR | LR_SHARED) {
                let _ = SendMessageW(hwnd, WM_SETICON, WPARAM(ICON_BIG as usize), LPARAM(big.0 as isize));
            }
        }
        let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_fluent_dark_titlebar_colorref_in_bgr_order() {
        assert_eq!(rgb_to_colorref(0x0D, 0x11, 0x17), 0x0017_110D);
        assert_eq!(TITLEBAR_BG_COLORREF, 0x0017_110D);
        assert_eq!(TITLEBAR_TEXT_COLORREF, 0x00F3_EDE6);
        assert_eq!(TITLEBAR_BORDER_COLORREF, 0x003D_3630);
    }

    #[test]
    fn decodes_embedded_ico_into_valid_non_empty_window_icon() {
        let (rgba, w, h) = decode_ico_rgba(APP_ICON_ICO, 32).expect("expected 32x32 ICO frame");
        assert_eq!((w, h), (32, 32));
        assert_eq!(rgba.len(), 32 * 32 * 4);
        let center_alpha = rgba[((16 * 32) + 16) * 4 + 3];
        assert!(center_alpha > 200, "center pixel should be opaque, got alpha={center_alpha}");
        assert!(load_window_icon().is_some());
    }
}
