use crate::client::ClientHandle;
use eframe::egui::{self, Event, ImeEvent, Key, Modifiers, MouseWheelUnit, Pos2, Rect};
use std::collections::BTreeSet;

#[derive(Default)]
pub struct RemoteInput {
    keys: BTreeSet<u16>,
    buttons: BTreeSet<u8>,
    cursor: Option<Pos2>,
    composing: bool,
}

impl RemoteInput {
    pub fn release(&mut self, handle: &ClientHandle) {
        for key in std::mem::take(&mut self.keys) {
            handle.send_key(key, false);
        }
        for button in std::mem::take(&mut self.buttons) {
            handle.send_mouse_button(button, false);
        }
        self.composing = false;
    }

    pub fn forward(
        &mut self,
        ui: &egui::Ui,
        canvas: &egui::Response,
        handle: &ClientHandle,
        size: [u32; 2],
        view_only: bool,
    ) {
        let (focused, modifiers, events) = ui.input(|i| (i.focused, i.modifiers, i.events.clone()));
        if view_only || !focused {
            self.release(handle);
            return;
        }
        let area = canvas.rect;
        let on_canvas =
            |pos: Pos2| area.contains(pos) && ui.ctx().layer_id_at(pos) == Some(ui.layer_id());
        let clicked_canvas = events.iter().any(|event| {
            matches!(event, Event::PointerButton { pos, pressed: true, .. } if on_canvas(*pos))
        });
        if clicked_canvas {
            canvas.request_focus();
        }
        if !canvas.has_focus() {
            self.release(handle);
            return;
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
        let composing = self.composing
            || events.iter().any(|event| {
                matches!(
                    event,
                    Event::Ime(ImeEvent::Preedit(_) | ImeEvent::Commit(_))
                )
            });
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
                    if let Some(vk) = virtual_key(physical_key.unwrap_or(key)) {
                        if !pressed && self.keys.remove(&vk) {
                            handle.send_key(vk, false);
                        } else if pressed && !composing && !(unicode && is_printable_key(vk)) {
                            self.modifiers(handle, modifiers);
                            if self.keys.insert(vk) || repeat {
                                handle.send_key(vk, true);
                            }
                        }
                    }
                }
                Event::Copy => self.shortcut(handle, b'C'),
                Event::Cut => self.shortcut(handle, b'X'),
                Event::Paste(_) => self.shortcut(handle, b'V'),
                Event::Text(text) if !composing && (!text.is_ascii() || !normal_key) => {
                    send_text(handle, &text);
                }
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
        let ime_anchor = self
            .cursor
            .filter(|pos| area.contains(*pos))
            .unwrap_or(area.center());
        ui.ctx().output_mut(|output| {
            output.ime = Some(egui::output::IMEOutput {
                rect: area,
                cursor_rect: Rect::from_min_size(ime_anchor, egui::vec2(1.0, 18.0)),
            });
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
