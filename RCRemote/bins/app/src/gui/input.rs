use crate::client::ClientHandle;
use eframe::egui::{self, Event, ImeEvent, Key, Modifiers, MouseWheelUnit, Pos2, Rect};
use std::collections::BTreeSet;

mod ime;
mod paste;

#[derive(Default)]
pub struct RemoteInput {
    keys: BTreeSet<u16>,
    buttons: BTreeSet<u8>,
    cursor: Option<Pos2>,
    ime_anchor: ime::Anchor,
    composing: bool,
    paste: paste::Shortcut,
}

impl RemoteInput {
    pub fn release(&mut self, handle: &ClientHandle) {
        handle.set_clipboard_active(false);
        self.paste = paste::Shortcut::default();
        handle.set_ime_tracking(false);
        for key in std::mem::take(&mut self.keys) {
            handle.send_key(key, false);
        }
        for button in std::mem::take(&mut self.buttons) {
            handle.send_mouse_button(button, false);
        }
        self.cursor = None;
        self.composing = false;
    }

    /// Call in the viewport that owns the canvas. Pass `view_only` also while
    /// a local menu or dialog has exclusive use of the keyboard.
    pub fn forward(
        &mut self,
        ui: &egui::Ui,
        canvas: &egui::Response,
        handle: &ClientHandle,
        size: [u32; 2],
        view_only: bool,
    ) {
        let ctx = ui.ctx();
        let to_viewport = ctx
            .layer_transform_to_global(canvas.layer_id)
            .unwrap_or_default();
        let area = to_viewport * canvas.rect;
        let visible = (to_viewport * canvas.interact_rect).intersect(ctx.screen_rect());
        if view_only
            || !canvas.enabled()
            || !visible.is_positive()
            || !ui.memory(|memory| memory.allows_interaction(canvas.layer_id))
        {
            canvas.surrender_focus();
            self.release(handle);
            return;
        }
        let (focused, modifiers, mut events) =
            ui.input(|i| (i.focused, i.modifiers, i.events.clone()));
        if !focused {
            self.release(handle);
            return;
        }
        if let Some(index) = events
            .iter()
            .rposition(|event| matches!(event, Event::WindowFocused(false)))
        {
            self.release(handle);
            events.drain(..=index);
        }
        let canvas_hit =
            canvas.contains_pointer() || canvas.is_pointer_button_down_on() || canvas.clicked();
        let on_canvas = |pos: Pos2| {
            canvas_hit && visible.contains(pos) && ctx.layer_id_at(pos) == Some(canvas.layer_id)
        };
        focus_on_click(canvas, &mut events, on_canvas);
        if !canvas.has_focus() {
            self.release(handle);
            return;
        }
        handle.set_clipboard_active(true);
        handle.set_ime_tracking(true);
        if canvas.gained_focus() {
            // egui installs a focus filter once the widget has held focus for a pass.
            ctx.request_repaint();
        }
        ui.memory_mut(|memory| {
            memory.set_focus_lock_filter(
                canvas.id,
                egui::EventFilter {
                    tab: true,
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    escape: true,
                },
            );
        });
        let composing = self.composing || ime::has_composition(&events);
        let unicode = events
            .iter()
            .any(|event| matches!(event, Event::Text(text) if !text.is_ascii()));
        let normal_key = events.iter().any(|event| {
            matches!(event, Event::Key { key, physical_key, pressed: true, .. }
                if virtual_key(physical_key.unwrap_or(*key)).is_some_and(is_printable_key))
        });
        for event in events {
            match event {
                Event::PointerMoved(pos) => {
                    self.cursor = Some(pos);
                    if on_canvas(pos) || !self.buttons.is_empty() {
                        send_position(handle, pos, area, size);
                    }
                }
                Event::PointerGone => self.cursor = None,
                Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    ..
                } => {
                    self.cursor = Some(pos);
                    let button = button as u8;
                    if pressed && on_canvas(pos) && self.buttons.insert(button) {
                        if button == egui::PointerButton::Primary as u8 {
                            self.ime_anchor.record_click(pos, area);
                        }
                        send_position(handle, pos, area, size);
                        handle.send_mouse_button(button, true);
                    } else if !pressed && self.buttons.remove(&button) {
                        send_position(handle, pos, area, size);
                        handle.send_mouse_button(button, false);
                    }
                }
                Event::MouseWheel { unit, delta, .. } if self.cursor.is_some_and(on_canvas) => {
                    let scale = match unit {
                        MouseWheelUnit::Point => 4.0,
                        MouseWheelUnit::Line => 120.0,
                        MouseWheelUnit::Page => 360.0,
                    };
                    for (delta, horizontal) in [(delta.x, true), (delta.y, false)] {
                        let delta = (delta * scale).round() as i16;
                        if delta != 0 {
                            handle.send_wheel(delta, horizontal);
                        }
                    }
                }
                Event::Key {
                    key,
                    physical_key,
                    pressed,
                    repeat,
                    modifiers,
                } => {
                    if self.paste.key_event(key, pressed, modifiers) {
                        if !composing {
                            if key == Key::Insert {
                                self.modifiers(handle, modifiers);
                                handle.flush_clipboard_for_paste();
                                handle.send_key(0x2D, true);
                                handle.send_key(0x2D, false);
                            } else {
                                self.shortcut(handle, b'V');
                            }
                        }
                        continue;
                    }
                    if let Some(vk) = virtual_key(physical_key.unwrap_or(key)) {
                        if !pressed && self.keys.remove(&vk) {
                            handle.send_key(vk, false);
                        } else if pressed && !composing && !(unicode && is_printable_key(vk)) {
                            self.modifiers(handle, modifiers);
                            if self.keys.insert(vk) || repeat {
                                if paste::is_shortcut(key, modifiers) {
                                    handle.flush_clipboard_for_paste();
                                }
                                handle.send_key(vk, true);
                            }
                        }
                    }
                }
                Event::Copy if !composing => self.shortcut(handle, b'C'),
                Event::Cut if !composing => self.shortcut(handle, b'X'),
                Event::Paste(_) => {
                    self.paste.text_event();
                    if !composing {
                        self.shortcut(handle, b'V');
                    }
                }
                Event::Text(text) if !composing && (!text.is_ascii() || !normal_key) => {
                    send_text(handle, &text);
                }
                Event::Ime(ImeEvent::Enabled) if cfg!(windows) => self.composing = true,
                Event::Ime(ImeEvent::Preedit(text)) => self.composing = !text.is_empty(),
                Event::Ime(ImeEvent::Commit(text)) => {
                    self.composing = false;
                    send_text(handle, &text);
                }
                Event::Ime(ImeEvent::Disabled) => self.composing = false,
                _ => {}
            }
        }
        self.modifiers(handle, modifiers);
        let caret = handle.remote_caret(size);
        ctx.output_mut(|output| {
            output.ime = Some(self.ime_anchor.output_with_caret(area, visible, caret));
        });
    }

    fn modifiers(&mut self, handle: &ClientHandle, modifiers: Modifiers) {
        for (key, down) in [
            (0x10, modifiers.shift),
            (0x11, modifiers.ctrl || modifiers.command),
            (0x12, modifiers.alt),
        ] {
            if down && self.keys.insert(key) {
                handle.send_key(key, true);
            } else if !down && self.keys.remove(&key) {
                handle.send_key(key, false);
            }
        }
    }

    fn shortcut(&self, handle: &ClientHandle, key: u8) {
        if key == b'V' {
            handle.flush_clipboard_for_paste();
        }
        let ctrl_down = self.keys.contains(&0x11);
        if !ctrl_down {
            handle.send_key(0x11, true);
        }
        handle.send_key(u16::from(key), true);
        handle.send_key(u16::from(key), false);
        if !ctrl_down {
            handle.send_key(0x11, false);
        }
    }
}

