use eframe::egui::{Key, Modifiers};

pub(super) fn is_shortcut(key: Key, modifiers: Modifiers) -> bool {
    key == Key::Paste
        || (key == Key::V && (modifiers.command || modifiers.ctrl))
        || (key == Key::Insert && modifiers.shift)
}

// egui-winit consumes native paste presses to read text, and emits no Paste
// event at all for images. Preserve the down event on a focused Windows canvas.
#[cfg(windows)]
#[derive(Default)]
struct CanvasWindow {
    hook: usize,
}

#[cfg(windows)]
mod win {
    use super::CanvasWindow;
    use std::cell::Cell;
    use windows::Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        System::Threading::GetCurrentThreadId,
        UI::{
            Input::KeyboardAndMouse::{GetFocus, GetKeyState, VK_CONTROL, VK_F24},
            WindowsAndMessaging::{
                CallNextHookEx, SetWindowsHookExW, UnhookWindowsHookEx, HHOOK, MSG, PM_REMOVE,
                WH_GETMESSAGE, WM_KEYDOWN, WM_KEYUP,
            },
        },
    };

    #[derive(Default, Clone, Copy)]
    struct Listening {
        hook: usize,
        hwnd: usize,
        held: bool,
    }
    std::thread_local! { static CANVAS: Cell<Listening> = Cell::default(); }

    // Observe only the current UI thread and the canvas window. The logical
    // F24 / physical V pair carries the press through winit's ordered event
    // queue without also generating a text Paste. A real F24 stays F24/F24.
    unsafe extern "system" fn before_dispatch(
        code: i32,
        removed: WPARAM,
        payload: LPARAM,
    ) -> LRESULT {
        if code == 0 && removed.0 == PM_REMOVE.0 as usize {
            let msg = &mut *(payload.0 as *mut MSG);
            CANVAS.with(|slot| {
                let mut active = slot.get();
                if active.hwnd != msg.hwnd.0 as usize
                    || active.hook == 0
                    || msg.wParam.0 != b'V' as usize
                    || !matches!(msg.message, WM_KEYDOWN | WM_KEYUP)
                {
                    return;
                }
                let starts = msg.message == WM_KEYDOWN
                    && (msg.lParam.0 & (1 << 30)) == 0
                    && GetKeyState(VK_CONTROL.0 as i32) < 0;
                if starts || active.held {
                    active.held = msg.message == WM_KEYDOWN;
                    slot.set(active);
                    msg.wParam = WPARAM(VK_F24.0 as usize);
                    msg.lParam.0 = (msg.lParam.0 & !0x01ff0000) | (0x2f << 16);
                }
            });
        }
        CallNextHookEx(None, code, removed, payload)
    }

    impl CanvasWindow {
        pub(super) fn watch(&mut self) {
            self.watch_window(unsafe { GetFocus() });
        }

        fn watch_window(&mut self, hwnd: HWND) {
            CANVAS.with(|slot| unsafe {
                let active = slot.get();
                if self.hook != 0 && active.hook == self.hook && active.hwnd == hwnd.0 as usize {
                    return;
                }
                if hwnd.0.is_null() {
                    self.clear();
                    return;
                }
                if let Ok(hook) = SetWindowsHookExW(
                    WH_GETMESSAGE,
                    Some(before_dispatch),
                    None,
                    GetCurrentThreadId(),
                ) {
                    if active.hook != 0 {
                        let _ = UnhookWindowsHookEx(HHOOK(active.hook as _));
                    }
                    self.hook = hook.0 as usize;
                    slot.set(Listening {
                        hook: self.hook,
                        hwnd: hwnd.0 as usize,
                        held: false,
                    });
                }
            });
        }

        fn clear(&mut self) {
            CANVAS.with(|slot| {
                if self.hook != 0 && slot.get().hook == self.hook {
                    slot.set(Listening::default());
                    unsafe {
                        let _ = UnhookWindowsHookEx(HHOOK(self.hook as _));
                    }
                }
            });
            self.hook = 0;
        }
    }

    impl Drop for CanvasWindow {
        fn drop(&mut self) {
            self.clear();
        }
    }

    #[cfg(test)]
    #[test]
    fn hidden_window_preserves_keydown_and_matches_keyup_after_ctrl_is_released() {
        use windows::core::w;
        use windows::Win32::UI::{
            Input::KeyboardAndMouse::{GetKeyboardState, SetKeyboardState},
            WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, PeekMessageW, PostMessageW, HWND_MESSAGE,
                WINDOW_EX_STYLE, WINDOW_STYLE,
            },
        };
        unsafe {
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                None,
                None,
                None,
            )
            .unwrap();
            let mut window = CanvasWindow::default();
            window.watch_window(hwnd);
            let mut saved = [0; 256];
            GetKeyboardState(&mut saved).unwrap();
            let mut state = saved;
            let event = |kind, lparam| {
                PostMessageW(hwnd, kind, WPARAM(b'V' as usize), LPARAM(lparam)).unwrap();
                let mut msg = MSG::default();
                assert!(PeekMessageW(&mut msg, hwnd, kind, kind, PM_REMOVE).as_bool());
                (msg.wParam.0, (msg.lParam.0 >> 16) & 0xff)
            };
            state[VK_CONTROL.0 as usize] = 0x80;
            SetKeyboardState(&state).unwrap();
            let down = event(WM_KEYDOWN, 0x2f0001);
            state[VK_CONTROL.0 as usize] = 0;
            SetKeyboardState(&state).unwrap();
            let up = event(WM_KEYUP, 0xc02f0001u32 as isize);
            let plain = event(WM_KEYDOWN, 0x2f0001);
            SetKeyboardState(&saved).unwrap();
            drop(window);
            DestroyWindow(hwnd).unwrap();
            let captured = (VK_F24.0 as usize, 0x2f);
            assert_eq!((down, up), (captured, captured));
            assert_eq!(plain, (b'V' as usize, 0x2f));
        }
    }
}

