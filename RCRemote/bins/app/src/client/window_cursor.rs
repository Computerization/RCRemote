use eframe::egui::ViewportId;
use rcremote::proto::WindowCursor;

#[derive(Default)]
pub(super) struct State {
    target: Option<(u32, ViewportId)>,
    seq: u32,
    shape: WindowCursor,
}

impl State {
    pub(super) fn track(&mut self, target: Option<(u32, ViewportId)>) -> Option<u32> {
        if self.target == target {
            return None;
        }
        self.target = target;
        self.seq = self.seq.wrapping_add(1);
        self.shape = WindowCursor::Arrow;
        Some(self.seq)
    }

    pub(super) fn leave(&mut self, viewport: ViewportId) -> Option<u32> {
        if self.target?.1 != viewport {
            return None;
        }
        self.track(None)
    }

    pub(super) fn update(&mut self, seq: u32, payload: &[u8]) -> Option<ViewportId> {
        let (_, viewport) = self.target?;
        if seq != self.seq {
            return None;
        }
        let shape = WindowCursor::decode(payload)?;
        (std::mem::replace(&mut self.shape, shape) != shape).then_some(viewport)
    }

    pub(super) fn shape(&self) -> WindowCursor {
        self.shape
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_updates_wake_only_the_current_window() {
        let mut state = State::default();
        let primary = ViewportId::ROOT;
        let secondary = ViewportId::from_hash_of("window");
        let first = state.track(Some((7, primary))).unwrap();
        assert_eq!(
            state.update(first, &[WindowCursor::Text as u8]),
            Some(primary)
        );
        assert_eq!(state.track(Some((7, primary))), None);
        assert_eq!(state.update(first, &[WindowCursor::Text as u8]), None);

        let next = state.track(Some((8, secondary))).unwrap();
        assert_eq!(state.shape(), WindowCursor::Arrow);
        assert_eq!(state.update(first, &[WindowCursor::Text as u8]), None);
        assert_eq!(state.update(next, &[u8::MAX]), None);
        assert_eq!(
            state.update(next, &[WindowCursor::ResizeNeSw as u8]),
            Some(secondary)
        );
        assert_eq!(state.shape(), WindowCursor::ResizeNeSw);

        assert!(state.leave(primary).is_none());
        assert_eq!(state.shape(), WindowCursor::ResizeNeSw);
        state.leave(secondary);
        assert_eq!(state.update(next, &[WindowCursor::Hand as u8]), None);
        assert_eq!(state.shape(), WindowCursor::Arrow);
    }
}
