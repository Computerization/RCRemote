use eframe::egui::Context;
use std::cell::Cell;
use crate::tr;
use windows::core::{s, w, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{InvalidateRect, SC_SCREENSAVE};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
const EVENT: u32 = WM_APP + 4;
const RETRY_TIMER: usize = 0x52435254;
const SUBCLASS: usize = 1;
// The RT_GROUP_ICON containing app.ico is declared as "1 ICON" in build.rs.
const APP_ICON: PCWSTR = PCWSTR(1usize as *const u16);
const APP_PNG: &[u8; include_bytes!("../../portable/app.png").len()] =
    include_bytes!("../../portable/app.png");

// CreateIconFromResourceEx requires DWORD-aligned icon data.
#[repr(align(4))]
struct IconBytes([u8; APP_PNG.len()]);
static BUNDLED_ICON: IconBytes = IconBytes(*APP_PNG);

pub struct Tray {
    hwnd: HWND,
    state: Box<TrayState>,
}

struct TrayState {
    ctx: Context,
    hidden: Cell<bool>,
    quit: Cell<bool>,
    retry_ms: Cell<u32>,
    taskbar_created: u32,
    activate_gui: u32,
    quit_for_setup: u32,
}

impl Tray {
    pub fn attach(hwnd: HWND, ctx: Context) -> Option<Self> {
        let state = Box::new(TrayState {
            ctx,
            hidden: Cell::new(false),
            quit: Cell::new(false),
            retry_ms: Cell::new(0),
            taskbar_created: unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
            activate_gui: unsafe { RegisterWindowMessageW(w!("RCRemote.ActivateGui.v1")) },
            quit_for_setup: unsafe { RegisterWindowMessageW(w!("RCRemote.QuitForSetup.v1")) },
        });
        if state.activate_gui != 0 {
            // Activation carries no payload. Permit a non-elevated launcher
            // to restore an elevated window in the same interactive session.
            let _ = unsafe { ChangeWindowMessageFilterEx(hwnd, state.activate_gui, MSGFLT_ALLOW, None) };
        }
        let reference = &*state as *const TrayState as usize;
        if !unsafe { SetWindowSubclass(hwnd, Some(window_event), SUBCLASS, reference) }.as_bool() {
            return None;
        }
        state.register(hwnd);
        Some(Self { hwnd, state })
    }

    pub fn hide(&self) -> bool {
        self.state.hide(self.hwnd)
    }

    pub fn is_hidden(&self) -> bool {
        self.state.hidden.get()
    }

    /// Never bring the main window forward without a user action. The normal
    /// confirmation remains available if Windows suppresses notifications.
    pub fn notify_update(&self, version: &str) {
        if !self.is_hidden() {
            return;
        }
        let mut icon = icon_data(self.hwnd);
        icon.uFlags = NIF_INFO;
        icon.dwInfoFlags = NIIF_INFO | NIIF_RESPECT_QUIET_TIME;
        let text = tr!(format!("发现新版本 {version}，点击查看更新。"), format!("Version {version} is available. Click to review."));
        for (slot, unit) in icon.szInfoTitle.iter_mut().zip("RCRemote".encode_utf16()) {
            *slot = unit;
        }
        for (slot, unit) in icon.szInfo.iter_mut().zip(text.encode_utf16().take(255)) {
            *slot = unit;
        }
        let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &icon) };
    }

    pub fn take_quit(&self) -> bool {
        self.state.quit.replace(false)
    }
}

