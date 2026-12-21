//! Advisory elevation sampling for the signed-in Windows desktop.

use super::{InputDesktop, INPUT_ELEVATION_MISMATCH};
use rcremote::net::ConnWriter;
use rcremote::proto::{Frame, MsgType, Writer};
use std::mem::size_of;
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HANDLE, HWND, POINT};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::StationsAndDesktops::{
    GetThreadDesktop, GetUserObjectInformationW, UOI_NAME,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThreadId, OpenProcess, OpenProcessToken,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetGUIThreadInfo, GetWindowThreadProcessId, WindowFromPoint, GUITHREADINFO,
    GUI_INMENUMODE, GUI_INMOVESIZE,
};

const SAMPLE_INTERVAL: Duration = Duration::from_secs(2);
const NOTICE_INTERVAL: Duration = Duration::from_secs(8);

// Err contains a Win32 HRESULT, or zero when there is no usable window candidate.
type Elevation = Result<bool, u32>;

#[derive(Clone, Copy)]
pub(super) struct Observation {
    host: Elevation,
    target: Elevation,
}

impl Observation {
    fn target_only_elevated(self) -> bool {
        self.host == Ok(false) && self.target == Ok(true)
    }

    fn log(self, session: u64) {
        // status = host, code = target. 0 = not elevated, 1 = elevated, 2 = unknown.
        // The first query error is optional context and carries no window or process ID.
        let status = elevation_code(self.host);
        let code = elevation_code(self.target);
        let hresult = self.host.err().or(self.target.err()).unwrap_or(0);
        let video_session = session as u32;
        rcremote::info!("video_input_elevation video_session=0x{video_session:08x} status={status} code={code} hresult=0x{hresult:08x}");
    }
}

fn elevation_code(value: Elevation) -> u8 {
    value.map_or(2, u8::from)
}

#[derive(Default)]
pub(super) struct Tracker {
    last_sample: Option<Instant>,
    last_notice: Option<Instant>,
}

impl Tracker {
    pub(super) fn sample(
        &mut self,
        desktop: Option<InputDesktop>,
        prelogin: bool,
    ) -> Option<Observation> {
        if !self.reserve_sample(desktop, prelogin, Instant::now()) || !on_default_input_desktop() {
            return None;
        }
        Some(Observation {
            host: current_process_elevation(),
            target: cursor_window_elevation(),
        })
    }

    fn reserve_sample(
        &mut self,
        desktop: Option<InputDesktop>,
        prelogin: bool,
        now: Instant,
    ) -> bool {
        if prelogin
            || desktop != Some(InputDesktop::Normal)
            || self
                .last_sample
                .is_some_and(|last| now - last < SAMPLE_INTERVAL)
        {
            return false;
        }
        self.last_sample = Some(now);
        true
    }

    pub(super) fn report(&mut self, sample: Observation, session: u64, writer: &Mutex<ConnWriter>) {
        sample.log(session);
        let now = Instant::now();
        if self.notice_due(sample, now) {
            if let Ok(mut writer) = writer.try_lock() {
                self.last_notice = Some(now);
                let _ = writer.send(&notice_frame());
            }
        }
    }

    fn notice_due(&self, sample: Observation, now: Instant) -> bool {
        sample.target_only_elevated()
            && self
                .last_notice
                .is_none_or(|last| now - last >= NOTICE_INTERVAL)
    }
}

fn notice_frame() -> Frame {
    let mut payload = Writer::new();
    payload.str(INPUT_ELEVATION_MISMATCH);
    Frame::new(MsgType::Error, 0, payload.finish())
}

fn on_default_input_desktop() -> bool {
    let mut name = [0u16; 32];
    // Only inspect the current thread's assigned desktop. Do not open or switch desktops.
    let name_read = unsafe {
        GetThreadDesktop(GetCurrentThreadId()).and_then(|desktop| {
            GetUserObjectInformationW(
                HANDLE(desktop.0),
                UOI_NAME,
                Some(name.as_mut_ptr().cast()),
                size_of::<[u16; 32]>() as u32,
                None,
            )
        })
    };
    let name = name.split(|&unit| unit == 0).next().unwrap_or_default();
    name_read.is_ok()
        && String::from_utf16_lossy(name).eq_ignore_ascii_case("Default")
        && crate::capture::is_input_desktop().unwrap_or(false)
}