fn focus_on_click(
    canvas: &egui::Response,
    events: &mut Vec<Event>,
    on_canvas: impl Fn(Pos2) -> bool,
) {
    let Some((index, pos)) =
        events
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, event)| match event {
                Event::PointerButton {
                    pos, pressed: true, ..
                } => Some((index, *pos)),
                _ => None,
            })
    else {
        return;
    };
    if !on_canvas(pos) {
        canvas.surrender_focus();
    } else if !canvas.has_focus() {
        canvas.request_focus();
        // The preceding key and IME events belonged to the previously focused widget.
        events.drain(..index);
    }
}

fn send_position(handle: &ClientHandle, pos: Pos2, area: Rect, [w, h]: [u32; 2]) {
    let x = ((pos.x - area.left()) / area.width()).clamp(0.0, 1.0);
    let y = ((pos.y - area.top()) / area.height()).clamp(0.0, 1.0);
    handle.send_mouse_move(
        (x * w.saturating_sub(1) as f32).round() as i32,
        (y * h.saturating_sub(1) as f32).round() as i32,
    );
}

fn send_text(handle: &ClientHandle, text: &str) {
    for units in text.encode_utf16().collect::<Vec<_>>().chunks(1024) {
        handle.send_text(units);
    }
}

fn is_printable_key(key: u16) -> bool {
    matches!(key, 0x20 | 0x30..=0x39 | 0x41..=0x5a | 0xba..=0xc0 | 0xdb..=0xde)
}

