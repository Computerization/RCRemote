use crate::preferences::CloseBehavior;
use windows::core::w;
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::UI::Controls::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

pub const EVENT: u32 = WM_APP + 4;
const TRAY: i32 = 100;
const QUIT: i32 = 101;
const ASK: i32 = 102;

pub fn choose(hwnd: HWND, current: CloseBehavior, settings: bool) -> Option<CloseBehavior> {
    let buttons = [
        TASKDIALOG_BUTTON {
            nButtonID: TRAY,
            pszButtonText: w!("最小化到托盘"),
        },
        TASKDIALOG_BUTTON {
            nButtonID: QUIT,
            pszButtonText: w!("退出 RCRemote"),
        },
        TASKDIALOG_BUTTON {
            nButtonID: ASK,
            pszButtonText: w!("每次询问"),
        },
    ];
    let config = TASKDIALOGCONFIG {
        cbSize: std::mem::size_of::<TASKDIALOGCONFIG>() as u32,
        hwndParent: hwnd,
        dwFlags: TDF_ALLOW_DIALOG_CANCELLATION | TDF_POSITION_RELATIVE_TO_WINDOW,
        dwCommonButtons: TDCBF_CANCEL_BUTTON,
        pszWindowTitle: w!("RCRemote"),
        pszMainInstruction: w!("关闭窗口时"),
        pszContent: if settings {
            w!("选择点 × 时的动作。")
        } else {
            w!("缩到托盘后仍可接受远程连接。选择会记住，也可以在设置里修改。")
        },
        cButtons: if settings { 3 } else { 2 },
        pButtons: buttons.as_ptr(),
        nDefaultButton: match current {
            CloseBehavior::Tray => TRAY,
            CloseBehavior::Quit => QUIT,
            CloseBehavior::Ask if settings => ASK,
            CloseBehavior::Ask => IDCANCEL.0,
        },
        ..Default::default()
    };
    let mut result = 0;
    if let Err(error) = unsafe { TaskDialogIndirect(&config, Some(&mut result), None, None) } {
        rcremote::warn2!("[tray] close_dialog_failed error={error}");
        unsafe {
            MessageBoxW(
                hwnd,
                w!("无法打开关窗选项。"),
                w!("RCRemote"),
                MB_OK | MB_ICONWARNING,
            );
        }
    }
    match result {
        TRAY => Some(CloseBehavior::Tray),
        QUIT => Some(CloseBehavior::Quit),
        ASK => Some(CloseBehavior::Ask),
        _ => None,
    }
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
