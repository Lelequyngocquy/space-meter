use std::ffi::c_void;
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::Win32::System::ProcessStatus::EmptyWorkingSet;
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, SetPriorityClass, SetThreadInformation, SetThreadPriority,
    ThreadPowerThrottling, PROCESS_MODE_BACKGROUND_BEGIN, PROCESS_MODE_BACKGROUND_END, THREAD_MODE_BACKGROUND_BEGIN,
    THREAD_MODE_BACKGROUND_END, THREAD_POWER_THROTTLING_CURRENT_VERSION, THREAD_POWER_THROTTLING_EXECUTION_SPEED,
    THREAD_POWER_THROTTLING_STATE,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GuardScope {
    Thread,
    Process,
}

/// RAII guard lowering CPU/disk I/O priority (`IoPriorityVeryLow`) and thread-level EcoQoS while active.
#[derive(Debug)]
pub struct BackgroundPriorityGuard {
    scope: GuardScope,
    active: bool,
    eco_active: bool,
}

impl BackgroundPriorityGuard {
    /// Enters Windows thread background mode (very low CPU + IoPriorityVeryLow) and thread-level EcoQoS.
    pub fn enter_thread_background() -> Self {
        let active = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN).is_ok() };
        let eco_active = set_thread_eco_qos(true);
        Self { scope: GuardScope::Thread, active, eco_active }
    }

    /// Enters Windows process background mode (for background service workers).
    pub fn enter_process_background() -> Self {
        let active = unsafe { SetPriorityClass(GetCurrentProcess(), PROCESS_MODE_BACKGROUND_BEGIN).is_ok() };
        Self { scope: GuardScope::Process, active, eco_active: false }
    }

    /// Returns true if Windows accepted the background priority transition.
    pub const fn is_active(&self) -> bool {
        self.active
    }
}

impl Drop for BackgroundPriorityGuard {
    fn drop(&mut self) {
        if self.eco_active {
            let _ = set_thread_eco_qos(false);
        }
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

fn set_thread_eco_qos(enable: bool) -> bool {
    let state = THREAD_POWER_THROTTLING_STATE {
        Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: if enable { THREAD_POWER_THROTTLING_EXECUTION_SPEED } else { 0 },
    };
    unsafe {
        SetThreadInformation(
            GetCurrentThread(),
            ThreadPowerThrottling,
            (&state as *const THREAD_POWER_THROTTLING_STATE).cast::<c_void>(),
            std::mem::size_of::<THREAD_POWER_THROTTLING_STATE>() as u32,
        )
        .is_ok()
    }
}

/// Asks Windows to trim unused pages from the current process working set after heavy operations.
pub fn trim_process_working_set() -> bool {
    unsafe { EmptyWorkingSet(GetCurrentProcess()).is_ok() }
}

/// Returns true when Windows reports running on battery power (`ACLineStatus == 0`) or Battery Saver (`SystemStatusFlag == 1`).
pub fn is_on_battery_or_saver() -> bool {
    let mut status = SYSTEM_POWER_STATUS::default();
    if unsafe { GetSystemPowerStatus(&mut status).is_err() } {
        return false;
    }
    status.ACLineStatus == 0 || status.SystemStatusFlag == 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enters_and_restores_thread_background_priority_eco_qos_trim_and_power_probe() {
        let guard = BackgroundPriorityGuard::enter_thread_background();
        assert!(guard.is_active());
        drop(guard);
        assert!(trim_process_working_set());
        let _ = is_on_battery_or_saver();
    }
}