fn virtual_key(key: Key) -> Option<u16> {
    use Key::*;
    let code = match key {
        key if (A..=Z).contains(&key) => u16::from(b'A') + (key as u16 - A as u16),
        key if (Num0..=Num9).contains(&key) => u16::from(b'0') + (key as u16 - Num0 as u16),
        key if (F1..=F24).contains(&key) => 0x70 + (key as u16 - F1 as u16),
        Backspace => 0x08,
        Tab => 0x09,
        Enter => 0x0d,
        Escape => 0x1b,
        Space => 0x20,
        PageUp => 0x21,
        PageDown => 0x22,
        End => 0x23,
        Home => 0x24,
        ArrowLeft => 0x25,
        ArrowUp => 0x26,
        ArrowRight => 0x27,
        ArrowDown => 0x28,
        Insert => 0x2d,
        Delete => 0x2e,
        Colon | Semicolon => 0xba,
        Plus | Equals => 0xbb,
        Comma => 0xbc,
        Minus => 0xbd,
        Period => 0xbe,
        Questionmark | Slash => 0xbf,
        Backtick => 0xc0,
        OpenBracket | OpenCurlyBracket => 0xdb,
        Backslash | Pipe => 0xdc,
        CloseBracket | CloseCurlyBracket => 0xdd,
        Quote => 0xde,
        _ => return None,
    };
    Some(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{pos2, vec2, PointerButton};

    fn press(pos: Pos2) -> Event {
        Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed: true,
            modifiers: Modifiers::NONE,
        }
    }

    #[test]
    fn canvas_drops_previous_widgets_ime_events_when_claiming_focus() {
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let area = Rect::from_min_size(pos2(30.0, 40.0), vec2(100.0, 100.0));
                let canvas =
                    ui.interact(area, egui::Id::new("canvas"), egui::Sense::click_and_drag());
                let mut events = vec![
                    Event::Ime(ImeEvent::Commit("旧".into())),
                    press(area.center()),
                    Event::Ime(ImeEvent::Commit("新".into())),
                ];

                focus_on_click(&canvas, &mut events, |pos| area.contains(pos));
                assert!(canvas.has_focus());
                assert_eq!(events.len(), 2);
                assert!(matches!(&events[1], Event::Ime(ImeEvent::Commit(text)) if text == "新"));

                focus_on_click(&canvas, &mut vec![press(Pos2::ZERO)], |pos| {
                    area.contains(pos)
                });
                assert!(!canvas.has_focus());
            });
        });
    }
}
