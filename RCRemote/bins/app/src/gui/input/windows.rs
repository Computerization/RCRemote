use eframe::egui::Key;
use std::cell::Cell;
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    System::Threading::GetCurrentThreadId,
    UI::{
        Input::KeyboardAndMouse::{
            GetFocus, GetKeyState, VIRTUAL_KEY, VK_C, VK_CAPITAL, VK_CONTROL, VK_DELETE, VK_F24,
            VK_INSERT, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_MENU, VK_RCONTROL, VK_RMENU, VK_RSHIFT,
            VK_SHIFT, VK_V, VK_X,
        },
        WindowsAndMessaging::{
            CallNextHookEx, SetWindowsHookExW, UnhookWindowsHookEx, HHOOK, MSG, PM_REMOVE,
            WH_GETMESSAGE, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
        },
    },
};

// Logical F24 and a different physical key carry a native key through winit.
// This preserves its position in the event queue, including among mouse events.
const MODIFIER_SCAN: isize = 0x64; // F13
const CAPS_LOCK_SCAN: isize = 0x65; // F14
const SHORTCUT_KEYS: [(VIRTUAL_KEY, isize, Key); 5] = [
    (VK_C, 0x2e, Key::C),
    (VK_X, 0x2d, Key::X),
    (VK_V, 0x2f, Key::V),
    (VK_INSERT, 0x152, Key::Insert),
    (VK_DELETE, 0x153, Key::Delete),
];

pub(super) enum NativeKey {
    Modifiers,
    CapsLock,
    Shortcut(Key),
}

pub(super) fn decode(key: Key, physical_key: Option<Key>) -> Option<NativeKey> {
    if key != Key::F24 {
        return None;
    }
    match physical_key? {
        Key::F13 => Some(NativeKey::Modifiers),
        Key::F14 => Some(NativeKey::CapsLock),
        key => SHORTCUT_KEYS
            .iter()
            .any(|&(_, _, physical)| physical == key)
            .then_some(NativeKey::Shortcut(key)),
    }
}

#[derive(Default)]
pub(super) struct CanvasWindow {
    hook: usize,
}

#[derive(Default, Clone, Copy)]
struct Listening {
    hook: usize,
    hwnd: usize,
    held: u8,
}

thread_local! { static CANVAS: Cell<Listening> = Cell::default(); }

pub(super) fn is_watching() -> bool {
    CANVAS.with(|slot| slot.get().hook != 0)
}

unsafe extern "system" fn before_dispatch(code: i32, removed: WPARAM, payload: LPARAM) -> LRESULT {
    if code == 0 && removed.0 == PM_REMOVE.0 as usize {
        let msg = &mut *(payload.0 as *mut MSG);
        CANVAS.with(|slot| {
            let mut active = slot.get();
            if active.hook != 0 && active.hwnd == msg.hwnd.0 as usize {
                rewrite_key(msg, &mut active.held);
                slot.set(active);
            }
        });
    }
    CallNextHookEx(None, code, removed, payload)
}