#[derive(Default)]
pub(super) struct Shortcut {
    pressed: [bool; 3],
    delivered: bool,
    #[cfg(windows)]
    window: CanvasWindow,
}

impl Shortcut {
    pub(super) fn watch(&mut self) {
        #[cfg(windows)]
        self.window.watch();
    }

    pub(super) fn text_event(&mut self) -> bool {
        let handled_at_press = self.delivered && self.pressed.iter().any(|p| *p);
        self.delivered = true;
        !handled_at_press
    }

    pub(super) fn native_press(&mut self) {
        self.pressed[0] = true;
        self.delivered = true;
    }

    pub(super) fn key_event(&mut self, key: Key, pressed: bool, modifiers: Modifiers) -> bool {
        let slot = match key {
            Key::V => 0,
            Key::Insert => 1,
            Key::Paste => 2,
            _ => return false,
        };
        if pressed {
            self.pressed[slot] = true;
            self.delivered = is_shortcut(key, modifiers);
            return key == Key::Paste;
        }
        let had_press = std::mem::take(&mut self.pressed[slot]);
        let delivered = std::mem::take(&mut self.delivered);
        #[cfg(windows)]
        if key == Key::V && self.window.hook != 0 {
            // Down was handled before translation. An orphan up could belong
            // to an editor that owned focus before the current canvas.
            return false;
        }
        // Other backends consume V down only for paste. A normal V always has
        // a matching down; the consumed key's release may have no modifiers left.
        !had_press && !delivered && (key == Key::V || is_shortcut(key, modifiers))
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_only_paste_recovers_the_consumed_press() {
        let mut shortcut = Shortcut::default();
        assert!(shortcut.key_event(Key::V, false, Modifiers::COMMAND));
        assert!(shortcut.key_event(Key::Insert, false, Modifiers::SHIFT));
        assert!(shortcut.key_event(Key::Paste, false, Modifiers::NONE));
        assert!(shortcut.key_event(Key::V, false, Modifiers::NONE));
    }

    #[test]
    fn native_press_is_one_paste_for_images_or_text_in_either_release_order() {
        for modifiers_at_release in [Modifiers::NONE, Modifiers::CTRL] {
            for has_text in [false, true] {
                let mut shortcut = Shortcut::default();
                shortcut.native_press();
                let mut taps = 1;
                if has_text && shortcut.text_event() {
                    taps += 1;
                }
                if shortcut.key_event(Key::V, false, modifiers_at_release) {
                    taps += 1;
                }
                assert_eq!(taps, 1);
                assert!(!shortcut.key_event(Key::V, true, Modifiers::NONE));
                assert!(!shortcut.key_event(Key::V, false, Modifiers::NONE));
            }
        }
    }

    #[test]
    fn dedicated_paste_press_and_overlapping_insert_do_not_swallow_image_paste() {
        let mut shortcut = Shortcut::default();
        assert!(shortcut.key_event(Key::Paste, true, Modifiers::NONE));
        assert!(!shortcut.key_event(Key::Paste, false, Modifiers::NONE));
        assert!(!shortcut.key_event(Key::Insert, true, Modifiers::NONE));
        assert!(shortcut.key_event(Key::V, false, Modifiers::CTRL));
        assert!(!shortcut.key_event(Key::Insert, false, Modifiers::NONE));
    }

    #[test]
    fn text_paste_and_forwarded_keys_do_not_generate_a_second_shortcut() {
        let mut shortcut = Shortcut::default();
        shortcut.text_event();
        assert!(!shortcut.key_event(Key::V, false, Modifiers::COMMAND));
        assert!(!shortcut.key_event(Key::V, true, Modifiers::NONE));
        assert!(!shortcut.key_event(Key::V, false, Modifiers::COMMAND));
        assert!(shortcut.key_event(Key::V, false, Modifiers::COMMAND));
    }
}
