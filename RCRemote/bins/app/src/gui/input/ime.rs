use eframe::egui::{output::IMEOutput, vec2, Event, ImeEvent, Pos2, Rect, Vec2};

#[derive(Default)]
pub(super) struct Anchor {
    // The protocol does not report the host's text caret. The last primary click
    // is our best estimate and stays at the same place when the canvas resizes.
    last_click: Option<Vec2>,
}

impl Anchor {
    pub(super) fn record_click(&mut self, pos: Pos2, canvas: Rect) {
        self.last_click = Some((pos - canvas.min) / canvas.size());
    }

    pub(super) fn output_with_caret(
        &self,
        canvas: Rect,
        visible: Rect,
        remote: Option<[f32; 4]>,
    ) -> IMEOutput {
        let remote = remote.map(|[left, top, right, bottom]| {
            Rect::from_min_max(
                canvas.lerp_inside(vec2(left, top)),
                canvas.lerp_inside(vec2(right, bottom)),
            )
        });
        let (pos, size) = if let Some(remote) = remote.filter(|rect| visible.intersects(*rect)) {
            (remote.min, remote.size().max(vec2(1.0, 1.0)))
        } else {
            let pos = self
                .last_click
                .map_or_else(|| visible.center(), |fraction| canvas.lerp_inside(fraction));
            (pos, vec2(1.0, 18.0))
        };
        let size = size.min(visible.size());
        let pos = pos.clamp(visible.min, visible.max - size);
        let caret = Rect::from_min_size(pos, size);
        // egui-winit 0.31 uses rect (not cursor_rect) for set_ime_cursor_area.
        // Both fields are viewport-relative logical points. egui-winit handles DPI.
        IMEOutput {
            rect: caret,
            cursor_rect: caret,
        }
    }
}

pub(super) fn has_composition(events: &[Event]) -> bool {
    events.iter().any(|event| match event {
        // Windows emits Enabled at WM_IME_STARTCOMPOSITION. Include it even
        // when the first Preedit arrives in a later pass.
        Event::Ime(ImeEvent::Enabled) => cfg!(windows),
        Event::Ime(ImeEvent::Preedit(_) | ImeEvent::Commit(_)) => true,
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::pos2;

    #[test]
    fn candidate_uses_the_click_for_both_ime_rectangles() {
        let mut anchor = Anchor::default();
        let canvas = Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0));
        anchor.record_click(pos2(200.0, 150.0), canvas);
        let resized = Rect::from_min_size(pos2(30.0, 20.0), vec2(400.0, 200.0));

        let output = anchor.output_with_caret(resized, resized, None);
        assert_eq!(output.rect.min, pos2(130.0, 70.0));
        assert_eq!(output.rect.size(), vec2(1.0, 18.0));
        assert_eq!(output.rect, output.cursor_rect);
    }

    #[test]
    fn candidate_is_inside_the_visible_canvas_even_without_a_click() {
        let mut anchor = Anchor::default();
        let canvas = Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0));
        let visible = Rect::from_min_max(pos2(40.0, 30.0), pos2(700.0, 500.0));
        assert_eq!(
            anchor.output_with_caret(canvas, visible, None).rect.min,
            visible.center()
        );

        anchor.record_click(canvas.max, canvas);
        assert_eq!(
            anchor.output_with_caret(canvas, visible, None).rect.max,
            visible.max
        );
    }

    #[test]
    fn actual_caret_takes_precedence_over_the_click() {
        let mut anchor = Anchor::default();
        let canvas = Rect::from_min_size(pos2(120.0, 60.0), vec2(400.0, 300.0));
        anchor.record_click(pos2(180.0, 100.0), canvas);
        let output = anchor.output_with_caret(canvas, canvas, Some([0.5, 0.25, 0.51, 0.30]));
        assert_eq!(output.rect.min, pos2(320.0, 135.0));
        assert_eq!(output.rect.max, pos2(324.0, 150.0));

        let clipped = Rect::from_min_max(canvas.min, pos2(275.0, 250.0));
        let output = anchor.output_with_caret(canvas, clipped, Some([0.5, 0.25, 0.51, 0.30]));
        assert_eq!(output.rect.min, pos2(180.0, 100.0));
    }

    #[test]
    fn ime_commit_suppresses_alternate_text_in_the_same_pass() {
        assert!(!has_composition(&[Event::Text("1".into())]));
        assert!(has_composition(&[
            Event::Text("ni".into()),
            Event::Ime(ImeEvent::Commit("你".into())),
        ]));
        assert_eq!(
            has_composition(&[Event::Ime(ImeEvent::Enabled)]),
            cfg!(windows),
        );
    }
}
