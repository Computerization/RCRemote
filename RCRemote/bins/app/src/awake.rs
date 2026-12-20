//! Thread-scoped power requests. No persistent power plan or account changes.
use std::{marker::PhantomData, rc::Rc};
use windows_sys::Win32::System::Power::{
    SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
};

const ACTIVE: u32 = ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED;

// Execution state belongs to the calling thread, including restoration.
pub struct Guard {
    previous: u32,
    _thread: PhantomData<Rc<()>>,
}

impl Guard {
    pub fn acquire() -> Self {
        let previous = unsafe { SetThreadExecutionState(ES_CONTINUOUS | ACTIVE) };
        if previous == 0 {
            rcremote::warn2!("power_request failed to keep system and display awake");
        } else {
            rcremote::info!("power_request active system=true display=true");
        }
        Self { previous, _thread: PhantomData }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if self.previous != 0 {
            unsafe { SetThreadExecutionState(self.previous | ES_CONTINUOUS) };
        }
    }
}

// Reset the idle timers on connection or capture recovery after a standby transition.
pub(crate) fn refresh() {
    unsafe { SetThreadExecutionState(ACTIVE) };
}

#[test]
fn power_request_is_scoped_to_its_owner() {
    std::thread::spawn(|| {
        let before = unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
        assert_ne!(before, 0);
        let guard = Guard::acquire();
        assert_ne!(guard.previous, 0);
        refresh();
        let active = unsafe { SetThreadExecutionState(ES_CONTINUOUS | ACTIVE) };
        assert_eq!(active & ACTIVE, ACTIVE);
        drop(guard);
        let restored = unsafe { SetThreadExecutionState(before | ES_CONTINUOUS) };
        assert_eq!(restored & ACTIVE, 0);
    }).join().unwrap();
}
