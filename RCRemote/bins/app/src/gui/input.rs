use crate::client::ClientHandle;
use eframe::egui::{self, Event, Key, Modifiers, MouseWheelUnit, Pos2, Rect};
use std::collections::BTreeSet;

mod keyboard;
mod paste;
#[cfg(windows)]
mod windows;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CanvasInput {
    Enabled,
    Blocked,
    PressToFocus,
}

#[derive(Default)]
pub struct RemoteInput {
    keys: BTreeSet<u16>,
    buttons: BTreeSet<u8>,
    cursor: Option<Pos2>,
    paste: paste::Shortcut,
    offered_focus: bool,
    #[cfg(windows)]
    window: windows::CanvasWindow,
}

impl RemoteInput {
    pub fn release(&mut self, handle: &ClientHandle) {
        handle.set_clipboard_active(false);
        self.paste = paste::Shortcut::default();
        #[cfg(windows)]
        self.window.clear();
        for key in std::mem::take(&mut self.keys) {
            handle.send_key(key, false);
        }
        for button in std::mem::take(&mut self.buttons) {
            handle.send_mouse_button(button, false);
        }
        self.cursor = None;
    }

    /// Forward input in the canvas viewport and report whether it took input.
    /// An open controls panel requires a fresh press on the visible canvas.
    pub(super) fn forward(
        &mut self,
        ui: &egui::Ui,
        canvas: &egui::Response,
        handle: &ClientHandle,
        size: [u32; 2],
        mode: CanvasInput,
    ) -> bool {
        let ctx = ui.ctx();
        let to_viewport = ctx
            .layer_transform_to_global(canvas.layer_id)
            .unwrap_or_default();
        let area = to_viewport * canvas.rect;
        let visible = (to_viewport * canvas.interact_rect).intersect(ctx.screen_rect());
        if mode == CanvasInput::Blocked
            || !canvas.enabled()
            || !visible.is_positive()
            || !ui.memory(|memory| memory.allows_interaction(canvas.layer_id))
        {
            canvas.surrender_focus();
            self.release(handle);
            return false;
        }
        let (focused, modifiers, mut events) =
            ui.input(|i| (i.focused, i.modifiers, i.events.clone()));
        if !focused {
            self.release(handle);
            return false;
        }
        #[cfg(windows)]
        let mut strokes = self.window.take_strokes(&events);
        if let Some(index) = events
            .iter()
            .rposition(|event| matches!(event, Event::WindowFocused(false)))
        {
            self.release(handle);
            #[cfg(windows)]
            strokes.clear();
            events.drain(..=index);
        }
        let canvas_hit =
            canvas.contains_pointer() || canvas.is_pointer_button_down_on() || canvas.clicked();
        let on_canvas = |pos: Pos2| {
            canvas_hit && visible.contains(pos) && ctx.layer_id_at(pos) == Some(canvas.layer_id)
        };
        let offer_focus = !std::mem::replace(&mut self.offered_focus, true)
            && mode == CanvasInput::Enabled;
        if !focus_canvas(canvas, &mut events, mode == CanvasInput::PressToFocus, offer_focus, on_canvas) {
            self.release(handle);
            return false;
        }
        #[cfg(windows)]
        {
            // Pair native payloads with their events before any focus filtering.
            let kept = events.iter().filter(|event| windows::is_system_marker(event)).count();
            strokes.drain(..strokes.len().saturating_sub(kept));
            self.window.watch();
        }
        handle.set_clipboard_active(true);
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
        let mut input = keyboard::InputPass::default();
        #[cfg(windows)]
        let routed_shortcut = !strokes.is_empty();
        for (index, event) in events.iter().enumerate() {
            let forward = input.accepts(event, events.get(index + 1));
            match *event {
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
                    #[cfg(windows)]
                    let (key, physical_key, repeat) = match windows::decode(key, physical_key) {
                        Some(windows::NativeKey::Modifiers) => {
                            self.modifiers(handle, modifiers);
                            continue;
                        }
                        Some(windows::NativeKey::CapsLock) => {
                            self.key(handle, 0x14, pressed, true);
                            continue;
                        }
                        Some(windows::NativeKey::System) => {
                            if let Some(stroke) = strokes.pop_front() {
                                if stroke.down {
                                    self.modifiers(handle, stroke.modifiers);
                                }
                                self.key(handle, stroke.vk, stroke.down, true);
                            }
                            continue;
                        }
                        Some(windows::NativeKey::Shortcut(key)) => (key, None, true),
                        None => (key, physical_key, repeat),
                    };
                    if self.paste.key_event(key, pressed, modifiers) {
                        if forward {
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
                    if let Some(vk) = keyboard::virtual_key(physical_key.unwrap_or(key)) {
                        if pressed && forward {
                            self.modifiers(handle, modifiers);
                            if paste::is_shortcut(key, modifiers) {
                                handle.flush_clipboard_for_paste();
                            }
                            self.key(handle, vk, true, repeat);
                        } else if !pressed {
                            self.key(handle, vk, false, false);
                        }
                    }
                }
                Event::Copy if forward => self.shortcut(handle, b'C'),
                Event::Cut if forward => self.shortcut(handle, b'X'),
                Event::Paste(_) => {
                    if self.paste.text_event() && forward {
                        self.shortcut(handle, b'V');
                    }
                }
                Event::Text(ref text) if forward => send_text(handle, text),
                _ => {}
            }
        }
        #[cfg(windows)]
        let modifiers = if routed_shortcut { windows::physical_modifiers() } else { modifiers };
        self.modifiers(handle, modifiers);
        true
    }

    fn key(&mut self, handle: &ClientHandle, vk: u16, pressed: bool, repeat: bool) {
        let send = if pressed {
            self.keys.insert(vk) || repeat
        } else {
            self.keys.remove(&vk)
        };
        if send {
            handle.send_key(vk, pressed);
        }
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

fn focus_canvas(
    canvas: &egui::Response,
    events: &mut Vec<Event>,
    require_press: bool,
    offer_focus: bool,
    on_canvas: impl Fn(Pos2) -> bool,
) -> bool {
    if let Some((index, pos)) =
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
    {
        if !on_canvas(pos) {
            canvas.surrender_focus();
        } else if require_press || !canvas.has_focus() {
            canvas.request_focus();
            // The preceding key and IME events belonged to the previously focused widget.
            events.drain(..index);
        }
    } else if require_press {
        canvas.surrender_focus();
    } else if offer_focus && canvas.ctx.memory(|memory| memory.focused().is_none()) {
        canvas.request_focus();
        events.clear();
    }
    let focused = canvas.has_focus();
    if focused {
        // egui-winit enables local IME from the focused editor's output. Clear
        // any output left by an editor that drew before the canvas took focus.
        canvas.ctx.output_mut(|output| output.ime = None);
    }
    focused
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

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{pos2, vec2, ImeEvent, PointerButton};

    fn press(pos: Pos2) -> Event {
        Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed: true,
            modifiers: Modifiers::NONE,
        }
    }

    #[test]
    fn only_the_local_editor_enables_ime_when_focus_moves_to_and_from_canvas() {
        let ctx = egui::Context::default();
        let frame = |click_canvas| {
            ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let editor = egui::Id::new("editor");
                    ui.memory_mut(|memory| memory.request_focus(editor));
                    ui.add(egui::TextEdit::singleline(&mut String::new()).id(editor));
                    assert!(ctx.output(|output| output.ime.is_some()));

                    let area = Rect::from_min_size(pos2(30.0, 40.0), vec2(100.0, 100.0));
                    let canvas =
                        ui.interact(area, egui::Id::new("canvas"), egui::Sense::click_and_drag());
                    if click_canvas {
                        let mut events = vec![
                            Event::Ime(ImeEvent::Commit("旧".into())),
                            press(area.center()),
                            Event::Ime(ImeEvent::Commit("新".into())),
                        ];
                        assert!(focus_canvas(&canvas, &mut events, false, false, |pos| area.contains(pos)));
                        assert_eq!(events.len(), 2);
                        assert!(
                            matches!(&events[1], Event::Ime(ImeEvent::Commit(text)) if text == "新")
                        );
                    } else {
                        assert!(!focus_canvas(
                            &canvas,
                            &mut vec![press(Pos2::ZERO)],
                            false,
                            false,
                            |pos| area.contains(pos)
                        ));
                    }
                });
            })
        };
        assert!(frame(false).platform_output.ime.is_some());
        assert!(frame(true).platform_output.ime.is_none());
        assert!(frame(false).platform_output.ime.is_some());
    }
}