fn cursor_window_elevation() -> Elevation {
    let mut gui = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    let mut cursor = POINT::default();
    let window = unsafe {
        GetGUIThreadInfo(0, &mut gui).map_err(error_code)?;
        // When the foreground thread has capture or is in a modal menu or move,
        // the window under the pointer is a poor proxy for the input recipient.
        if !gui.hwndCapture.is_invalid() || gui.flags.0 & (GUI_INMENUMODE.0 | GUI_INMOVESIZE.0) != 0
        {
            return Err(0);
        }
        GetCursorPos(&mut cursor).map_err(error_code)?;
        WindowFromPoint(cursor)
    };
    window_elevation(window)
}

fn window_elevation(window: HWND) -> Elevation {
    if window.is_invalid() {
        return Err(0);
    }
    let mut pid = 0;
    unsafe {
        let thread = GetWindowThreadProcessId(window, Some(&mut pid));
        if thread == 0 || pid == 0 {
            return Err(0);
        }
        let process =
            OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).map_err(error_code)?;
        let _process = OwnedHandle::from_raw_handle(process.0);
        let result = process_elevation(process);
        let mut current_pid = 0;
        if GetWindowThreadProcessId(window, Some(&mut current_pid)) != thread || current_pid != pid
        {
            return Err(0);
        }
        result
    }
}

pub(crate) fn current_process_elevation() -> Elevation {
    static ELEVATED: std::sync::OnceLock<Elevation> = std::sync::OnceLock::new();
    *ELEVATED.get_or_init(|| process_elevation(unsafe { GetCurrentProcess() }))
}

fn process_elevation(process: HANDLE) -> Elevation {
    let mut handle = HANDLE::default();
    let mut elevation = TOKEN_ELEVATION::default();
    let mut actual = 0;
    unsafe {
        OpenProcessToken(process, TOKEN_QUERY, &mut handle).map_err(error_code)?;
        let _token = OwnedHandle::from_raw_handle(handle.0);
        GetTokenInformation(
            handle,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut actual,
        )
        .map_err(error_code)?;
    }
    Ok(elevation.TokenIsElevated != 0)
}

fn error_code(error: windows::core::Error) -> u32 {
    error.code().0 as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcremote::proto::Reader;
    use windows::core::w;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_POPUP,
    };

    #[test]
    fn sampling_is_limited_to_the_normal_desktop_and_throttled_per_session() {
        let mut tracker = Tracker::default();
        let now = Instant::now();
        assert!(!tracker.reserve_sample(None, false, now));
        assert!(!tracker.reserve_sample(Some(InputDesktop::Bridge(1)), false, now));
        let normal = Some(InputDesktop::Normal);
        assert!(!tracker.reserve_sample(normal, true, now));
        assert!(tracker.reserve_sample(normal, false, now));
        assert!(!tracker.reserve_sample(normal, false, now + SAMPLE_INTERVAL / 2));
        assert!(tracker.reserve_sample(normal, false, now + SAMPLE_INTERVAL));
        assert!(Tracker::default().reserve_sample(normal, false, now));
    }

    #[test]
    fn notice_requires_known_target_only_elevation_and_has_its_own_cooldown() {
        let mut tracker = Tracker::default();
        let now = Instant::now();
        for host in [Ok(false), Ok(true), Err(0x80070005)] {
            for target in [Ok(false), Ok(true), Err(0), Err(0x80070005)] {
                let expected = host == Ok(false) && target == Ok(true);
                assert_eq!(
                    tracker.notice_due(Observation { host, target }, now),
                    expected
                );
            }
        }
        let mismatch = Observation {
            host: Ok(false),
            target: Ok(true),
        };
        tracker.last_notice = Some(now);
        assert!(!tracker.notice_due(mismatch, now + SAMPLE_INTERVAL));
        assert!(tracker.notice_due(mismatch, now + NOTICE_INTERVAL));
        let frame = notice_frame();
        assert_eq!(frame.msg_type, MsgType::Error as u16);
        assert_eq!(frame.seq, 0);
        assert_eq!(
            Reader::new(&frame.payload).str().unwrap(),
            INPUT_ELEVATION_MISMATCH
        );
    }

    #[test]
    fn reads_real_windows_process_tokens_through_a_window_handle() {
        assert_eq!(window_elevation(HWND::default()), Err(0));
        let host = process_elevation(unsafe { GetCurrentProcess() }).unwrap();
        // A hidden test window exercises HWND -> PID -> process token without input or focus.
        unsafe {
            let window = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let target = window_elevation(window);
            DestroyWindow(window).unwrap();
            assert_eq!(target, Ok(host));
        }
    }
}
