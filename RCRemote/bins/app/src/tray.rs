use eframe::egui::Context;
use std::cell::Cell;
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const EVENT: u32 = WM_APP + 4;
const SUBCLASS: usize = 1;

pub struct Tray {
    hwnd: HWND,
    state: Box<TrayState>,
}

struct TrayState {
    ctx: Context,
    hidden: Cell<bool>,
    quit: Cell<bool>,
    taskbar_created: u32,
}

impl Tray {
    pub fn attach(hwnd: HWND, ctx: Context) -> Option<Self> {
        let state = Box::new(TrayState {
            ctx,
            hidden: Cell::new(false),
            quit: Cell::new(false),
            taskbar_created: unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
        });
        let reference = &*state as *const TrayState as usize;
        unsafe { SetWindowSubclass(hwnd, Some(window_event), SUBCLASS, reference) }
            .as_bool()
            .then_some(Self { hwnd, state })
    }

    pub fn hide(&self) -> bool {
        unsafe {
            if !add(self.hwnd) {
                return false;
            }
            self.state.hidden.set(true);
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
        true
    }

    pub fn take_quit(&self) -> bool {
        self.state.quit.replace(false)
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        unsafe {
            if self.state.hidden.replace(false) {
                remove(self.hwnd);
            }
            let _ = RemoveWindowSubclass(self.hwnd, Some(window_event), SUBCLASS);
        }
    }
}

unsafe extern "system" fn window_event(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _: usize,
    reference: usize,
) -> LRESULT {
    let state = &*(reference as *const TrayState);
    if msg == WM_NCDESTROY {
        if state.hidden.replace(false) {
            remove(hwnd);
        }
        let _ = RemoveWindowSubclass(hwnd, Some(window_event), SUBCLASS);
    } else if msg == EVENT && state.hidden.get() {
        match lp.0 as u32 & 0xffff {
            0x400 | 0x401 | WM_LBUTTONUP | WM_LBUTTONDBLCLK => restore(hwnd, state),
            WM_CONTEXTMENU | WM_RBUTTONUP => match menu(hwnd) {
                Some(MenuAction::Open) => restore(hwnd, state),
                Some(MenuAction::Quit) => {
                    state.quit.set(true);
                    restore(hwnd, state);
                }
                None => {}
            },
            _ => {}
        }
        return LRESULT(0);
    } else if msg != 0 && msg == state.taskbar_created && state.hidden.get() && !add(hwnd) {
        restore(hwnd, state);
    }
    DefSubclassProc(hwnd, msg, wp, lp)
}

unsafe fn restore(hwnd: HWND, state: &TrayState) {
    state.hidden.set(false);
    remove(hwnd);
    let _ = ShowWindow(hwnd, SW_RESTORE);
    let _ = SetForegroundWindow(hwnd);
    state.ctx.request_repaint();
}

fn icon_data(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        ..Default::default()
    }
}

pub unsafe fn add(hwnd: HWND) -> bool {
    let mut icon = icon_data(hwnd);
    icon.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
    icon.uCallbackMessage = EVENT;
    icon.hIcon = HICON(GetClassLongPtrW(hwnd, GCLP_HICON) as *mut _);
    if icon.hIcon.is_invalid() {
        icon.hIcon = LoadIconW(None, IDI_APPLICATION).unwrap_or_default();
    }
    for (slot, unit) in icon.szTip.iter_mut().zip("RCRemote".encode_utf16()) {
        *slot = unit;
    }
    if !Shell_NotifyIconW(NIM_ADD, &icon).as_bool() {
        return false;
    }
    icon.Anonymous.uVersion = NOTIFYICON_VERSION_4;
    let _ = Shell_NotifyIconW(NIM_SETVERSION, &icon);
    true
}

pub unsafe fn remove(hwnd: HWND) {
    let _ = Shell_NotifyIconW(NIM_DELETE, &icon_data(hwnd));
}

pub enum MenuAction {
    Open,
    Quit,
}

pub unsafe fn menu(hwnd: HWND) -> Option<MenuAction> {
    let menu = CreatePopupMenu().ok()?;
    let _ = AppendMenuW(menu, MF_STRING, 1, w!("打开 RCRemote"));
    let _ = AppendMenuW(menu, MF_STRING, 2, w!("退出 RCRemote"));
    let mut point = POINT::default();
    let _ = GetCursorPos(&mut point);
    let _ = SetForegroundWindow(hwnd);
    let action = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_NONOTIFY,
        point.x,
        point.y,
        0,
        hwnd,
        None,
    )
    .0;
    let _ = DestroyMenu(menu);
    match action {
        1 => Some(MenuAction::Open),
        2 => Some(MenuAction::Quit),
        _ => None,
    }
}
