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

pub(super) struct InputPass<'a> {
    pub(super) composing: bool,
    commit_echo: Option<&'a str>,
    text_sent_as_key: bool,
}

impl<'a> InputPass<'a> {
    pub(super) fn new(composing: bool) -> Self {
        Self {
            composing,
            commit_echo: None,
            text_sent_as_key: false,
        }
    }

    /// Decide whether to forward this keyboard action. The caller still releases
    /// any key already held on the host, even when the IME consumes its key-up.
    pub(super) fn accepts(&mut self, event: &'a Event, next: Option<&Event>) -> bool {
        let text_sent_as_key = std::mem::take(&mut self.text_sent_as_key);
        match event {
            Event::Ime(ImeEvent::Enabled) => {
                // On Windows Enabled marks the start of composition; elsewhere
                // it can mean that the input method is merely available.
                self.composing |= cfg!(windows);
                self.commit_echo = None;
            }
            Event::Ime(ImeEvent::Preedit(text)) => {
                self.composing = !text.is_empty();
                if self.composing {
                    self.commit_echo = None;
                }
            }
            Event::Ime(ImeEvent::Commit(text)) => {
                self.composing = false;
                self.commit_echo = Some(text);
                return true;
            }
            Event::Ime(ImeEvent::Disabled) => self.composing = false,
            Event::Text(text) => {
                let echo = self.commit_echo.take() == Some(text.as_str());
                let precedes_commit =
                    matches!(next, Some(Event::Ime(ImeEvent::Commit(commit))) if commit == text);
                return !self.composing && !echo && !precedes_commit && !text_sent_as_key;
            }
            Event::Key {
                key,
                physical_key,
                pressed: true,
                modifiers,
                ..
            } => {
                self.commit_echo = None;
                // egui-winit appends Text immediately after the Key that produced
                // it. Use the physical key for ASCII and the text for Unicode.
                if let Some(Event::Text(text)) = next {
                    let printable = super::virtual_key(physical_key.unwrap_or(*key))
                        .is_some_and(super::is_printable_key);
                    if printable && !modifiers.ctrl && !modifiers.command && !modifiers.mac_cmd {
                        self.text_sent_as_key = text.len() == 1 && text.is_ascii();
                        return !self.composing && (self.text_sent_as_key || text.is_empty());
                    }
                }
            }
            Event::Copy | Event::Cut | Event::Paste(_) | Event::PointerButton { .. } => {
                self.commit_echo = None;
            }
            _ => {}
        }
        !self.composing
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{pos2, Key, Modifiers};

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

    fn key(key: Key, pressed: bool) -> Event {
        Event::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat: false,
            modifiers: Modifiers::NONE,
        }
    }

    fn text(value: &str) -> Event {
        Event::Text(value.into())
    }

    fn commit(value: &str) -> Event {
        Event::Ime(ImeEvent::Commit(value.into()))
    }

    fn actions(events: &[Event], composing: &mut bool) -> Vec<Event> {
        let mut pass = InputPass::new(*composing);
        let mut forwarded = Vec::new();
        for (i, event) in events.iter().enumerate() {
            if pass.accepts(event, events.get(i + 1))
                && matches!(
                    event,
                    Event::Key { .. }
                        | Event::Text(_)
                        | Event::Ime(ImeEvent::Commit(_))
                        | Event::Copy
                )
            {
                forwarded.push(event.clone());
            }
        }
        *composing = pass.composing;
        forwarded
    }

    #[test]
    fn commit_and_disable_preserve_the_following_key_pair_and_standalone_text() {
        let mut composing = true;
        let events = [
            key(Key::Enter, true),
            commit("中"),
            Event::Ime(ImeEvent::Disabled),
            text("中"),
            key(Key::A, true),
            text("a"),
            key(Key::A, false),
            text("b"),
            key(Key::ArrowLeft, true),
            key(Key::ArrowLeft, false),
            Event::Copy,
        ];
        assert_eq!(
            actions(&events, &mut composing),
            [
                commit("中"),
                key(Key::A, true),
                key(Key::A, false),
                text("b"),
                key(Key::ArrowLeft, true),
                key(Key::ArrowLeft, false),
                Event::Copy,
            ]
        );
        assert!(!composing);
    }

    #[test]
    fn only_matching_commit_echo_is_removed_and_a_new_press_starts_new_input() {
        let mut composing = false;
        for events in [
            vec![text("中"), commit("中"), text("a")],
            vec![commit("中"), text("中"), text("a")],
            vec![commit("中"), text("a")],
        ] {
            assert_eq!(actions(&events, &mut composing), [commit("中"), text("a")]);
        }
        assert_eq!(
            actions(&[commit("中"), text("a"), text("中")], &mut composing),
            [commit("中"), text("a"), text("中")]
        );
        assert_eq!(
            actions(
                &[commit("中"), key(Key::A, true), text("中")],
                &mut composing
            ),
            [commit("中"), text("中")]
        );
        assert_eq!(
            actions(&[commit("中"), commit("中")], &mut composing),
            [commit("中"), commit("中")]
        );
    }

    #[test]
    fn preedit_spans_passes_and_cancel_restores_input_immediately() {
        let mut composing = false;
        let preedit = Event::Ime(ImeEvent::Preedit("zh".into()));
        assert_eq!(
            actions(
                &[text("x"), preedit, key(Key::Z, true), text("z")],
                &mut composing
            ),
            [text("x")]
        );
        assert!(composing);
        assert_eq!(
            actions(
                &[
                    text("zh"),
                    Event::Ime(ImeEvent::Preedit(String::new())),
                    text("a")
                ],
                &mut composing
            ),
            [text("a")]
        );
        assert!(!composing);
        actions(&[Event::Ime(ImeEvent::Enabled)], &mut composing);
        assert_eq!(composing, cfg!(windows));
        assert_eq!(
            actions(&[Event::Ime(ImeEvent::Disabled), text("b")], &mut composing),
            [text("b")]
        );
    }

    #[test]
    fn unicode_key_text_does_not_change_how_neighboring_ascii_keys_are_forwarded() {
        let events = [
            key(Key::A, true),
            text("a"),
            key(Key::A, false),
            key(Key::E, true),
            text("é"),
            key(Key::B, true),
            text("b"),
            text("c"),
        ];
        assert_eq!(
            actions(&events, &mut false),
            [
                key(Key::A, true),
                key(Key::A, false),
                text("é"),
                key(Key::B, true),
                text("c"),
            ]
        );
    }
}
