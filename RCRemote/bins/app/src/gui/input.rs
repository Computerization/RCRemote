use crate::client::ClientHandle;
use eframe::egui::{self, Event, Key, Modifiers, MouseWheelUnit, Pos2, Rect};
use rcremote::proto::WindowCursor;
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
    window_cursor_tracking: Option<egui::ViewportId>,
    paste: paste::Shortcut,
    offered_focus: bool,
    recovery: InputRecovery,
    coordinate_space: Option<(egui::ViewportId, f32)>,
    local_ime: bool,
    forwarding: bool,
    preedit: String,
    ime_anchor: Option<Pos2>,
    #[cfg(windows)]
    window: windows::CanvasWindow,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum InputRecovery {
    #[default]
    Ready,
    DiscardFirstPass,
    AwaitPress,
    AwaitRelease,
}

impl InputRecovery {
    /// A new, unmodified canvas gesture rearms input. Its entire press and
    /// release passes are local, including clipboard, IME and native key events.
    fn discard(&mut self, clean_press: bool, neutral: bool) -> bool {
        *self = match *self {
            Self::Ready => return false,
            Self::DiscardFirstPass => Self::AwaitPress,
            Self::AwaitPress if clean_press => Self::AwaitRelease,
            Self::AwaitRelease if neutral => Self::Ready,
            _ => return true,
        };
        true
    }
}

impl RemoteInput {
    pub(super) fn suspend(&mut self, handle: Option<&ClientHandle>) {
        if let Some(handle) = handle {
            self.release(handle);
        }
        self.recovery = InputRecovery::DiscardFirstPass;
    }

    pub(super) fn awaiting_rearm(&self) -> bool {
        self.recovery != InputRecovery::Ready
    }

    fn coordinate_space_changed(&mut self, ctx: &egui::Context) -> bool {
        let current = (ctx.viewport_id(), ctx.pixels_per_point());
        self.coordinate_space.replace(current).is_some_and(|previous| previous != current)
    }