impl TrayState {
    fn request_quit(&self, hwnd: HWND) {
        self.quit.set(true);
        // Wake the hidden root without showing it or applying the user's
        // ordinary close-to-tray preference.
        let _ = unsafe { PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0)) };
        self.ctx.request_repaint_of(eframe::egui::ViewportId::ROOT);
    }

    // Explorer may not be ready when the application starts at sign-in. Never
    // poll in the normal case; a successful registration disarms the timer.
    fn register(&self, hwnd: HWND) -> bool {
        if unsafe { add(hwnd) } {
            self.stop_retry(hwnd);
            return true;
        }
        let delay = (self.retry_ms.get() * 2).clamp(1000, 60000);
        self.retry_ms.set(delay);
        unsafe { SetTimer(hwnd, RETRY_TIMER, delay, None) };
        false
    }

    fn stop_retry(&self, hwnd: HWND) {
        if self.retry_ms.replace(0) != 0 {
            let _ = unsafe { KillTimer(hwnd, RETRY_TIMER) };
        }
    }

    fn hide(&self, hwnd: HWND) -> bool {
        // Confirm the shell still owns the callback before removing the user's
        // last visible way back. Explorer may have restarted since attach.
        unsafe {
            if !Shell_NotifyIconW(NIM_MODIFY, &icon_data(hwnd)).as_bool() && !self.register(hwnd) {
                return false;
            }
            self.hidden.set(true);
            let _ = ShowWindow(hwnd, SW_HIDE);
            if IsWindowVisible(hwnd).as_bool() {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_HIDEWINDOW | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
                );
            }
            if IsWindowVisible(hwnd).as_bool() {
                self.hidden.set(false);
                rcremote::warn2!("[tray] main window is still visible after hiding");
                return false;
            }
        }
        true
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        unsafe {
            self.state.stop_retry(self.hwnd);
            remove(self.hwnd);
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
        state.stop_retry(hwnd);
        remove(hwnd);
        let _ = RemoveWindowSubclass(hwnd, Some(window_event), SUBCLASS);
    } else if msg == WM_SYSCOMMAND && (wp.0 & 0xfff0) == SC_SCREENSAVE as usize {
        // Only an idle screen-saver request directed to this window. Explicit
        // locking, power commands and enforced Windows policies stay in effect.
        return LRESULT(0);
    } else if msg == WM_CLOSE {
        // Let winit deliver CloseRequested and give the root window a paint pass.
        let _ = InvalidateRect(hwnd, None, false);
    } else if msg == WM_WINDOWPOSCHANGING && state.hidden.get() {
        // eframe can show its window at the end of the first rendered frame.
        if let Some(position) = (lp.0 as *mut WINDOWPOS).as_mut() {
            position.flags &= !SWP_SHOWWINDOW;
        }
    } else if msg != 0 && msg == state.activate_gui {
        restore(hwnd, state);
        return LRESULT(1);
    } else if msg != 0 && msg == state.quit_for_setup {
        state.request_quit(hwnd);
        return LRESULT(1);
    } else if msg == EVENT {
        match lp.0 as u32 & 0xffff {
            NIN_SELECT | NIN_KEYSELECT | NIN_BALLOONUSERCLICK | WM_LBUTTONUP | WM_LBUTTONDBLCLK => restore(hwnd, state),
            WM_CONTEXTMENU | WM_RBUTTONUP => match menu(hwnd, state.hidden.get()) {
                Some(MenuAction::Hide) => { state.hide(hwnd); }
                Some(MenuAction::Open) => restore(hwnd, state),
                Some(MenuAction::Admin) => {
                    if restart_as_admin(hwnd) {
                        state.request_quit(hwnd);
                    }
                }
                Some(MenuAction::Quit) => state.request_quit(hwnd),
                None => {}
            },
            _ => {}
        }
        return LRESULT(0);
    } else if msg == WM_TIMER && wp.0 == RETRY_TIMER {
        if state.retry_ms.get() != 0 {
            state.register(hwnd);
        }
        return LRESULT(0);
    } else if msg != 0 && msg == state.taskbar_created {
        if !state.register(hwnd) && state.hidden.get() {
            restore(hwnd, state);
        }
    }
    DefSubclassProc(hwnd, msg, wp, lp)
}

