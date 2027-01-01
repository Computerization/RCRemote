use super::SessionState;
use rcremote::net::ConnWriter;
use rcremote::proto::{Frame, MsgType, WindowCursor};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorInfo, LoadCursorW, CURSORINFO, CURSOR_SHOWING, HCURSOR, IDC_APPSTARTING, IDC_CROSS,
    IDC_HAND, IDC_HELP, IDC_IBEAM, IDC_NO, IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE,
    IDC_SIZEWE, IDC_WAIT,
};

#[derive(Default)]
pub(super) struct Tracker {
    subscription: Option<(u32, u32)>,
    last_poll: Option<Instant>,
    last_sent: WindowCursor,
    system_cursors: Option<Vec<(HCURSOR, WindowCursor)>>,
}

impl Tracker {
    pub(super) fn subscribe(&mut self, frame: &Frame) {
        self.subscription = match frame.payload.as_slice() {
            [] => None,
            bytes => match <[u8; 4]>::try_from(bytes).map(u32::from_le_bytes) {
                Ok(epoch) if epoch != u32::MAX => Some((frame.seq, epoch)),
                _ => return,
            },
        };
        self.last_sent = WindowCursor::Arrow;
        self.last_poll = None;
    }

    pub(super) fn poll(
        &mut self,
        writer: &Mutex<ConnWriter>,
        state: &Mutex<SessionState>,
    ) -> std::io::Result<()> {
        let Some((seq, epoch)) = self.subscription else {
            return Ok(());
        };
        let now = Instant::now();
        if self
            .last_poll
            .is_some_and(|last| now.duration_since(last) < Duration::from_millis(16))
        {
            return Ok(());
        }
        // Cursor metadata shares the control stream. Never queue samples behind video.
        let Ok(available) = writer.try_lock() else {
            return Ok(());
        };
        drop(available);
        self.last_poll = Some(now);
        let Ok(state) = state.try_lock() else {
            return Ok(());
        };
        let handle = scoped_cursor(&state, epoch);
        drop(state);
        let cursor = handle.map_or(WindowCursor::Arrow, |handle| {
            self.system_cursors
                .get_or_insert_with(system_cursors)
                .iter()
                .find_map(|&(known, shape)| (handle == known).then_some(shape))
                .unwrap_or_default()
        });
        if self.last_sent != cursor {
            if let Ok(mut writer) = writer.try_lock() {
                writer.send(&Frame::new(MsgType::WindowCursor, seq, vec![cursor as u8]))?;
                self.last_sent = cursor;
            }
        }
        Ok(())
    }
}

fn scoped_cursor(state: &SessionState, epoch: u32) -> Option<HCURSOR> {
    let scope = (epoch != 0).then_some(epoch);
    if state.windows.input_scope != scope || !state.accepts_input_scope(scope)
        || state.desktop_input_blocked
        || state.paused
        || crate::secure_desktop::secure_active()
    {
        return None;
    }
    let mut info = CURSORINFO {
        cbSize: std::mem::size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetCursorInfo(&mut info).ok()? };
    let point = info.ptScreenPos;
    let matches = match scope {
        Some(epoch) => state.window_pointer_matches(epoch, point),
        None => state.windows.pointer.is_some_and(|sent| {
            sent.x.abs_diff(point.x) <= 2 && sent.y.abs_diff(point.y) <= 2
                && (0..state.size.0).contains(&point.x.saturating_sub(state.origin.0))
                && (0..state.size.1).contains(&point.y.saturating_sub(state.origin.1))
        }),
    };
    (matches && info.flags == CURSOR_SHOWING).then_some(info.hCursor)
}

fn system_cursors() -> Vec<(HCURSOR, WindowCursor)> {
    use WindowCursor::*;
    [
        (IDC_IBEAM, Text),
        (IDC_HAND, Hand),
        (IDC_CROSS, Crosshair),
        (IDC_SIZEWE, ResizeHorizontal),
        (IDC_SIZENS, ResizeVertical),
        (IDC_SIZENWSE, ResizeNwSe),
        (IDC_SIZENESW, ResizeNeSw),
        (IDC_SIZEALL, Move),
        (IDC_WAIT, Wait),
        (IDC_APPSTARTING, Progress),
        (IDC_NO, NotAllowed),
        (IDC_HELP, Help),
    ]
    .into_iter()
    .filter_map(|(id, shape)| unsafe { LoadCursorW(None, id).ok().map(|handle| (handle, shape)) })
    .collect()
}