    pub fn release(&mut self, handle: &ClientHandle) {
        if let Some(viewport) = self.window_cursor_tracking.take() {
            handle.leave_pointer(viewport);
        }
        if std::mem::take(&mut self.local_ime) {
            handle.set_ime_tracking(false);
        }
        self.forwarding = false;
        self.preedit.clear();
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

    /// A background viewport can route pointer motion and scrolling without
    /// transferring keyboard, clipboard, IME or remote window focus.
    pub(super) fn hover_input(
        &mut self, ui: &egui::Ui, canvas: &egui::Response, handle: &ClientHandle,
        size: [u32; 2], mode: CanvasInput, epoch: u32,
    ) {
        let ctx = ui.ctx();
        let transform = ctx.layer_transform_to_global(canvas.layer_id).unwrap_or_default();
        let area = transform * canvas.rect;
        let visible = (transform * canvas.interact_rect).intersect(ctx.screen_rect());
        let pos = ui.input(|input| input.pointer.hover_pos()).filter(|&pos| {
            mode == CanvasInput::Enabled && epoch != u32::MAX && !self.awaiting_rearm()
                && canvas.enabled() && canvas.contains_pointer() && visible.contains(pos)
                && ctx.layer_id_at(pos) == Some(canvas.layer_id)
                && ui.memory(|memory| memory.allows_interaction(canvas.layer_id) && !memory.any_popup_open())
                && !ui.input(|input| input.pointer.any_down())
        });
        let Some(pos) = pos else {
            if let Some(viewport) = self.window_cursor_tracking.take() {
                handle.leave_pointer(viewport);
            }
            return;
        };
        let viewport = ctx.viewport_id();
        let entered = handle.track_pointer(epoch, Some(viewport));
        self.window_cursor_tracking = Some(viewport);
        ctx.set_cursor_icon(window_cursor_icon(handle.window_cursor()));
        let [x, y] = remote_position(pos, area, size);
        let mut moved = entered;
        let events = ui.input(|input| input.events.clone());
        {
            let start = events.iter().rposition(|event| matches!(event, Event::WindowFocused(false)))
                .map_or(0, |index| index + 1);
            let mut at = Some(pos);
            for event in &events[start..] {
                match event {
                    Event::PointerGone => at = None,
                    Event::PointerMoved(point) => {
                        at = Some(*point);
                        moved = true;
                    }
                    Event::MouseWheel { unit, delta, .. } => {
                        let Some(point) = at.filter(|p| visible.contains(*p)
                            && ctx.layer_id_at(*p) == Some(canvas.layer_id)) else { continue };
                        let [x, y] = remote_position(point, area, size);
                        handle.pointer_move(x, y, Some(epoch));
                        wheel_axes(*unit, *delta, |amount, horizontal| {
                            handle.pointer_wheel(amount, horizontal, Some(epoch));
                        });
                        moved = false;
                    }
                    _ => {}
                }
            }
        }
        if moved {
            handle.pointer_move(x, y, Some(epoch));
        }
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
        window_mode: bool,
    ) -> bool {
        let ctx = ui.ctx();
        let local_text = cfg!(windows) && window_mode;
        if self.coordinate_space_changed(ctx) {
            self.suspend(Some(handle));
        }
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
            if self.recovery == InputRecovery::AwaitRelease {
                self.recovery = InputRecovery::AwaitPress;
            }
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
            if self.recovery == InputRecovery::AwaitRelease {
                self.recovery = InputRecovery::AwaitPress;
            }
            events.drain(..=index);
        }
        let canvas_hit =
            canvas.contains_pointer() || canvas.is_pointer_button_down_on() || canvas.clicked();
        let on_canvas = |pos: Pos2| {
            canvas_hit && visible.contains(pos) && ctx.layer_id_at(pos) == Some(canvas.layer_id)
        };
        if self.awaiting_rearm() {
            let clean_press = modifiers == Modifiers::NONE && events.iter().rev().find_map(|event| {
                match event {
                    Event::PointerButton { pos, button, pressed: true, modifiers } => {
                        Some(*button == egui::PointerButton::Primary
                            && *modifiers == Modifiers::NONE
                            && on_canvas(*pos))
                    }
                    _ => None,
                }
            }).unwrap_or(false);
            let neutral = modifiers == Modifiers::NONE && !ui.input(|i| i.pointer.any_down());
            let previous = self.recovery;
            if self.recovery.discard(clean_press, neutral) {
                if previous == InputRecovery::AwaitPress && self.recovery == InputRecovery::AwaitRelease {
                    canvas.request_focus();
                    self.offered_focus = true;
                    ctx.output_mut(|output| output.ime = None);
                } else if self.recovery == InputRecovery::AwaitPress {
                    canvas.surrender_focus();
                }
                if previous != self.recovery {
                    ctx.request_repaint();
                }
                return false;
            }
        }
        let offer_focus = !std::mem::replace(&mut self.offered_focus, true)
            && mode == CanvasInput::Enabled;
        if !focus_canvas(canvas, &mut events, mode == CanvasInput::PressToFocus, offer_focus, on_canvas) {
            if self.forwarding || mode != CanvasInput::Enabled {
                self.release(handle);
            }
            if mode == CanvasInput::Enabled {
                self.hover_input(ui, canvas, handle, size, mode, handle.pointer_epoch());
            }
            return false;
        }
        #[cfg(windows)]
        {
            // Pair native payloads with their events before any focus filtering.
            let kept = events.iter().filter(|event| windows::is_system_marker(event)).count();
            strokes.drain(..strokes.len().saturating_sub(kept));
            self.window.watch(local_text);
        }
        self.forwarding = true;
        handle.set_clipboard_active(true);
        let cursor_pos = ui.input(|i| i.pointer.hover_pos())
            .filter(|&pos| on_canvas(pos) || !self.buttons.is_empty());
        if let Some(pos) = cursor_pos {
            if handle.track_window_cursor(Some(ctx.viewport_id())) && !events.iter().any(|event| matches!(event, Event::PointerMoved(_) | Event::PointerButton { .. })) {
                send_position(handle, pos, area, size);
            }
            self.window_cursor_tracking = Some(ctx.viewport_id());
            self.cursor = Some(pos);
            ctx.set_cursor_icon(window_cursor_icon(handle.window_cursor()));
        } else if let Some(viewport) = self.window_cursor_tracking.take() {
            handle.leave_pointer(viewport);
        }
        if window_mode || self.local_ime {
            handle.set_ime_tracking(window_mode);
        }
        self.local_ime = window_mode;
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
        let mut input = keyboard::InputPass::new(local_text);
        let mut discard_repeat_text = false;
        #[cfg(windows)]
        let routed_shortcut = !strokes.is_empty();
        for (index, event) in events.iter().enumerate() {
            let forward = input.accepts(event, events.get(index + 1));
            if std::mem::take(&mut discard_repeat_text) && matches!(event, Event::Text(_)) {
                continue;
            }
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
                    modifiers,
                } => {
                    self.cursor = Some(pos);
                    let button = button as u8;
                    if pressed && on_canvas(pos) && self.buttons.insert(button) {
                        if local_text { self.modifiers(handle, modifiers, true); }
                        self.ime_anchor = Some(egui::pos2((pos.x - area.left()) / area.width(), (pos.y - area.top()) / area.height()));
                        send_position(handle, pos, area, size);
                        handle.send_mouse_button(button, true);
                    } else if !pressed && self.buttons.remove(&button) {
                        send_position(handle, pos, area, size);
                        handle.send_mouse_button(button, false);
                    }
                }
                Event::MouseWheel { unit, delta, .. } if self.cursor.is_some_and(on_canvas) => {
                    wheel_axes(unit, delta, |amount, horizontal| handle.send_wheel(amount, horizontal));
                }
                Event::Key {
                    key,
                    physical_key,
                    pressed,
                    repeat,
                    modifiers,
                } => {
                    if pressed && window_mode && (!self.preedit.is_empty() || matches!(events.get(index + 1),
                        Some(Event::Ime(egui::ImeEvent::Preedit(_) | egui::ImeEvent::Commit(_))))) {
                        continue;
                    }
                    #[cfg(windows)]
                    let native = windows::decode(key, physical_key);
                    #[cfg(windows)]
                    let is_native = native.is_some();
                    #[cfg(not(windows))]
                    let is_native = false;
                    if repeat && pressed && !is_native && (forward || !local_text) {
                        let tracked = keyboard::virtual_key(physical_key.unwrap_or(key))
                            .is_some_and(|vk| self.keys.contains(&vk));
                        if !tracked {
                            discard_repeat_text = true;
                            continue;
                        }
                    }
                    #[cfg(windows)]
                    let (key, physical_key, repeat) = match native {
                        Some(windows::NativeKey::Modifiers) => {
                            self.modifiers(handle, modifiers, !local_text);
                            continue;
                        }
                        Some(windows::NativeKey::CapsLock) => {
                            if !local_text { self.key(handle, 0x14, pressed, true); }
                            continue;
                        }
                        Some(windows::NativeKey::System) => {
                            if let Some(stroke) = strokes.pop_front() {
                                if stroke.down {
                                    self.modifiers(handle, stroke.modifiers, true);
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
                                self.modifiers(handle, modifiers, true);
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
                            self.modifiers(handle, modifiers, true);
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
                Event::Text(ref text) if forward && self.preedit.is_empty() => {
                    self.text(handle, text, local_text);
                }
                Event::Ime(egui::ImeEvent::Preedit(ref text)) if window_mode => {
                    self.preedit.clone_from(text);
                }
                Event::Ime(egui::ImeEvent::Commit(ref text)) if window_mode => {
                    self.preedit.clear();
                    self.text(handle, text, local_text);
                }
                Event::Ime(egui::ImeEvent::Disabled) => self.preedit.clear(),
                _ => {}
            }
        }
        if window_mode {
            let cursor_rect = if let Some([left, top, right, bottom]) = handle.remote_caret(size) {
                egui::Rect::from_min_max(area.lerp_inside(egui::vec2(left, top)), area.lerp_inside(egui::vec2(right, bottom)))
            } else {
                let anchor = self.ime_anchor.unwrap_or(egui::pos2(0.04, 0.1));
                egui::Rect::from_min_size(area.lerp_inside(anchor.to_vec2()), egui::vec2(1.0, 18.0))
            };
            // egui-winit 0.31 positions the native candidate UI with `rect`.
            ctx.output_mut(|output| output.ime = Some(egui::output::IMEOutput { rect: cursor_rect, cursor_rect }));
            if !self.preedit.is_empty() {
                let palette = super::theme::palette();
                let ink = super::theme::color(palette.bar_ink);
                let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, canvas.id.with("ime-preedit")));
                let text = painter.layout(self.preedit.clone(), egui::FontId::proportional(15.0), ink, (visible.width() - 16.0).max(40.0));
                let size = text.size() + egui::vec2(12.0, 6.0);
                let left = cursor_rect.left().min(visible.right() - size.x).max(visible.left());
                let top = (cursor_rect.top() - size.y - 2.0).max(visible.top());
                let bounds = Rect::from_min_size(egui::pos2(left, top), size);
                painter.rect_filled(bounds, 5, super::theme::color(palette.bar));
                painter.galley(bounds.min + egui::vec2(6.0, 3.0), text, ink);
            }
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
        #[cfg(windows)]
        let modifiers = if routed_shortcut { windows::physical_modifiers() } else { modifiers };
        self.modifiers(handle, modifiers, !local_text);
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

    fn modifiers(&mut self, handle: &ClientHandle, modifiers: Modifiers, send_press: bool) {
        for (key, down) in [
            (0x10, modifiers.shift),
            (0x11, modifiers.ctrl || modifiers.command),
            (0x12, modifiers.alt),
        ] {
            if down && send_press && self.keys.insert(key) {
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

    fn text(&mut self, handle: &ClientHandle, text: &str, local_text: bool) {
        if local_text {
            // A shortcut can finish in the same pass as the next text event.
            // Clear remote modifiers before injecting committed Unicode.
            self.modifiers(handle, Modifiers::NONE, false);
        }
        for units in text.encode_utf16().collect::<Vec<_>>().chunks(1024) {
            handle.send_text(units);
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

fn window_cursor_icon(cursor: WindowCursor) -> egui::CursorIcon {
    match cursor {
        WindowCursor::Arrow => egui::CursorIcon::Default,
        WindowCursor::Text => egui::CursorIcon::Text,
        WindowCursor::Hand => egui::CursorIcon::PointingHand,
        WindowCursor::Crosshair => egui::CursorIcon::Crosshair,
        WindowCursor::ResizeHorizontal => egui::CursorIcon::ResizeHorizontal,
        WindowCursor::ResizeVertical => egui::CursorIcon::ResizeVertical,
        WindowCursor::ResizeNwSe => egui::CursorIcon::ResizeNwSe,
        WindowCursor::ResizeNeSw => egui::CursorIcon::ResizeNeSw,
        WindowCursor::Move => egui::CursorIcon::Move,
        WindowCursor::Wait => egui::CursorIcon::Wait,
        WindowCursor::Progress => egui::CursorIcon::Progress,
        WindowCursor::NotAllowed => egui::CursorIcon::NotAllowed,
        WindowCursor::Help => egui::CursorIcon::Help,
    }
}

fn wheel_axes(unit: MouseWheelUnit, delta: egui::Vec2, mut send: impl FnMut(i16, bool)) {
    let scale = match unit {
        MouseWheelUnit::Point => 4.0,
        MouseWheelUnit::Line => 120.0,
        MouseWheelUnit::Page => 360.0,
    };
    for (value, horizontal) in [(delta.x, true), (delta.y, false)] {
        let amount = (value * scale).round() as i16;
        if amount != 0 {
            send(amount, horizontal);
        }
    }
}

fn send_position(handle: &ClientHandle, pos: Pos2, area: Rect, size: [u32; 2]) {
    let [x, y] = remote_position(pos, area, size);
    handle.send_mouse_move(x, y);
}

fn remote_position(pos: Pos2, area: Rect, [w, h]: [u32; 2]) -> [i32; 2] {
    let x = ((pos.x - area.left()) / area.width()).clamp(0.0, 1.0);
    let y = ((pos.y - area.top()) / area.height()).clamp(0.0, 1.0);
    [
        (x * w.saturating_sub(1) as f32).round() as i32,
        (y * h.saturating_sub(1) as f32).round() as i32,
    ]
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
    fn dpi_transitions_keep_remote_coordinates_in_points() {
        let ctx = egui::Context::default();
        let mut input = RemoteInput::default();
        for (dpi, changed) in [(1.0, false), (1.25, true), (2.0, true), (2.0, false), (1.0, true)] {
            let mut raw = egui::RawInput::default();
            raw.viewports.get_mut(&egui::ViewportId::ROOT).unwrap().native_pixels_per_point = Some(dpi);
            let _ = ctx.run(raw, |ctx| {
                assert_eq!(ctx.pixels_per_point(), dpi);
                assert_eq!(input.coordinate_space_changed(ctx), changed);
                // A window with the same physical size has a different logical
                // canvas and cursor at each scale. Both belong to the same space.
                let area = Rect::from_min_size(pos2(80.0 / dpi, 40.0 / dpi), vec2(800.0, 400.0) / dpi);
                let pointer = pos2(680.0 / dpi, 240.0 / dpi);
                assert_eq!(remote_position(pointer, area, [1601, 901]), [1200, 450]);
                assert_eq!(remote_position(area.max + vec2(8.0, 8.0), area, [1601, 901]), [1600, 900]);
            });
        }
    }

    #[test]
    fn recovery_consumes_the_first_pass_and_entire_rearm_gesture() {
        let mut recovery = InputRecovery::DiscardFirstPass;
        assert!(recovery.discard(true, true));
        assert!(recovery.discard(false, true));
        assert!(recovery.discard(true, false));
        assert!(recovery.discard(false, false));
        assert!(recovery.discard(false, true));
        assert!(!recovery.discard(false, true));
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
