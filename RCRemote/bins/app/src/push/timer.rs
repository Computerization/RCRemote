use std::time::Instant;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{
    CreateWaitableTimerExW, SetWaitableTimer, WaitForSingleObject,
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, INFINITE, SYNCHRONIZATION_SYNCHRONIZE,
    TIMER_MODIFY_STATE,
};

/// One timer per capture loop. It leaves the system timer resolution alone.
pub(super) struct FrameTimer(Option<HANDLE>);

impl FrameTimer {
    pub(super) fn new() -> Self {
        Self(unsafe {
            CreateWaitableTimerExW(
                None,
                PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                SYNCHRONIZATION_SYNCHRONIZE.0 | TIMER_MODIFY_STATE.0,
            )
        }.ok())
    }

    pub(super) fn sleep_until(&self, deadline: Instant) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return;
        }
        if let Some(timer) = self.0 {
            let relative = -(remaining.as_nanos().div_ceil(100).min(i64::MAX as u128) as i64);
            if unsafe {
                SetWaitableTimer(timer, &relative, 0, None, None, false).is_ok()
                    && WaitForSingleObject(timer, INFINITE) == WAIT_OBJECT_0
            } {
                return;
            }
        }
        std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
    }
}

impl Drop for FrameTimer {
    fn drop(&mut self) {
        if let Some(timer) = self.0 {
            let _ = unsafe { CloseHandle(timer) };
        }
    }
}
