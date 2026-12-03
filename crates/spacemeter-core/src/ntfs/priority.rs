use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, SetPriorityClass, SetThreadPriority, PROCESS_MODE_BACKGROUND_BEGIN,
    PROCESS_MODE_BACKGROUND_END, THREAD_MODE_BACKGROUND_BEGIN, THREAD_MODE_BACKGROUND_END,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GuardScope {
    Thread,
    Process,
}

/// RAII guard lowering CPU and disk I/O priority (`IoPriorityVeryLow`) while active.
#[derive(Debug)]
pub struct BackgroundPriorityGuard {
    scope: GuardScope,
    active: bool,
}

impl BackgroundPriorityGuard {
    /// Enters Windows thread background mode (very low CPU + IoPriorityVeryLow).
    pub fn enter_thread_background() -> Self {
        let active = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN).is_ok() };
        Self { scope: GuardScope::Thread, active }
    }

    /// Enters Windows process background mode (for background service workers).
    pub fn enter_process_background() -> Self {
        let active = unsafe { SetPriorityClass(GetCurrentProcess(), PROCESS_MODE_BACKGROUND_BEGIN).is_ok() };
        Self { scope: GuardScope::Process, active }
    }

    /// Returns true if Windows accepted the background priority transition.
    pub const fn is_active(&self) -> bool {
        self.active
    }
}

impl Drop for BackgroundPriorityGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        unsafe {
            match self.scope {
                GuardScope::Thread => {
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_END);
                }
                GuardScope::Process => {
                    let _ = SetPriorityClass(GetCurrentProcess(), PROCESS_MODE_BACKGROUND_END);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enters_and_restores_thread_background_priority() {
        let guard = BackgroundPriorityGuard::enter_thread_background();
        assert!(guard.is_active());
        drop(guard);
    }
}
