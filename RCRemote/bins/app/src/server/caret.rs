use rcremote::net::ConnWriter;
use rcremote::proto::{DesktopCaret, Frame, MsgType};
use super::SessionState;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::POINT;
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::HiDpi::{
    GetWindowDpiAwarenessContext, LogicalToPhysicalPointForPerMonitorDPI,
    SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetGUIThreadInfo, IsWindowVisible, GUITHREADINFO, GUI_INMENUMODE, GUI_INMOVESIZE,
};

const POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Default)]
pub(super) struct Tracker {
    subscription: Option<u32>,
    last_poll: Option<Instant>,
    last_sent: Option<DesktopCaret>,
}

impl Tracker {
    pub(super) fn subscribe(&mut self, frame: &Frame) {
        self.subscription = match frame.payload.as_slice() {
            [0] => None,
            [1] => Some(frame.seq),
            _ => return,
        };
        self.last_sent = None;
        self.last_poll = None;
    }

    pub(super) fn poll(&mut self, writer: &Mutex<ConnWriter>, state: &Mutex<SessionState>) -> std::io::Result<()> {
        let Some(seq) = self.subscription else {
            return Ok(());
        };
        if self
            .last_poll
            .is_some_and(|at| at.elapsed() < POLL_INTERVAL)
        {
            return Ok(());
        }
        self.last_poll = Some(Instant::now());
        let Some(current) = probe_caret(writer, || scoped_caret(state)) else {
            return Ok(());
        };
        if current != self.last_sent {
            if let Ok(mut tx) = writer.try_lock() {
                let payload = current.map_or_else(Vec::new, DesktopCaret::encode);
                tx.send(&Frame::new(MsgType::ImeCaret, seq, payload))?;
                self.last_sent = current;
            }
        }
        Ok(())
    }
}

fn scoped_caret(state: &Mutex<SessionState>) -> Option<DesktopCaret> {
    let (scope, scoped) = {
        let state = state.lock().unwrap();
        (state.windows.input_scope, state.windows.scoped)
    };
    let Some(epoch) = scope else { return if scoped { None } else { foreground_caret() } };
    let (window, bounds) = state.lock().unwrap().window_bounds(epoch)?;
    if !window.focused() || crate::secure_desktop::secure_active() { return None; }
    let caret = foreground_caret()?;
    if epoch < crate::window_workspace::EXTRA_EPOCH_START { return Some(caret); }
    Some(DesktopCaret {
        left: caret.left - bounds.left,
        right: caret.right - bounds.left,
        top: caret.top - bounds.top,
        bottom: caret.bottom - bounds.top,
    })
}

// Avoid querying the desktop when this best-effort update cannot send.
// Release the probe lock before calling Win32 and recheck when sending.
fn probe_caret<T, R>(writer: &Mutex<T>, probe: impl FnOnce() -> R) -> Option<R> {
    drop(writer.try_lock().ok()?);
    Some(probe())
}

fn foreground_caret() -> Option<DesktopCaret> {
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        GetGUIThreadInfo(0, &mut info).ok()?;
        let hwnd = info.hwndCaret;
        if hwnd.is_invalid()
            || info.hwndFocus.is_invalid()
            || info.flags.0 & (GUI_INMENUMODE.0 | GUI_INMOVESIZE.0) != 0
            || !IsWindowVisible(hwnd).as_bool()
        {
            return None;
        }
        let rect = info.rcCaret;
        let mut start = POINT {
            x: rect.left,
            y: rect.top,
        };
        let mut end = POINT {
            x: rect.right,
            y: rect.bottom,
        };
        // rcCaret uses the caret window's logical client coordinates. Translate
        // in that window's DPI context, then convert the screen points to pixels.
        let previous = SetThreadDpiAwarenessContext(GetWindowDpiAwarenessContext(hwnd));
        if previous.is_invalid() {
            return None;
        }
        let mapped =
            ClientToScreen(hwnd, &mut start).as_bool() && ClientToScreen(hwnd, &mut end).as_bool();
        let _ = SetThreadDpiAwarenessContext(previous);
        if !mapped
            || !LogicalToPhysicalPointForPerMonitorDPI(hwnd, &mut start).as_bool()
            || !LogicalToPhysicalPointForPerMonitorDPI(hwnd, &mut end).as_bool()
            || end.y <= start.y
        {
            return None;
        }
        Some(DesktopCaret {
            left: start.x.min(end.x),
            top: start.y,
            right: start.x.max(end.x),
            bottom: end.y,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_writer_skips_caret_query_and_free_writer_releases_lock_before_query() {
        let writer = Mutex::new(());
        let guard = writer.lock().unwrap();
        assert_eq!(probe_caret(&writer, || panic!("unexpected query")), None::<()>);
        drop(guard);
        assert_eq!(probe_caret(&writer, || writer.try_lock().is_ok()), Some(true));
    }
}