unsafe fn rewrite_key(msg: &mut MSG, held: &mut u8) {
    let pressed = match msg.message {
        WM_KEYDOWN | WM_SYSKEYDOWN => true,
        WM_KEYUP | WM_SYSKEYUP => false,
        _ => return,
    };
    let vk = VIRTUAL_KEY(msg.wParam.0 as u16);
    let scan = match vk {
        // egui keeps only the latest modifier snapshot in a frame. Preserve
        // each transition so taps such as Shift to toggle Pinyin reach the host.
        VK_SHIFT | VK_LSHIFT | VK_RSHIFT | VK_CONTROL | VK_LCONTROL | VK_RCONTROL | VK_MENU
        | VK_LMENU | VK_RMENU => MODIFIER_SCAN,
        VK_CAPITAL => CAPS_LOCK_SCAN,
        _ => {
            // egui-winit consumes these key presses as clipboard commands.
            let Some(index) = SHORTCUT_KEYS.iter().position(|&(key, _, _)| vk == key) else {
                return;
            };
            let bit = 1 << index;
            let shortcut = match vk {
                VK_INSERT => {
                    GetKeyState(VK_CONTROL.0 as i32) < 0 || GetKeyState(VK_SHIFT.0 as i32) < 0
                }
                VK_DELETE => GetKeyState(VK_SHIFT.0 as i32) < 0,
                _ => GetKeyState(VK_CONTROL.0 as i32) < 0,
            };
            if *held & bit == 0 && !(pressed && shortcut) {
                return;
            }
            if pressed {
                *held |= bit;
            } else {
                *held &= !bit;
            }
            SHORTCUT_KEYS[index].1
        }
    };

    msg.wParam = WPARAM(VK_F24.0 as usize);
    msg.lParam.0 = (msg.lParam.0 & !0x01ff0000) | (scan << 16);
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
                    held: 0,
                });
            }
        });
    }

    pub(super) fn clear(&mut self) {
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
fn native_modifier_and_clipboard_keys_are_only_marked_for_the_watched_window() {
    use windows::core::w;
    use windows::Win32::UI::{
        Input::KeyboardAndMouse::{GetKeyboardState, SetKeyboardState},
        WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, PeekMessageW, PostMessageW, HWND_MESSAGE,
            WINDOW_EX_STYLE, WINDOW_STYLE,
        },
    };
    unsafe {
        let create = || {
            CreateWindowExW(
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
            .unwrap()
        };
        let hwnd = create();
        let local_editor = create();
        let mut window = CanvasWindow::default();
        window.watch_window(hwnd);

        let mut saved = [0; 256];
        GetKeyboardState(&mut saved).unwrap();
        let mut state = saved;
        state[VK_CONTROL.0 as usize] = 0x80;
        state[VK_SHIFT.0 as usize] = 0;
        SetKeyboardState(&state).unwrap();
        let event = |hwnd, kind, vk: VIRTUAL_KEY, scan: isize| {
            PostMessageW(hwnd, kind, WPARAM(vk.0 as usize), LPARAM((scan << 16) | 1)).unwrap();
            let mut msg = MSG::default();
            assert!(PeekMessageW(&mut msg, hwnd, kind, kind, PM_REMOVE).as_bool());
            (
                VIRTUAL_KEY(msg.wParam.0 as u16),
                (msg.lParam.0 >> 16) & 0x1ff,
            )
        };

        let paste_down = event(hwnd, WM_KEYDOWN, VK_V, 0x2f);
        let local_paste = event(local_editor, WM_KEYDOWN, VK_V, 0x2f);
        let copy_insert = event(hwnd, WM_KEYDOWN, VK_INSERT, 0x152);
        state[VK_CONTROL.0 as usize] = 0;
        SetKeyboardState(&state).unwrap();
        let paste_up = event(hwnd, WM_KEYUP, VK_V, 0x2f);
        let plain_v = event(hwnd, WM_KEYDOWN, VK_V, 0x2f);
        let shift_down = event(hwnd, WM_KEYDOWN, VK_SHIFT, 0x2a);
        let shift_up = event(hwnd, WM_KEYUP, VK_SHIFT, 0x2a);
        let f24 = event(hwnd, WM_KEYDOWN, VK_F24, 0x76);
        window.clear();
        let local_shift = event(hwnd, WM_KEYDOWN, VK_SHIFT, 0x2a);
        SetKeyboardState(&saved).unwrap();
        DestroyWindow(hwnd).unwrap();
        DestroyWindow(local_editor).unwrap();

        assert_eq!(paste_down, (VK_F24, 0x2f));
        assert_eq!(paste_up, paste_down);
        assert_eq!(copy_insert, (VK_F24, 0x152));
        assert_eq!(local_paste, (VK_V, 0x2f));
        assert_eq!(plain_v, (VK_V, 0x2f));
        assert_eq!(shift_down, (VK_F24, MODIFIER_SCAN));
        assert_eq!(shift_up, shift_down);
        assert_eq!(local_shift, (VK_SHIFT, 0x2a));
        assert_eq!(f24, (VK_F24, 0x76));
        assert!(decode(Key::F24, Some(Key::F24)).is_none());
    }
}
