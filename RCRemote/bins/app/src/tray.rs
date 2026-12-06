use eframe::egui::Context;
use std::cell::Cell;
use windows::core::{s, w, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const EVENT: u32 = WM_APP + 4;
const SUBCLASS: usize = 1;
// The RT_GROUP_ICON containing app.ico is declared as "1 ICON" in build.rs.
const APP_ICON: PCWSTR = PCWSTR(1usize as *const u16);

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

unsafe fn window_icon(hwnd: HWND, dpi: u32) -> Option<HICON> {
    // winit sets per-window icons via WM_SETICON. Only ask for explicitly
    // assigned icons: ICON_SMALL2 can synthesize a system default.
    [ICON_SMALL, ICON_BIG].into_iter().find_map(|kind| {
        let result = SendMessageW(hwnd, WM_GETICON, WPARAM(kind as usize), LPARAM(dpi as isize));
        let handle = HICON(result.0 as *mut _);
        (!handle.is_invalid()).then_some(handle)
    })
}

struct WindowDpiApi {
    window_dpi: unsafe extern "system" fn(HWND) -> u32,
    metric_for_dpi: unsafe extern "system" fn(SYSTEM_METRICS_INDEX, u32) -> i32,
}

impl WindowDpiApi {
    unsafe fn resolve() -> Option<Self> {
        // USER32 is already imported for the window and remains loaded.
        // These two exports are optional on Windows 10 before 1607.
        let user32 = GetModuleHandleW(w!("user32.dll")).ok()?;
        let window_dpi = GetProcAddress(user32, s!("GetDpiForWindow"))?;
        let metric_for_dpi = GetProcAddress(user32, s!("GetSystemMetricsForDpi"))?;
        // The pointer types above match the named USER32 exports' system ABI.
        Some(Self {
            window_dpi: std::mem::transmute(window_dpi),
            metric_for_dpi: std::mem::transmute(metric_for_dpi),
        })
    }
}

unsafe fn small_icon_metrics(hwnd: HWND, api: Option<WindowDpiApi>) -> (u32, i32, i32) {
    if let Some(api) = api {
        let dpi = (api.window_dpi)(hwnd);
        if dpi != 0 {
            let width = (api.metric_for_dpi)(SM_CXSMICON, dpi);
            let height = (api.metric_for_dpi)(SM_CYSMICON, dpi);
            if width > 0 && height > 0 {
                return (dpi, width, height);
            }
        }
    }
    (0, GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON))
}

/// Returns an owned icon, including when borrowing the artwork from winit.
unsafe fn tray_icon(hwnd: HWND) -> Option<HICON> {
    let (dpi, width, height) = small_icon_metrics(hwnd, WindowDpiApi::resolve());
    let resource = GetModuleHandleW(None).ok().and_then(|module| {
        LoadImageW(
            HINSTANCE(module.0),
            APP_ICON,
            IMAGE_ICON,
            width,
            height,
            LR_DEFAULTCOLOR,
        )
        .ok()
    });
    resource.map(|handle| HICON(handle.0)).or_else(|| {
        window_icon(hwnd, dpi).and_then(|handle| CopyIcon(handle).ok())
    })
}

pub unsafe fn add(hwnd: HWND) -> bool {
    let Some(handle) = tray_icon(hwnd) else { return false };
    let mut icon = icon_data(hwnd);
    icon.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
    icon.uCallbackMessage = EVENT;
    icon.hIcon = handle;
    for (slot, unit) in icon.szTip.iter_mut().zip("RCRemote".encode_utf16()) {
        *slot = unit;
    }
    let added = Shell_NotifyIconW(NIM_ADD, &icon).as_bool();
    // Explorer copied the icon during NIM_ADD; WM_GETICON's original, if
    // used, still belongs to the window.
    let _ = DestroyIcon(handle);
    if !added {
        return false;
    }
    let mut version = icon_data(hwnd);
    version.Anonymous.uVersion = NOTIFYICON_VERSION_4;
    let _ = Shell_NotifyIconW(NIM_SETVERSION, &version);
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

#[cfg(test)]
mod tests {
    use super::*;

    unsafe fn test_window() -> HWND {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(), w!("STATIC"), None, WS_OVERLAPPED,
            0, 0, 0, 0, HWND_MESSAGE, None, None, None,
        ).unwrap()
    }

    #[test]
    fn missing_dpi_exports_use_the_legacy_small_icon_dimensions() {
        unsafe {
            assert_eq!(
                small_icon_metrics(HWND::default(), None),
                (0, GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON)),
            );
        }
    }

    #[test]
    fn per_window_metrics_use_the_window_dpi_for_both_axes() {
        unsafe extern "system" fn window_dpi(_: HWND) -> u32 {
            144
        }
        unsafe extern "system" fn metric(index: SYSTEM_METRICS_INDEX, dpi: u32) -> i32 {
            match (index, dpi) {
                (SM_CXSMICON, 144) => 24,
                (SM_CYSMICON, 144) => 25,
                _ => 0,
            }
        }
        let api = WindowDpiApi { window_dpi, metric_for_dpi: metric };
        assert_eq!(unsafe { small_icon_metrics(HWND::default(), Some(api)) }, (144, 24, 25));
    }

    #[test]
    fn tray_window_icon_fallback_requires_an_assigned_icon_and_prefers_small() {
        unsafe {
            let hwnd = test_window();
            let (dpi, _, _) = small_icon_metrics(hwnd, WindowDpiApi::resolve());
            let empty = window_icon(hwnd, dpi);
            // Distinct shared handles so the chosen source is observable.
            let large = LoadIconW(None, IDI_INFORMATION).unwrap();
            let small = LoadIconW(None, IDI_WARNING).unwrap();
            SendMessageW(hwnd, WM_SETICON, WPARAM(ICON_BIG as usize), LPARAM(large.0 as isize));
            let large_only = window_icon(hwnd, dpi);
            SendMessageW(hwnd, WM_SETICON, WPARAM(ICON_SMALL as usize), LPARAM(small.0 as isize));
            let both = window_icon(hwnd, dpi);
            DestroyWindow(hwnd).unwrap();
            assert!(empty.is_none());
            assert_eq!(large_only, Some(large));
            assert_eq!(both, Some(small));
        }
    }

    #[test]
    #[ignore = "requires an interactive Windows Explorer notification area"]
    fn tray_icon_is_registered_and_recreated_after_taskbar_created() {
        unsafe {
            let hwnd = test_window();
            let original = CreateIconFromResourceEx(
                include_bytes!("../../portable/app.png"), true, 0x00030000, 32, 32, LR_DEFAULTCOLOR,
            ).unwrap();
            SendMessageW(hwnd, WM_SETICON, WPARAM(ICON_SMALL as usize), LPARAM(original.0 as isize));
            let tray = Tray::attach(hwnd, Context::default()).unwrap();
            let identifier = NOTIFYICONIDENTIFIER {
                cbSize: std::mem::size_of::<NOTIFYICONIDENTIFIER>() as u32,
                hWnd: hwnd,
                uID: icon_data(hwnd).uID,
                ..Default::default()
            };
            assert!(tray.hide());
            assert!(Shell_NotifyIconGetRect(&identifier).is_ok());
            remove(hwnd);
            SendMessageW(hwnd, tray.state.taskbar_created, WPARAM(0), LPARAM(0));
            assert!(Shell_NotifyIconGetRect(&identifier).is_ok());
            drop(tray);
            assert!(Shell_NotifyIconGetRect(&identifier).is_err());
            DestroyWindow(hwnd).unwrap();
            DestroyIcon(original).unwrap();
        }
    }
}
