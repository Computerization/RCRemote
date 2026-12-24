use rcremote::proto::{DesktopCaret, Reader};

#[derive(Default)]
pub(super) struct State {
    subscription: u32,
    tracking: bool,
    position: Option<DesktopCaret>,
    viewport: Option<Viewport>,
}

impl State {
    pub(super) fn set_tracking(&mut self, tracking: bool) -> Option<u32> {
        if self.tracking == tracking {
            return None;
        }
        self.subscription = self.subscription.wrapping_add(1);
        self.tracking = tracking;
        self.position = None;
        Some(self.subscription)
    }

    pub(super) fn update(&mut self, seq: u32, payload: &[u8]) -> bool {
        if !self.tracking || seq != self.subscription {
            return false;
        }
        let Ok(position) = DesktopCaret::decode(payload) else {
            return false;
        };
        let changed = self.position != position;
        self.position = position;
        changed
    }

    pub(super) fn set_viewport(&mut self, size: [u32; 2], monitors: usize, reader: Reader<'_>) {
        self.viewport = read_viewport(size, monitors, reader).ok();
    }

    pub(super) fn normalized(&self, screen_size: [u32; 2]) -> Option<[f32; 4]> {
        let viewport = self.viewport.as_ref()?;
        if viewport.size != screen_size {
            return None;
        }
        viewport.normalize(self.position?)
    }

    pub(super) fn normalized_window(&self, size: [u32; 2]) -> Option<[f32; 4]> {
        Viewport { origin: [0, 0], size }.normalize(self.position?)
    }
}

struct Viewport {
    origin: [i32; 2],
    size: [u32; 2],
}

impl Viewport {
    fn normalize(&self, caret: DesktopCaret) -> Option<[f32; 4]> {
        let [w, h] = self.size.map(i64::from);
        let [x, y] = self.origin.map(i64::from);
        let left = i64::from(caret.left) - x;
        let top = i64::from(caret.top) - y;
        let right = (i64::from(caret.right) - x).max(left + 1);
        let bottom = i64::from(caret.bottom) - y;
        if w == 0 || h == 0 || left >= w || top >= h || right <= 0 || bottom <= 0 {
            return None;
        }
        Some([
            left.max(0) as f32 / w as f32,
            top.max(0) as f32 / h as f32,
            right.min(w) as f32 / w as f32,
            bottom.min(h) as f32 / h as f32,
        ])
    }
}

fn read_viewport(
    size: [u32; 2],
    monitors: usize,
    mut reader: Reader<'_>,
) -> Result<Viewport, String> {
    for _ in 0..monitors {
        let name_len = reader.u32()? as usize;
        reader.take(name_len)?;
        reader.take(4 * 4 + 1)?; // Monitor origin, size and primary flag.
    }
    Ok(Viewport {
        origin: [reader.i32()?, reader.i32()?],
        size,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcremote::proto::Writer;

    #[test]
    fn maps_caret_on_negative_origin_monitor_and_rejects_off_screen() {
        let mut wire = Writer::new();
        wire.str("left").i32(-800).i32(-400).i32(800).i32(400).u8(0);
        wire.i32(-800).i32(-400);
        let size = [800, 400];
        let mut state = State::default();
        state.set_viewport(size, 1, Reader::new(&wire.buf));
        let seq = state.set_tracking(true).unwrap();
        let caret = DesktopCaret {
            left: -600,
            top: -200,
            right: -598,
            bottom: -180,
        };
        assert!(state.update(seq, &caret.encode()));
        assert_eq!(state.normalized(size), Some([0.25, 0.5, 0.2525, 0.55]));
        assert!(state.normalized([1280, 720]).is_none());

        let off_screen = DesktopCaret {
            left: 50,
            right: 51,
            ..caret
        };
        assert!(state.update(seq, &off_screen.encode()));
        assert!(state.normalized(size).is_none());
        state.set_viewport(size, 1, Reader::new(&[]));
        assert!(state.normalized(size).is_none());
    }

    #[test]
    fn clears_tracking_and_ignores_old_or_malformed_samples() {
        let mut state = State::default();
        let caret = DesktopCaret {
            left: 12,
            top: 34,
            right: 12,
            bottom: 52,
        };
        let initial = state.set_tracking(true).unwrap();
        assert!(state.update(initial, &caret.encode()));
        assert!(!state.update(initial, &caret.encode()));
        assert_eq!(state.set_tracking(true), None);
        assert!(!state.update(initial, &[1]));
        assert_eq!(state.position, Some(caret));
        assert!(state.update(initial, &[]));
        assert_eq!(state.position, None);
        state.set_tracking(false);
        assert!(!state.update(initial, &caret.encode()));
        let renewed = state.set_tracking(true).unwrap();
        assert!(!state.update(initial, &caret.encode()));
        assert!(state.update(renewed, &caret.encode()));
    }
}
