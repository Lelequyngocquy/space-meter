use std::mem::size_of;
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

/// Abstraction for detecting user inactivity prior to running silent Idle Confirm.
pub trait IdleDetector: Send + Sync {
    /// Returns elapsed user idle duration in seconds.
    fn idle_seconds(&self) -> u64;
}

/// Native Windows idle detector backed by `GetLastInputInfo`.
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsIdleDetector;

impl IdleDetector for WindowsIdleDetector {
    fn idle_seconds(&self) -> u64 {
        let mut info = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
        let ok = unsafe { GetLastInputInfo(&mut info).as_bool() };
        if !ok {
            return 0;
        }
        let now_ticks = unsafe { GetTickCount() };
        let elapsed_ms = now_ticks.wrapping_sub(info.dwTime);
        (elapsed_ms / 1000) as u64
    }
}