unsafe fn restore(hwnd: HWND, state: &TrayState) {
    state.hidden.set(false);
    let command = if IsIconic(hwnd).as_bool() { SW_RESTORE } else { SW_SHOW };
    let _ = ShowWindow(hwnd, command);
    let _ = SetForegroundWindow(hwnd);
    let _ = InvalidateRect(hwnd, None, false);
    state.ctx.request_repaint_of(eframe::egui::ViewportId::ROOT);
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
    resource
        .map(|handle| HICON(handle.0))
        .or_else(|| window_icon(hwnd, dpi).and_then(|handle| CopyIcon(handle).ok()))
        .or_else(|| {
            CreateIconFromResourceEx(
                &BUNDLED_ICON.0,
                true,
                0x00030000,
                width,
                height,
                LR_DEFAULTCOLOR,
            )
            .ok()
        })
        .or_else(|| {
            LoadIconW(None, IDI_APPLICATION)
                .and_then(|handle| CopyIcon(handle))
                .ok()
        })
}

pub unsafe fn add(hwnd: HWND) -> bool {
    let Some(handle) = tray_icon(hwnd) else {
        rcremote::warn2!("[tray] could not create a notification icon");
        return false;
    };
    let mut icon = icon_data(hwnd);
    icon.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
    icon.uCallbackMessage = EVENT;
    icon.hIcon = handle;
    for (slot, unit) in icon.szTip.iter_mut().zip("RCRemote".encode_utf16()) {
        *slot = unit;
    }
    // Explorer may already own an icon for this HWND and ID.
    let added = Shell_NotifyIconW(NIM_ADD, &icon).as_bool();
    let registered = added || Shell_NotifyIconW(NIM_MODIFY, &icon).as_bool();
    // Explorer copies the supplied icon. Any source window icon stays borrowed.
    let _ = DestroyIcon(handle);
    if !registered {
        rcremote::warn2!("[tray] Shell_NotifyIconW(NIM_ADD and NIM_MODIFY) failed");
        return false;
    }
    if !added {
        rcremote::info!("[tray] reused an existing notification icon with NIM_MODIFY");
    }
    let mut version = icon_data(hwnd);
    version.Anonymous.uVersion = NOTIFYICON_VERSION_4;
    let _ = Shell_NotifyIconW(NIM_SETVERSION, &version);
    true
}

pub unsafe fn remove(hwnd: HWND) {
    let _ = Shell_NotifyIconW(NIM_DELETE, &icon_data(hwnd));
}

// Only offer a split-token administrator a same-account UAC restart.
fn can_restart_as_admin() -> bool {
    use windows::Win32::{Foundation::{CloseHandle, HANDLE}, Security::*,
        System::Threading::{GetCurrentProcess, OpenProcessToken}};
    if !crate::paths::is_machine_install() {
        return false;
    }
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut kind = TokenElevationTypeDefault;
        let mut len = 0;
        let result = GetTokenInformation(token, TokenElevationType,
            Some(std::ptr::addr_of_mut!(kind).cast()), std::mem::size_of_val(&kind) as u32, &mut len);
        let _ = CloseHandle(token);
        result.is_ok() && kind == TokenElevationTypeLimited
    }
}

unsafe fn restart_as_admin(hwnd: HWND) -> bool {
    if !can_restart_as_admin() { return false; }
    let Some(exe) = crate::paths::machine_exe() else { return false };
    let prompt = tr!(
        w!("这会断开当前连接。重新连接后，所有获准连接的用户都能操作管理员窗口。仅在信任这些用户时继续。完成后请退出并正常启动 RCRemote。"),
        w!("This disconnects current sessions. All authorized users will be able to control elevated windows after reconnecting. Continue only if you trust them. Quit and launch normally when finished.")
    );
    if MessageBoxW(hwnd, prompt, w!("RCRemote"), MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2) != IDYES {
        return false;
    }
    launch_admin(hwnd, &exe)
}

unsafe fn launch_admin(hwnd: HWND, exe: &std::path::Path) -> bool {
    let path = windows::core::HSTRING::from(exe.as_os_str());
    let Some(parent) = exe.parent() else { return false };
    let directory = windows::core::HSTRING::from(parent.as_os_str());
    ShellExecuteW(hwnd, w!("runas"), &path, w!("--admin-restart"), &directory, SW_SHOWNORMAL).0 as isize > 32
}

