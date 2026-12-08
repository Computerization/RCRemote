use eframe::egui::Modifiers;
use std::cell::RefCell;
use windows::Win32::{
    Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM},
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, VIRTUAL_KEY, VK_APPS, VK_CONTROL, VK_DELETE, VK_ESCAPE, VK_F10,
            VK_F4, VK_LWIN, VK_MENU, VK_PAUSE, VK_RWIN, VK_SHIFT, VK_SNAPSHOT, VK_SPACE, VK_TAB,
        },
        WindowsAndMessaging::{
            CallNextHookEx, GetForegroundWindow, PostMessageW, SetWindowsHookExW,
            UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT, LLKHF_INJECTED, LLKHF_UP, WH_KEYBOARD_LL,
            WM_APP,
        },
    },
};

pub(super) const MESSAGE: u32 = WM_APP + 0x58;

#[derive(Clone, Copy)]
pub(in crate::gui::input) struct Stroke {
    pub vk: u16,
    pub down: bool,
    pub modifiers: Modifiers,
}

impl Stroke {
    pub(super) fn packed(self) -> LPARAM {
        LPARAM(
            self.vk as isize
                | ((self.down as isize) << 8)
                | ((self.modifiers.shift as isize) << 9)
                | ((self.modifiers.ctrl as isize) << 10)
                | ((self.modifiers.alt as isize) << 11),
        )
    }

    pub(super) fn from_message(value: LPARAM) -> Self {
        let bits = value.0;
        let ctrl = bits & (1 << 10) != 0;
        Self {
            vk: (bits & 0xff) as u16,
            down: bits & (1 << 8) != 0,
            modifiers: Modifiers {
                shift: bits & (1 << 9) != 0,
                ctrl,
                command: ctrl,
                alt: bits & (1 << 11) != 0,
                ..Modifiers::NONE
            },
        }
    }
}

fn pressed(key: VIRTUAL_KEY) -> bool {
    unsafe { GetAsyncKeyState(i32::from(key.0)) < 0 }
}

pub(in crate::gui::input) fn physical_modifiers() -> Modifiers {
    let ctrl = pressed(VK_CONTROL);
    Modifiers {
        ctrl,
        command: ctrl,
        shift: pressed(VK_SHIFT),
        alt: pressed(VK_MENU),
        ..Modifiers::NONE
    }
}

fn is_system_key(vk: VIRTUAL_KEY, win: bool, mods: Modifiers) -> bool {
    // Leave the Windows secure attention sequence under OS control.
    if vk == VK_DELETE && mods.ctrl && mods.alt {
        return false;
    }
    matches!(
        vk,
        VK_LWIN | VK_RWIN | VK_SNAPSHOT | VK_PAUSE | VK_F10 | VK_APPS
    ) || (win && !matches!(vk.0, 0x10..=0x12 | 0xa0..=0xa5))
        || (mods.alt && matches!(vk, VK_TAB | VK_ESCAPE | VK_SPACE | VK_F4))
        || (mods.ctrl && vk == VK_ESCAPE)
}

struct Router {
    hook: usize,
    hwnd: usize,
    generation: usize,
    held: [usize; 256],
}

thread_local! {
    static ROUTER: RefCell<Router> = const { RefCell::new(Router {
        hook: 0, hwnd: 0, generation: 0, held: [0; 256],
    }) };
}

impl Router {
    fn reap(&mut self) {
        // Keep swallowing the releases of already intercepted presses after
        // leaving the canvas. A new press outside the canvas goes to Windows.
        if self.hwnd == 0 && self.hook != 0 && !self.held.iter().any(|id| *id != 0) {
            let hook = std::mem::take(&mut self.hook);
            unsafe {
                let _ = UnhookWindowsHookEx(HHOOK(hook as _));
            }
        }
    }

    fn route(&mut self, key: &KBDLLHOOKSTRUCT) -> bool {
        let index = key.vkCode as usize;
        let Some(owner) = self.held.get(index).copied().filter(|_| index != 0) else {
            return false;
        };
        let down = !key.flags.contains(LLKHF_UP);
        let hwnd = HWND(self.hwnd as _);
        let active = self.hwnd != 0 && unsafe { GetForegroundWindow() == hwnd };
        if owner != 0 && (!active || owner != self.generation) {
            if !down {
                self.held[index] = 0;
                self.reap();
            }
            return true;
        }
        if !active || (owner == 0 && !down) {
            return false;
        }

        let vk = VIRTUAL_KEY(index as u16);
        let modifiers = physical_modifiers();
        let win = [VK_LWIN, VK_RWIN]
            .iter()
            .any(|key| self.held[key.0 as usize] == self.generation);
        if owner == 0 && (!is_system_key(vk, win, modifiers) || pressed(vk)) {
            return false;
        }
        let stroke = Stroke {
            vk: vk.0,
            down,
            modifiers,
        };
        let posted =
            unsafe { PostMessageW(hwnd, MESSAGE, WPARAM(self.generation), stroke.packed()) }
                .is_ok();
        if down && posted {
            self.held[index] = self.generation;
        } else if !down {
            self.held[index] = 0;
        }
        posted || owner != 0
    }
}

unsafe extern "system" fn intercept(code: i32, message: WPARAM, data: LPARAM) -> LRESULT {
    if code == 0 {
        let key = &*(data.0 as *const KBDLLHOOKSTRUCT);
        // Synthetic keystrokes do not claim ownership of physical shortcuts.
        if !key.flags.contains(LLKHF_INJECTED)
            && ROUTER.with(|slot| {
                slot.try_borrow_mut()
                    .is_ok_and(|mut router| router.route(key))
            })
        {
            return LRESULT(1);
        }
    }
    CallNextHookEx(None, code, message, data)
}

pub(super) fn attach(hwnd: HWND) -> usize {
    ROUTER.with(|slot| {
        let mut router = slot.borrow_mut();
        if router.hook == 0 {
            let hook = unsafe {
                GetModuleHandleW(None).and_then(|module| {
                    SetWindowsHookExW(WH_KEYBOARD_LL, Some(intercept), HINSTANCE::from(module), 0)
                })
            };
            let Ok(hook) = hook else {
                return 0;
            };
            router.hook = hook.0 as usize;
        }
        router.generation = router.generation.wrapping_add(1).max(1);
        router.hwnd = hwnd.0 as usize;
        router.generation
    })
}

pub(super) fn detach(generation: usize) {
    ROUTER.with(|slot| {
        let mut router = slot.borrow_mut();
        if router.generation == generation {
            router.hwnd = 0;
            router.reap();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn covers_shell_switching_and_commands_without_claiming_secure_attention() {
        assert!(is_system_key(VK_LWIN, false, Modifiers::NONE));
        assert!(is_system_key(
            VIRTUAL_KEY(b'R'.into()),
            true,
            Modifiers::NONE
        ));
        for key in [VK_TAB, VK_ESCAPE, VK_SPACE, VK_F4] {
            assert!(is_system_key(key, false, Modifiers::ALT));
            assert!(!is_system_key(key, false, Modifiers::NONE));
        }
        assert!(is_system_key(
            VK_ESCAPE,
            false,
            Modifiers::CTRL | Modifiers::SHIFT
        ));
        assert!(is_system_key(VK_SNAPSHOT, false, Modifiers::NONE));
        assert!(!is_system_key(
            VK_DELETE,
            false,
            Modifiers::CTRL | Modifiers::ALT
        ));
    }
}