// Setup persists its task choices in the machine uninstall record. Its
// uninstall and rollback logic owns the lifetime of this preference.
fn admin_task_selected(tasks: &str) -> bool {
    tasks.split(',').any(|task| task.trim().eq_ignore_ascii_case("adminprompt"))
}

fn setup_requests_admin() -> bool {
    use windows_sys::Win32::System::Registry::{
        RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY,
    };
    let mut text = [0u16; 512];
    let mut bytes = std::mem::size_of_val(&text) as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            crate::paths::windows_install::UNINSTALL_KEY,
            windows_sys::w!("Inno Setup: Selected Tasks"),
            RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY,
            std::ptr::null_mut(),
            text.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    status == 0 && admin_task_selected(&String::from_utf16_lossy(
        &text[..(bytes as usize / 2).saturating_sub(1)],
    ))
}

/// Called only for a plain GUI launch. Keep updater candidates in their
/// original process so the startup vote and any rollback remain valid.
pub fn request_startup_admin() -> bool {
    if ["RCR_MACHINE_CANDIDATE", "RCR_MACHINE_UPDATE_FAILURE", "RCR_REMOTE_UPDATE_ID",
        "RCR_RECOVERY_INSTALL_PATH", "RCR_UPDATE_DIR"]
        .iter().any(|key| std::env::var_os(key).is_some())
        || !can_restart_as_admin() || !setup_requests_admin()
    {
        return false;
    }
    let Some(exe) = crate::paths::machine_exe() else { return false };
    // UAC cancellation leaves this instance running with its original token.
    unsafe { launch_admin(HWND::default(), &exe) }
}

#[test]
fn only_the_explicit_setup_task_requests_admin() {
    for tasks in ["", "desktopicon,ffmpeg", "noadminprompt", "adminprompt2"] {
        assert!(!admin_task_selected(tasks));
    }
    for tasks in ["adminprompt", "desktopicon,ffmpeg,adminprompt", "ADMINPROMPT, ffmpeg"] {
        assert!(admin_task_selected(tasks));
    }
}

enum MenuAction {
    Admin,
    Hide,
    Open,
    Quit,
}

unsafe fn menu(hwnd: HWND, hidden: bool) -> Option<MenuAction> {
    let menu = CreatePopupMenu().ok()?;
    let _ = AppendMenuW(menu, MF_STRING, 1, tr!(w!("打开 RCRemote"), w!("Open RCRemote")));
    if !hidden {
        let _ = AppendMenuW(menu, MF_STRING, 3, tr!(w!("隐藏到托盘"), w!("Hide to tray")));
    }
    if can_restart_as_admin() {
        let _ = AppendMenuW(menu, MF_STRING, 4, tr!(w!("以管理员身份重启…"), w!("Restart as administrator…")));
    }
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
    let _ = AppendMenuW(menu, MF_STRING, 2, tr!(w!("退出 RCRemote"), w!("Quit RCRemote")));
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
    let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
    match action {
        1 => Some(MenuAction::Open),
        2 => Some(MenuAction::Quit),
        3 => Some(MenuAction::Hide),
        4 => Some(MenuAction::Admin),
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
    fn tray_icon_is_available_without_executable_resource_or_window_icon() {
        unsafe {
            // The app resource is linked into the rcr executable only.
            let hwnd = test_window();
            let assigned = window_icon(hwnd, 0);
            let icon = tray_icon(hwnd);
            DestroyWindow(hwnd).unwrap();
            if let Some(icon) = icon {
                DestroyIcon(icon).unwrap();
            }
            assert!(assigned.is_none());
            assert!(icon.is_some(), "the tray needs an icon to register");
        }
    }

    #[test]
    fn setup_exit_requests_quit_without_restoring_the_tray_window() {
        unsafe {
            let hwnd = test_window();
            let tray = Tray::attach(hwnd, Context::default()).unwrap();
            tray.state.hidden.set(true);
            let message = RegisterWindowMessageW(w!("RCRemote.QuitForSetup.v1"));
            assert_ne!(message, 0);
            assert_eq!(SendMessageW(hwnd, message, WPARAM(0), LPARAM(0)), LRESULT(1));
            assert!(tray.take_quit());
            assert!(!tray.take_quit());
            assert!(tray.is_hidden());
            let mut event = MSG::default();
            assert!(PeekMessageW(&mut event, hwnd, WM_CLOSE, WM_CLOSE, PM_REMOVE).as_bool());
            drop(tray);
            DestroyWindow(hwnd).unwrap();
        }
    }

    #[test]
    fn activation_restores_a_tray_hidden_window() {
        unsafe {
            // Message-only HWNDs cannot be shown. Use a real off-screen root window.
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW, w!("STATIC"), w!("RCRemote activation test"),
                WS_OVERLAPPEDWINDOW, -16000, -16000, 100, 100,
                None, None, None, None,
            ).unwrap();
            let _ = ShowWindow(hwnd, SW_HIDE);
            let tray = Tray::attach(hwnd, Context::default()).unwrap();
            // Exercise the subclass with a hidden window without depending on Explorer.
            tray.state.hidden.set(true);
            assert_ne!(tray.state.activate_gui, 0);
            let result = SendMessageW(hwnd, tray.state.activate_gui, WPARAM(0), LPARAM(0));
            assert_eq!(result, LRESULT(1));
            assert!(!tray.state.hidden.get());
            assert!(IsWindowVisible(hwnd).as_bool());
            drop(tray);
            DestroyWindow(hwnd).unwrap();
        }
    }

    #[test]
    #[ignore = "requires an interactive Windows Explorer notification area"]
    fn tray_icon_is_registered_and_recreated_after_taskbar_created() {
        unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("RCRemote tray test"),
                WS_OVERLAPPEDWINDOW,
                -16000, -16000, 100, 100,
                None, None, None, None,
            )
            .unwrap();
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let tray = Tray::attach(hwnd, Context::default()).unwrap();
            let identifier = NOTIFYICONIDENTIFIER {
                cbSize: std::mem::size_of::<NOTIFYICONIDENTIFIER>() as u32,
                hWnd: hwnd,
                uID: icon_data(hwnd).uID,
                ..Default::default()
            };
            assert!(Shell_NotifyIconGetRect(&identifier).is_ok());
            assert!(IsWindowVisible(hwnd).as_bool());
            assert!(tray.hide());
            assert!(tray.is_hidden());
            assert!(!IsWindowVisible(hwnd).as_bool());
            SendMessageW(hwnd, EVENT, WPARAM(0), LPARAM(NIN_BALLOONUSERCLICK as isize));
            assert!(!tray.is_hidden());
            assert!(IsWindowVisible(hwnd).as_bool());
            assert!(tray.hide());
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            assert!(!IsWindowVisible(hwnd).as_bool());
            assert!(tray.hide());
            assert!(Shell_NotifyIconGetRect(&identifier).is_ok());
            remove(hwnd);
            SendMessageW(hwnd, tray.state.taskbar_created, WPARAM(0), LPARAM(0));
            assert!(Shell_NotifyIconGetRect(&identifier).is_ok());
            SendMessageW(hwnd, EVENT, WPARAM(0), LPARAM(WM_LBUTTONUP as isize));
            assert!(IsWindowVisible(hwnd).as_bool());
            assert!(Shell_NotifyIconGetRect(&identifier).is_ok());
            remove(hwnd);
            SendMessageW(hwnd, tray.state.taskbar_created, WPARAM(0), LPARAM(0));
            assert!(Shell_NotifyIconGetRect(&identifier).is_ok());
            assert!(IsWindowVisible(hwnd).as_bool());
            remove(hwnd);
            assert!(tray.hide());
            assert!(Shell_NotifyIconGetRect(&identifier).is_ok());
            assert!(!IsWindowVisible(hwnd).as_bool());
            drop(tray);
            assert!(Shell_NotifyIconGetRect(&identifier).is_err());
            DestroyWindow(hwnd).unwrap();
        }
    }
}
