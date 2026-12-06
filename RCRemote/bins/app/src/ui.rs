//! Win32 window lifecycle, local controls and remote input.

use crate::client::{ClientHandle, FrameInfo, NetEvent};
use crate::connection::{Preview, PreviewTarget, POLL_INTERVAL};
use crate::controls::{self, Command};
use crate::devices::{self, Device};
use crate::motion::Motion;
use crate::preferences::{self, CloseBehavior, Startup};
use crate::telemetry::Timing;
use crate::theme::{self, Face};
use crate::tray;
use crate::updater::{self, Update, UpdateEvent, UpdateStatus};
use crate::view::{self, Action, Layout, Page};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::Ime::{GCS_RESULTSTR, IMN_OPENCANDIDATE};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::{
    DefSubclassProc, DragAcceptFiles, RemoveWindowSubclass, SetWindowSubclass, HDROP,
};
use windows::Win32::UI::WindowsAndMessaging::*;

pub const HOST_KIND_IDLE: u8 = 0;
pub const HOST_KIND_LISTEN: u8 = 1;

pub struct AppState {
    pub host_code: String,
    pub host_status: String,
    pub host_notice: Option<&'static str>,
    pub host_kind: u8,
    pub controllers: Arc<crate::server::ActiveControllers>,
    pub host_session: Option<(std::net::Ipv4Addr, u16, Arc<Mutex<String>>)>,
    /// The public route the router opened for us, if any.
    pub public_route: Option<crate::hostsvc::PublicRoute>,
    pub public_status: crate::hostsvc::PublicStatus,
    pub handle: Option<ClientHandle>,
    pub events: Option<Receiver<NetEvent>>,
    pub status: String,
    pub preview: Preview,
    pub peer: Option<rcremote::peer::PeerInfo>,
    pub page: Page,
    pub relay: crate::relayui::RelayUi,
    pub route: rcremote::transport::TransportKind,
    pub startup: Startup,
    pub startup_error: Option<&'static str>,
    pub auto_update: bool,
    pub auto_update_error: bool,
    pub close_behavior: CloseBehavior,
    /// Which settings row shows its explanation, if any. 9 is the relay page.
    pub note_row: Option<u8>,
    /// Session: whether the custom rate panel is open.
    pub rate_panel: bool,
    /// Session: whether the bar's entries are expanded. The picture leads, so
    /// the bar starts collapsed.
    pub session_bar: bool,
    /// Session: whether the advanced figures are shown over the picture.
    pub overlay: bool,
    /// The appearance the user chose: follow the system, light or dark.
    pub appearance: theme::Appearance,
    pub update_status: UpdateStatus,
    pub shared_files: Option<Vec<(String, u64)>>,
    devices: Vec<Device>,
    pub connected: bool,
    pub display_modes: Option<crate::display::DisplayModes>,
    pub switching_display: bool,
    pub clipboard_sync: bool,
    pub audio: bool,
    pub true_color: bool,
    pub actual_true_color: bool,
    pub view_only: bool,
    pub lock_after_disconnect: bool,
    pub fps: u32,
    pub kbps: u32,
    pub rtt: Option<u32>,
    pub limited: bool,
    pub quality: u32,
    pub target_fps: u32,
    pub bitrate_kbps: u32,
    pub remote_size: (u32, u32),
    pub monitor: u8,
    pub monitors: usize,
    pub fullscreen: bool,
}

impl AppState {
    /// How many devices are saved, for the home panel.
    pub fn saved_devices(&self) -> usize {
        self.devices.len()
    }
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            host_code: String::new(),
            host_status: "正在启动被控服务".into(),
            host_notice: None,
            host_kind: HOST_KIND_IDLE,
            controllers: Arc::default(),
            host_session: None,
            public_route: None,
            public_status: crate::hostsvc::PublicStatus::Closed,
            handle: None,
            events: None,
            status: String::new(),
            preview: Preview::default(),
            peer: None,
            page: Page::Home,
            relay: crate::relayui::RelayUi::default(),
            route: rcremote::transport::TransportKind::Direct,
            startup: Startup::default(),
            startup_error: None,
            auto_update: true,
            auto_update_error: false,
            close_behavior: CloseBehavior::default(),
            note_row: None,
            rate_panel: false,
            session_bar: false,
            overlay: false,
            appearance: theme::Appearance::System,
            update_status: UpdateStatus::default(),
            shared_files: None,
            devices: Vec::new(),
            connected: false,
            display_modes: None,
            switching_display: false,
            clipboard_sync: true,
            audio: false,
            true_color: false,
            actual_true_color: false,
            view_only: false,
            lock_after_disconnect: false,
            fps: 0,
            kbps: 0,
            rtt: None,
            limited: false,
            quality: 78,
            target_fps: 30,
            bitrate_kbps: 20_000,
            remote_size: (0, 0),
            monitor: 0,
            monitors: 0,
            fullscreen: false,
        }
    }
}

struct BackBuffer {
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    size: (i32, i32),
}

impl BackBuffer {
    fn new(target: HDC, width: i32, height: i32) -> Option<Self> {
        unsafe {
            let dc = CreateCompatibleDC(target);
            let bitmap = CreateCompatibleBitmap(target, width, height);
            if dc.is_invalid() || bitmap.is_invalid() {
                if !dc.is_invalid() {
                    let _ = DeleteDC(dc);
                }
                if !bitmap.is_invalid() {
                    let _ = DeleteObject(bitmap);
                }
                return None;
            }
            let old = SelectObject(dc, bitmap);
            Some(Self {
                dc,
                bitmap,
                old,
                size: (width, height),
            })
        }
    }
}

impl Drop for BackBuffer {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bitmap);
            let _ = DeleteDC(self.dc);
        }
    }
}

struct RenderMetrics {
    after: Instant,
    last_frame: Option<(u64, u32)>,
    wait: Timing,
    paint: Timing,
}

impl RenderMetrics {
    fn new() -> Self {
        Self {
            after: Instant::now(),
            last_frame: None,
            wait: Timing::default(),
            paint: Timing::default(),
        }
    }

    fn report(&mut self) {
        if let Some((session, frame)) = self.last_frame {
            let elapsed = self.after.elapsed();
            if elapsed >= Duration::from_secs(2) {
                let fps = self.paint.count() as f64 / elapsed.as_secs_f64();
                rcremote::info!("[client:{session:016x}] render window_ms={} frame={frame} presented={} fps={fps:.1} ready_to_paint_ms={} paint_ms={}",
                    elapsed.as_millis(), self.paint.count(), self.wait, self.paint);
                self.after = Instant::now();
                self.wait = Timing::default();
                self.paint = Timing::default();
            }
        }
    }
}

struct App {
    hwnd: HWND,
    input: HWND,
    relay_edits: [HWND; 3],
    shared: Arc<Mutex<AppState>>,
    updates: Option<Receiver<UpdateEvent>>,
    ready_update: Option<Update>,
    dpi: u32,
    layout: Layout,
    /// The block the pointer is on, drawn with the accent wipe.
    hover: Option<(Action, u8)>,
    /// Whether the rate slider is being dragged.
    dragging_rate: bool,
    /// The block the keyboard is on, drawn with a focus outline.
    focus: Option<Action>,
    /// Which segment or row of that block the keyboard is on.
    focus_group: u8,
    keys: BTreeSet<u16>,
    buttons: BTreeSet<u8>,
    moving_window: bool,
    composing: bool,
    ime_anchor: Option<POINT>,
    frame: Option<Arc<FrameInfo>>,
    back: Option<BackBuffer>,
    saved: WINDOWPLACEMENT,
    metrics: RenderMetrics,
    input_visible: bool,
    motion: Motion,
    motion_timer: bool,
    previous_status: String,
    disconnected_until: Option<Instant>,
    tray_hidden: bool,
    close_prompt_open: bool,
    taskbar_created: u32,
}

const EM_LIMITTEXT: u32 = 0x00C5;
const EM_SETMARGINS: u32 = 0x00D3;
const EM_SETREADONLY: u32 = 0x00CF;
const EM_SETCUEBANNER: u32 = 0x1501;
const MOTION_TIMER: usize = 2;
const DISCONNECT_TOAST_TIMER: usize = 3;
const PREVIEW_TIMER: usize = 4;
const DISCONNECT_TOAST_MS: u32 = 3000;
const WAKE: u32 = WM_APP + 1;
const CONNECT: u32 = WM_APP + 2;
const TAB_FROM_EDIT: u32 = WM_APP + 3;
const QUIT_FOR_UPDATE: u32 = WM_APP + 5;
const REFRESH_PREVIEW: u32 = WM_APP + 6;
static HWND_TARGET: AtomicUsize = AtomicUsize::new(0);
static WAKE_PENDING: AtomicBool = AtomicBool::new(false);
static mut APP: *mut App = std::ptr::null_mut();

pub fn post_redraw() {
    let hwnd = HWND_TARGET.load(Ordering::Acquire);
    if hwnd != 0 && !WAKE_PENDING.swap(true, Ordering::AcqRel) {
        unsafe {
            if PostMessageW(HWND(hwnd as *mut _), WAKE, WPARAM(0), LPARAM(0)).is_err() {
                WAKE_PENDING.store(false, Ordering::Release);
            }
        }
    }
}

pub fn run(initial_code: String, token: String) -> Result<(), String> {
    crate::client::set_event_wake(post_redraw);
    theme::load_fonts();
    theme::set_appearance(preferences::appearance());
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = GetModuleHandleW(None).map_err(|error| error.to_string())?;
        let class_name = w!("RCRemoteAppWnd");
        let class = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: class_name,
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 {
            return Err("无法注册 RCRemote 窗口".into());
        }
        let dpi = GetDpiForSystem().max(96);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            w!("RCRemote"),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            view::scale(990, dpi),
            view::scale(650, dpi),
            None,
            None,
            instance,
            None,
        )
        .map_err(|error| error.to_string())?;
        let input = create_edit(hwnd, true, w!("粘贴到这里"), 768)?;
        let relay_edits = [
            create_edit(hwnd, false, w!("监听端口"), 5)?,
            create_edit(hwnd, false, w!("公网地址:端口"), 259)?,
            create_edit(hwnd, true, w!("粘贴节点接入信息"), 768)?,
        ];
        let mut initial = AppState::default();
        initial.close_behavior = CloseBehavior::load();
        match crate::relayui::Profile::load() {
            Ok(profile) => initial.relay.profile = profile,
            Err(_) => initial.relay.node_status = "无法读取中继配置，请重新填写".into(),
        }
        for (edit, text) in relay_edits.iter().zip([
            initial.relay.profile.port.to_string(),
            initial.relay.profile.address.clone(),
            initial.relay.profile.invitation.clone(),
        ]) {
            set_edit_text(*edit, &text);
        }
        match preferences::auto_update() {
            Ok(enabled) => initial.auto_update = enabled,
            Err(error) => {
                initial.auto_update_error = true;
                rcremote::warn2!("[settings] read_update_preference_failed error={error}");
            }
        }
        let updates = if !cfg!(target_arch = "x86_64") {
            initial.update_status = UpdateStatus::Unsupported;
            None
        } else if initial.auto_update {
            initial.update_status = UpdateStatus::Checking;
            Some(updater::check_in_background())
        } else {
            None
        };
        match devices::load() {
            Ok(saved) => initial.devices = saved,
            Err(error) => initial.status = format!("无法读取收藏设备  /  {error}"),
        }
        let state = Arc::new(Mutex::new(initial));
        let dpi = GetDpiForWindow(hwnd).max(96);
        let layout = layout_for(hwnd, dpi, &state);
        let mut app = Box::new(App {
            hwnd,
            input,
            relay_edits,
            shared: state.clone(),
            updates,
            ready_update: None,
            dpi,
            layout,
            hover: None,
            dragging_rate: false,
            focus: None,
            focus_group: 0,
            keys: BTreeSet::new(),
            buttons: BTreeSet::new(),
            moving_window: false,
            composing: false,
            ime_anchor: None,
            frame: None,
            back: None,
            saved: WINDOWPLACEMENT::default(),
            metrics: RenderMetrics::new(),
            input_visible: false,
            motion: Motion::new(animations_enabled()),
            motion_timer: false,
            previous_status: String::new(),
            disconnected_until: None,
            tray_hidden: false,
            close_prompt_open: false,
            taskbar_created: RegisterWindowMessageW(w!("TaskbarCreated")),
        });
        APP = &mut *app;
        HWND_TARGET.store(hwnd.0 as usize, Ordering::Release);
        crate::hostsvc::start(state.clone(), token);
        schedule_motion(&mut app);
        layout_window(hwnd);
        DragAcceptFiles(hwnd, true);
        let _ = ShowWindow(hwnd, SW_SHOW);
        post_redraw();
        SetTimer(hwnd, 1, 1000, None);
        if !initial_code.trim().is_empty() {
            crate::uiact::connect_with(&initial_code, state);
        }

        let mut msg = MSG::default();
        loop {
            let status = GetMessageW(&mut msg, None, 0, 0).0;
            if status <= 0 {
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        APP = std::ptr::null_mut();
        if let Some(update) = app.ready_update.take() {
            if let Err(error) = update.install_after_exit() {
                rcremote::warn2!("[update] install_failed error={error}");
                MessageBoxW(
                    None,
                    w!("无法安装更新。请重新打开 RCRemote 再试，或从 GitHub 下载新版。"),
                    w!("RCRemote 更新"),
                    MB_OK | MB_ICONWARNING,
                );
            }
        }
        Ok(())
    }
}

unsafe fn create_edit(
    parent: HWND,
    secret: bool,
    cue: PCWSTR,
    limit: usize,
) -> Result<HWND, String> {
    let style = ES_AUTOHSCROLL | if secret { ES_PASSWORD } else { 0 };
    let edit = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("EDIT"),
        PCWSTR::null(),
        WS_CHILD | WS_TABSTOP | WINDOW_STYLE(style as u32),
        0,
        0,
        1,
        1,
        parent,
        None,
        GetModuleHandleW(None).map_err(|error| error.to_string())?,
        None,
    )
    .map_err(|error| error.to_string())?;
    if !SetWindowSubclass(edit, Some(edit_proc), 0, 0).as_bool() {
        return Err("无法初始化连接输入框".into());
    }
    SendMessageW(edit, EM_LIMITTEXT, WPARAM(limit), LPARAM(0));
    if !cue.is_null() {
        SendMessageW(edit, EM_SETCUEBANNER, WPARAM(1), LPARAM(cue.0 as isize));
    }
    Ok(edit)
}

unsafe fn set_edit_text(hwnd: HWND, text: &str) {
    let wide: Vec<_> = text.encode_utf16().chain([0]).collect();
    let _ = SetWindowTextW(hwnd, PCWSTR(wide.as_ptr()));
}

unsafe fn edit_text(hwnd: HWND) -> String {
    let mut text = [0; 769];
    let len = GetWindowTextW(hwnd, &mut text).max(0) as usize;
    String::from_utf16_lossy(&text[..len])
}

unsafe extern "system" fn edit_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    if msg == WM_CHAR && wp.0 == VK_ESCAPE.0 as usize {
        let _ = PostMessageW(GetParent(hwnd).unwrap_or_default(), WM_KEYDOWN, wp, lp);
        return LRESULT(0);
    }
    if msg == WM_CHAR && wp.0 == 13 {
        let _ = PostMessageW(
            GetParent(hwnd).unwrap_or_default(),
            CONNECT,
            WPARAM(0),
            LPARAM(hwnd.0 as isize),
        );
        return LRESULT(0);
    }
    if msg == WM_CHAR && wp.0 == 9 {
        let _ = PostMessageW(
            GetParent(hwnd).unwrap_or_default(),
            TAB_FROM_EDIT,
            WPARAM(0),
            LPARAM(0),
        );
        return LRESULT(0);
    }
    match msg {
        WM_NCDESTROY => {
            let _ = RemoveWindowSubclass(hwnd, Some(edit_proc), id);
            DefSubclassProc(hwnd, msg, wp, lp)
        }
        WM_NCCALCSIZE if lp.0 != 0 => {
            DefSubclassProc(hwnd, msg, wp, lp);
            // Both forms of WM_NCCALCSIZE begin with the proposed client RECT.
            let rect = &mut *(lp.0 as *mut RECT);
            // A single-line EDIT draws at the top of its client area. Center
            // the native line and caret by reserving padding outside that area.
            if let Some(height) = edit_line_height(hwnd) {
                let padding = (rect.bottom - rect.top - height).max(0) / 2;
                rect.top += padding;
                rect.bottom -= padding;
            }
            LRESULT(0)
        }
        WM_NCPAINT => {
            paint_edit_padding(hwnd);
            LRESULT(0)
        }
        // Keep the padding clickable as part of the edit control.
        WM_NCHITTEST => LRESULT(HTCLIENT as isize),
        _ => DefSubclassProc(hwnd, msg, wp, lp),
    }
}

unsafe fn edit_line_height(hwnd: HWND) -> Option<i32> {
    let dc = GetDC(hwnd);
    if dc.is_invalid() {
        return None;
    }
    let font = HFONT(SendMessageW(hwnd, WM_GETFONT, WPARAM(0), LPARAM(0)).0 as *mut _);
    let old = SelectObject(dc, font);
    let mut metrics = TEXTMETRICW::default();
    let measured = GetTextMetricsW(dc, &mut metrics).as_bool();
    if !old.is_invalid() {
        SelectObject(dc, old);
    }
    ReleaseDC(hwnd, dc);
    measured.then_some(metrics.tmHeight)
}

unsafe fn paint_edit_padding(hwnd: HWND) {
    let mut window = RECT::default();
    let mut client = RECT::default();
    let mut origin = POINT::default();
    if GetWindowRect(hwnd, &mut window).is_err()
        || GetClientRect(hwnd, &mut client).is_err()
        || !ClientToScreen(hwnd, &mut origin).as_bool()
    {
        return;
    }
    let dc = GetWindowDC(hwnd);
    if dc.is_invalid() {
        return;
    }
    let x = origin.x - window.left;
    let y = origin.y - window.top;
    ExcludeClipRect(dc, x, y, x + client.right, y + client.bottom);
    let bounds = theme::rc(0, 0, window.right - window.left, window.bottom - window.top);
    FillRect(dc, &bounds, theme::brush(theme::palette().panel));
    ReleaseDC(hwnd, dc);
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_GETMINMAXINFO {
        let dpi = GetDpiForWindow(hwnd).max(96);
        let info = &mut *(lp.0 as *mut MINMAXINFO);
        let mut bounds = theme::rc(0, 0, view::scale(700, dpi), view::scale(554, dpi));
        let _ = AdjustWindowRectExForDpi(
            &mut bounds,
            WS_OVERLAPPEDWINDOW,
            false,
            WINDOW_EX_STYLE(0),
            dpi,
        );
        info.ptMinTrackSize.x = bounds.right - bounds.left;
        info.ptMinTrackSize.y = bounds.bottom - bounds.top;
        return LRESULT(0);
    }
    if APP.is_null() {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    if msg != 0 && msg == (*APP).taskbar_created && (*APP).tray_hidden {
        if !tray::add(hwnd) {
            restore_from_tray(hwnd);
        }
        return LRESULT(0);
    }
    match msg {
        WM_CLOSE => {
            if !(*APP).close_prompt_open {
                let behavior = (*APP).shared.lock().unwrap().close_behavior;
                let selected = if behavior == CloseBehavior::Ask {
                    choose_close_behavior(hwnd, false)
                } else {
                    Some(behavior)
                };
                match selected {
                    Some(CloseBehavior::Tray) if !(*APP).tray_hidden => hide_in_tray(hwnd),
                    Some(CloseBehavior::Quit) => {
                        let _ = DestroyWindow(hwnd);
                    }
                    _ => {}
                }
            }
        }
        QUIT_FOR_UPDATE => {
            if (*APP).ready_update.is_some() {
                let _ = DestroyWindow(hwnd);
            }
        }
        tray::EVENT => {
            if (*APP).tray_hidden {
                match lp.0 as u32 & 0xffff {
                    0x400 | 0x401 | WM_LBUTTONUP | WM_LBUTTONDBLCLK => restore_from_tray(hwnd),
                    WM_CONTEXTMENU | WM_RBUTTONUP => match tray::menu(hwnd) {
                        Some(tray::MenuAction::Open) => restore_from_tray(hwnd),
                        Some(tray::MenuAction::Quit) => {
                            let _ = DestroyWindow(hwnd);
                        }
                        None => {}
                    },
                    _ => {}
                }
            }
        }
        WAKE => {
            WAKE_PENDING.store(false, Ordering::Release);
            let had_remote_capture = !(*APP).buttons.is_empty();
            let (chrome, canvas, leave_fullscreen) = drain_events(&mut *APP);
            let update_changed = drain_updates(&mut *APP);
            if leave_fullscreen {
                toggle_fullscreen(hwnd);
            }
            if had_remote_capture && (*APP).buttons.is_empty() && GetCapture() == hwnd {
                let _ = ReleaseCapture();
            }
            if chrome || (update_changed && !(*APP).layout.remote()) {
                layout_window(hwnd);
                sync_status(&mut *APP);
                let _ = InvalidateRect(hwnd, None, false);
            } else if canvas {
                let rect = (*APP).layout.canvas;
                let _ = InvalidateRect(hwnd, Some(&rect), false);
            }
        }
        CONNECT => {
            let app = &*APP;
            let edit = HWND(lp.0 as *mut _);
            let action = {
                let state = app.shared.lock().unwrap();
                match app.layout.page {
                    Page::Home if edit == app.input && state.handle.is_none() => {
                        Some(Action::Connect)
                    }
                    Page::RelayHost
                        if edit == app.relay_edits[2] && state.relay.registration.is_none() =>
                    {
                        Some(Action::RegistrationToggle)
                    }
                    Page::RelayNode
                        if app.relay_edits[..2].contains(&edit) && state.relay.node.is_none() =>
                    {
                        Some(Action::NodeToggle)
                    }
                    _ => None,
                }
            };
            if let Some(action) = action {
                run_action(hwnd, action, None);
            }
        }
        TAB_FROM_EDIT if !(*APP).layout.remote() => step_focus(&mut *APP),
        WM_COMMAND if (wp.0 >> 16) as u32 == EN_CHANGE => {
            let app = &*APP;
            let edit = HWND(lp.0 as *mut _);
            if edit == app.input || edit == app.relay_edits[2] {
                let _ = PostMessageW(hwnd, REFRESH_PREVIEW, WPARAM(0), LPARAM(0));
            }
        }
        REFRESH_PREVIEW => refresh_preview(&mut *APP),
        WM_PAINT => paint(&mut *APP),
        WM_DROPFILES => start_transfer(hwnd, controls::dropped_files(HDROP(wp.0 as *mut _))),
        WM_ERASEBKGND => return LRESULT(1),
        // The edit controls are native, so they are told the palette here:
        // panel fill, ink text, and the placeholder in secondary ink.
        WM_CTLCOLOREDIT | WM_CTLCOLORSTATIC
            if (*APP).input == HWND(lp.0 as *mut _)
                || (*APP).relay_edits.contains(&HWND(lp.0 as *mut _)) =>
        {
            let pal = theme::palette();
            let dc = HDC(wp.0 as *mut _);
            SetBkColor(dc, COLORREF(pal.panel));
            SetTextColor(dc, COLORREF(pal.ink));
            let brush = theme::brush(pal.panel);
            return LRESULT(brush.0 as isize);
        }
        WM_SIZE => {
            layout_window(hwnd);
            let _ = InvalidateRect(hwnd, None, false);
        }
        WM_DPICHANGED => {
            (*APP).dpi = (wp.0 as u16 as u32).max(96);
            let r = &*(lp.0 as *const RECT);
            let _ = SetWindowPos(
                hwnd,
                None,
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        WM_ENTERSIZEMOVE => {
            (*APP).moving_window = true;
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        WM_EXITSIZEMOVE => {
            (*APP).moving_window = false;
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        WM_TIMER if wp.0 == MOTION_TIMER => {
            if (*APP).layout.home() && !(*APP).input_visible && (*APP).motion.input_ready() {
                layout_window(hwnd);
            }
            invalidate_chrome(&*APP);
            if !motion_active(&*APP) {
                let _ = KillTimer(hwnd, MOTION_TIMER);
                (*APP).motion_timer = false;
            }
        }
        WM_TIMER if wp.0 == DISCONNECT_TOAST_TIMER => {
            let a = &mut *APP;
            if a.disconnected_until
                .is_none_or(|until| Instant::now() >= until)
            {
                a.disconnected_until = None;
                let _ = KillTimer(hwnd, DISCONNECT_TOAST_TIMER);
                let rect = view::disconnect_toast_bounds(&a.layout);
                let _ = InvalidateRect(hwnd, Some(&rect), false);
            }
        }
        WM_TIMER if wp.0 == PREVIEW_TIMER => {
            let app = &*APP;
            let (changed, pending) = {
                let mut state = app.shared.lock().unwrap();
                (state.preview.poll(), state.preview.pending())
            };
            if changed {
                invalidate_chrome(app);
            }
            if !pending {
                let _ = KillTimer(hwnd, PREVIEW_TIMER);
            }
        }
        WM_TIMER => (*APP).metrics.report(),
        WM_SETTINGCHANGE => {
            theme::refresh_system_theme();
            (*APP).motion.set_enabled(animations_enabled());
            layout_window(hwnd);
            schedule_motion(&mut *APP);
            invalidate_chrome(&*APP);
        }
        WM_MOUSEMOVE => {
            let point = mouse_point(lp);
            let app = &mut *APP;
            // While the slider is held, the pointer sets the limit directly.
            if app.dragging_rate {
                let track = app.layout.rate_track;
                let span = (track.right - track.left).max(1);
                let position =
                    ((point.0 - track.left) as f32 / span as f32).clamp(0.0, 1.0);
                let mut state = app.shared.lock().unwrap();
                state.bitrate_kbps = rcremote::rate::slider_to_kbps(position);
                apply_stream_settings(&state);
                drop(state);
                invalidate_chrome(app);
                return LRESULT(0);
            }
            let hover = if app.buttons.is_empty() {
                app.layout.block_at(point)
            } else {
                None
            };
            set_hover(app, hover);
            if hover.is_some() {
                let mut leave = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut leave);
            }
            if hover.is_none() {
                forward_position(app, point, !app.buttons.is_empty());
            }
        }
        WM_MOUSELEAVE_MESSAGE => {
            set_hover(&mut *APP, None);
        }
        WM_SETCURSOR if (lp.0 as u16) == HTCLIENT as u16 => {
            let mut point = POINT::default();
            let _ = GetCursorPos(&mut point);
            let _ = ScreenToClient(hwnd, &mut point);
            let button = (*APP).layout.hit((point.x, point.y));
            let cursor = if button.is_some() {
                IDC_HAND
            } else {
                IDC_ARROW
            };
            if let Ok(cursor) = LoadCursorW(None, cursor) {
                SetCursor(cursor);
                return LRESULT(1);
            }
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_RBUTTONDOWN | WM_RBUTTONDBLCLK | WM_MBUTTONDOWN
        | WM_MBUTTONDBLCLK => {
            let point = mouse_point(lp);
            if matches!(msg, WM_LBUTTONDOWN | WM_LBUTTONDBLCLK) {
                if let Some(action) = (*APP).layout.hit(point) {
                    (*APP).dragging_rate = action == Action::BandwidthSlider;
                    run_action(hwnd, action, Some(point));
                    return LRESULT(0);
                }
            }
            let button = mouse_button(msg);
            if forward_position(&*APP, point, false) {
                if GetFocus() != hwnd {
                    SetFocus(hwnd).ok();
                }
                let app = &mut *APP;
                if button == 0 {
                    app.ime_anchor = Some(POINT {
                        x: point.0,
                        y: point.1,
                    });
                }
                app.buttons.insert(button);
                if let Some(handle) = &app.shared.lock().unwrap().handle {
                    handle.send_mouse_button(button, true);
                }
                SetCapture(hwnd);
            }
        }
        WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP => {
            (*APP).dragging_rate = false;
            let app = &mut *APP;
            let button = mouse_button(msg);
            if app.buttons.remove(&button) {
                forward_position(app, mouse_point(lp), true);
                if let Some(handle) = &app.shared.lock().unwrap().handle {
                    handle.send_mouse_button(button, false);
                }
                if app.buttons.is_empty() {
                    ReleaseCapture().ok();
                }
            }
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            let (x, y) = mouse_point(lp);
            let mut point = POINT { x, y };
            let _ = ScreenToClient(hwnd, &mut point);
            if forward_position(&*APP, (point.x, point.y), false) {
                if let Some(handle) = &(*APP).shared.lock().unwrap().handle {
                    handle.send_wheel((wp.0 >> 16) as i16, msg == WM_MOUSEHWHEEL);
                }
            }
        }
        WM_CAPTURECHANGED => release_buttons(&mut *APP),
        WM_KILLFOCUS => {
            let had_remote_capture = !(*APP).buttons.is_empty();
            release_keys(&mut *APP);
            release_buttons(&mut *APP);
            if had_remote_capture && GetCapture() == hwnd {
                ReleaseCapture().ok();
            }
            cancel_composition(hwnd);
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        WM_IME_STARTCOMPOSITION if remote_input_enabled(&*APP) => {
            (*APP).composing = true;
            crate::ime::position(hwnd, ime_anchor(&*APP));
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        WM_IME_NOTIFY if wp.0 == IMN_OPENCANDIDATE as usize && (*APP).composing => {
            crate::ime::position(hwnd, ime_anchor(&*APP));
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        WM_IME_COMPOSITION if lp.0 & GCS_RESULTSTR.0 as isize != 0 => {
            if remote_input_enabled(&*APP) {
                if let Some(text) = crate::ime::result(hwnd) {
                    send_ime_text(&*APP, &text);
                    let flags = lp.0 & !(GCS_RESULTSTR.0 as isize);
                    if flags != 0 {
                        return DefWindowProcW(hwnd, msg, wp, LPARAM(flags));
                    }
                    return LRESULT(0);
                }
            }
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        WM_IME_CHAR if (*APP).layout.remote() => {
            send_ime_text(&*APP, &[wp.0 as u16]);
        }
        WM_IME_ENDCOMPOSITION => {
            (*APP).composing = false;
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let key = wp.0 as u16;
            if (*APP).layout.settings() || (*APP).layout.relay() {
                match key {
                    0x09 => step_focus(&mut *APP),
                    0x0D | 0x20 => {
                        if let Some(action) = (*APP).focus {
                            run_action(hwnd, action, (*APP).layout.centre_of(action, (*APP).focus_group));
                        }
                    }
                    0x1B => run_action(hwnd, Action::Back, None),
                    _ => return DefWindowProcW(hwnd, msg, wp, lp),
                }
                return LRESULT(0);
            }
            let (connected, fullscreen, view_only) = {
                let state = (*APP).shared.lock().unwrap();
                (state.connected, state.fullscreen, state.view_only)
            };
            match key {
                _ if connected && ((*APP).composing || key == VK_PROCESSKEY.0) => {
                    return DefWindowProcW(hwnd, msg, wp, lp);
                }
                0x09 if !connected => step_focus(&mut *APP),
                0x0D | 0x20 if !connected => {
                    if let Some(action) = (*APP).focus {
                        run_action(hwnd, action, (*APP).layout.centre_of(action, (*APP).focus_group));
                    }
                }
                0x72 if connected => toggle_fullscreen(hwnd),
                0x1B if fullscreen => toggle_fullscreen(hwnd),
                0x1B if !connected => run_action(hwnd, Action::CancelConnect, None),
                0x73 if connected => run_action(hwnd, Action::QualityUp, None),
                0x74 if connected => run_action(hwnd, Action::QualityDown, None),
                _ if connected && !view_only => {
                    let app = &mut *APP;
                    if let Some(handle) = &app.shared.lock().unwrap().handle {
                        handle.send_key(key, true);
                        app.keys.insert(key);
                    }
                }
                _ => return DefWindowProcW(hwnd, msg, wp, lp),
            }
        }
        WM_KEYUP | WM_SYSKEYUP => {
            let app = &mut *APP;
            if app.keys.remove(&(wp.0 as u16)) {
                if let Some(handle) = &app.shared.lock().unwrap().handle {
                    handle.send_key(wp.0 as u16, false);
                }
            }
        }
        WM_DESTROY => {
            if (*APP).tray_hidden {
                tray::remove(hwnd);
            }
            HWND_TARGET.store(0, Ordering::Release);
            drain_updates(&mut *APP);
            release_keys(&mut *APP);
            release_buttons(&mut *APP);
            let state = (*APP).shared.lock().unwrap();
            if let Some(h) = &state.handle {
                if state.connected {
                    h.disconnect();
                } else {
                    h.cancel_connection();
                }
            }
            drop(state);
            rcremote::util::request_shutdown();
            let _ = KillTimer(hwnd, 1);
            let _ = KillTimer(hwnd, MOTION_TIMER);
            let _ = KillTimer(hwnd, DISCONNECT_TOAST_TIMER);
            PostQuitMessage(0);
        }
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    LRESULT(0)
}

const WM_MOUSELEAVE_MESSAGE: u32 = 0x02A3;

unsafe fn choose_close_behavior(hwnd: HWND, settings: bool) -> Option<CloseBehavior> {
    if (*APP).close_prompt_open {
        return None;
    }
    let current = (*APP).shared.lock().unwrap().close_behavior;
    (*APP).close_prompt_open = true;
    let selected = tray::choose(hwnd, current, settings);
    (*APP).close_prompt_open = false;
    if let Some(behavior) = selected {
        match behavior.save() {
            Ok(()) => (*APP).shared.lock().unwrap().close_behavior = behavior,
            Err(error) => {
                rcremote::warn2!("[tray] save_close_behavior_failed error={error}");
                MessageBoxW(
                    hwnd,
                    w!("这次仍会执行所选动作。下次需要重新选择。"),
                    w!("未能保存关窗设置"),
                    MB_OK | MB_ICONWARNING,
                );
                return if settings { None } else { selected };
            }
        }
    }
    selected
}

unsafe fn hide_in_tray(hwnd: HWND) {
    if !tray::add(hwnd) {
        MessageBoxW(
            hwnd,
            w!("无法添加通知区域图标，窗口仍会保持打开。"),
            w!("RCRemote"),
            MB_OK | MB_ICONWARNING,
        );
        return;
    }
    release_keys(&mut *APP);
    release_buttons(&mut *APP);
    if GetCapture() == hwnd {
        let _ = ReleaseCapture();
    }
    (*APP).tray_hidden = true;
    let _ = ShowWindow(hwnd, SW_HIDE);
}

unsafe fn restore_from_tray(hwnd: HWND) {
    (*APP).tray_hidden = false;
    tray::remove(hwnd);
    let _ = ShowWindow(hwnd, SW_SHOW);
    let _ = SetForegroundWindow(hwnd);
    post_redraw();
}

unsafe fn layout_for(hwnd: HWND, dpi: u32, state: &Mutex<AppState>) -> Layout {
    let mut rect = RECT::default();
    let _ = GetClientRect(hwnd, &mut rect);
    Layout::new(rect, dpi, &state.lock().unwrap())
}

unsafe fn animations_enabled() -> bool {
    let mut value = BOOL(1);
    let _ = SystemParametersInfoW(
        SPI_GETCLIENTAREAANIMATION,
        0,
        Some((&mut value as *mut BOOL).cast()),
        SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
    );
    value.as_bool()
}

fn motion_active(app: &App) -> bool {
    let connecting = app.layout.home() && app.shared.lock().unwrap().handle.is_some();
    app.motion.active(connecting)
}

unsafe fn schedule_motion(app: &mut App) {
    if !app.motion_timer && motion_active(app) {
        app.motion_timer = SetTimer(app.hwnd, MOTION_TIMER, 15, None) != 0;
    }
}

unsafe fn invalidate_chrome(app: &App) {
    if app.layout.remote() {
        let _ = InvalidateRect(app.hwnd, Some(&app.layout.header), false);
        let _ = InvalidateRect(app.hwnd, Some(&app.layout.footer), false);
    } else {
        let _ = InvalidateRect(app.hwnd, None, false);
    }
}

unsafe fn set_hover(app: &mut App, hover: Option<(Action, u8)>) {
    if app.hover == hover {
        return;
    }
    app.hover = hover;
    app.motion.hover(hover);
    schedule_motion(app);
    invalidate_chrome(app);
}

unsafe fn step_focus(app: &mut App) {
    let focused = GetFocus();
    // Each stop is a control and, for the window's own blocks, the block the
    // keyboard is on. Segments and disclosures keep their own identity.
    let mut items: Vec<(HWND, Option<(Action, u8)>)> = Vec::new();
    if app.input_visible {
        items.push((app.input, None));
    }
    items.extend(
        app.relay_edits
            .iter()
            .zip(app.layout.relay_inputs)
            .filter(|(_, rect)| rect.is_some())
            .map(|(&edit, _)| (edit, None)),
    );
    items.extend(
        app.layout
            .buttons
            .iter()
            .filter(|button| button.enabled)
            .map(|button| (app.hwnd, Some((button.action, button.group)))),
    );
    if items.is_empty() {
        return;
    }
    let current = items.iter().position(|&(hwnd, target)| {
        hwnd == focused
            && match target {
                None => true,
                Some((action, group)) => {
                    app.focus == Some(action) && app.focus_group == group
                }
            }
    });
    let backwards = GetKeyState(i32::from(VK_SHIFT.0)) < 0;
    let len = items.len();
    let index = if backwards {
        current.map_or(len - 1, |index| (index + len - 1) % len)
    } else {
        current.map_or(0, |index| (index + 1) % len)
    };
    let (hwnd, target) = items[index];
    SetFocus(hwnd).ok();
    match target {
        Some((action, group)) => {
            app.focus = Some(action);
            app.focus_group = group;
        }
        None => {
            app.focus = None;
            app.focus_group = 0;
        }
    }
    invalidate_chrome(app);
}

unsafe fn sync_status(app: &mut App) {
    let (status, notice) = {
        let state = app.shared.lock().unwrap();
        (state.status.clone(), state.host_notice)
    };
    if status != app.previous_status {
        app.previous_status = status;
        app.motion.status();
        schedule_motion(app);
    }
    // A new notice on the host panel starts its own wipe and hold.
    if let Some(text) = notice {
        if app.motion.notice(text) {
            schedule_motion(app);
        }
    }
}

unsafe fn layout_window(hwnd: HWND) {
    let (edit, rect, dpi, visible, changed, page_changed) = {
        let a = &mut *APP;
        let previous = a.layout.page;
        a.layout = layout_for(hwnd, a.dpi, &a.shared);
        if previous != a.layout.page {
            a.ime_anchor = None;
            a.hover = None;
            a.focus = None;
            a.focus_group = 0;
            a.motion.enter();
            schedule_motion(a);
        }
        let visible = a.layout.home() && (a.motion.input_ready() || !a.motion_timer);
        let changed = a.input_visible != visible;
        a.input_visible = visible;
        (
            a.input,
            a.layout.input,
            a.dpi,
            visible,
            changed,
            previous != a.layout.page,
        )
    };
    if !(*APP).layout.remote() {
        cancel_composition(hwnd);
    }
    let app = &*APP;
    let (node_running, registered, connecting) = {
        let state = app.shared.lock().unwrap();
        (
            state.relay.node.is_some(),
            state.relay.registration.is_some(),
            state.handle.is_some(),
        )
    };
    for ((&field, rect), read_only) in app.relay_edits.iter().zip(app.layout.relay_inputs).zip([
        node_running,
        node_running,
        registered,
    ]) {
        if let Some(rect) = rect {
            SendMessageW(
                field,
                EM_SETREADONLY,
                WPARAM(usize::from(read_only)),
                LPARAM(0),
            );
            position_edit(field, rect, dpi);
        } else if page_changed {
            let _ = ShowWindow(field, SW_HIDE);
        }
    }
    if !visible && changed {
        let _ = ShowWindow(edit, SW_HIDE);
    }
    if visible {
        SendMessageW(
            edit,
            EM_SETREADONLY,
            WPARAM(usize::from(connecting)),
            LPARAM(0),
        );
        position_edit(edit, rect, dpi);
        if changed {
            SetFocus(edit).ok();
        }
    } else if page_changed {
        let focus = match app.layout.page {
            Page::RelayHost if !registered => app.relay_edits[2],
            Page::RelayNode if !node_running => app.relay_edits[0],
            _ => hwnd,
        };
        SetFocus(focus).ok();
    }
    if page_changed {
        let _ = PostMessageW(hwnd, REFRESH_PREVIEW, WPARAM(0), LPARAM(0));
    }
}

unsafe fn refresh_preview(app: &mut App) {
    let (changed, pending) = {
        let mut state = app.shared.lock().unwrap();
        let target = match app.layout.page {
            Page::Home => PreviewTarget::from_input(&edit_text(app.input)),
            Page::RelayHost => {
                let input = edit_text(app.relay_edits[2]);
                let local = crate::relayui::parse_invitation(&input).ok()
                    .and_then(|(address, key)| state.relay.local_node(address, key));
                PreviewTarget::invitation(&input, local)
            }
            _ => None,
        };
        (state.preview.set_target(target), state.preview.pending())
    };
    if changed {
        invalidate_chrome(app);
    }
    if pending {
        SetTimer(app.hwnd, PREVIEW_TIMER, POLL_INTERVAL.as_millis() as u32, None);
    }
}

unsafe fn position_edit(edit: HWND, rect: RECT, dpi: u32) {
    let font = theme::font(view::scale(17, dpi), Face::Field);
    SendMessageW(edit, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(0));
    SendMessageW(
        edit,
        EM_SETMARGINS,
        WPARAM((EC_LEFTMARGIN | EC_RIGHTMARGIN) as usize),
        LPARAM((view::scale(8, dpi) * 65537) as isize),
    );
    let _ = SetWindowPos(
        edit,
        None,
        rect.left,
        rect.top,
        rect.right - rect.left,
        rect.bottom - rect.top,
        SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_FRAMECHANGED,
    );
}

fn mouse_point(lp: LPARAM) -> (i32, i32) {
    (lp.0 as i16 as i32, (lp.0 >> 16) as i16 as i32)
}

fn mouse_button(message: u32) -> u8 {
    match message {
        WM_RBUTTONDOWN | WM_RBUTTONUP | WM_RBUTTONDBLCLK => 1,
        WM_MBUTTONDOWN | WM_MBUTTONUP | WM_MBUTTONDBLCLK => 2,
        _ => 0,
    }
}

fn fit(area: RECT, w: u32, h: u32) -> Option<RECT> {
    let (width, height) = (area.right - area.left, area.bottom - area.top);
    if width <= 0 || height <= 0 || w == 0 || h == 0 {
        return None;
    }
    let scale = (width as f64 / w as f64).min(height as f64 / h as f64);
    let dw = ((w as f64 * scale).round() as i32).max(1);
    let dh = ((h as f64 * scale).round() as i32).max(1);
    let x = area.left + (width - dw) / 2;
    let y = area.top + (height - dh) / 2;
    Some(theme::rc(x, y, x + dw, y + dh))
}

fn forward_position(a: &App, (x, y): (i32, i32), captured: bool) -> bool {
    if a.moving_window {
        return false;
    }
    let Some(frame) = &a.frame else {
        return false;
    };
    let Some(r) = fit(a.layout.canvas, frame.width, frame.height) else {
        return false;
    };
    if !captured && !theme::inside(r, (x, y)) {
        return false;
    }
    let state = a.shared.lock().unwrap();
    if !state.connected || state.view_only || frame.monitor != state.monitor {
        return false;
    }
    let Some(handle) = &state.handle else {
        return false;
    };
    let x = (x - r.left).clamp(0, (r.right - r.left - 1).max(0));
    let y = (y - r.top).clamp(0, (r.bottom - r.top - 1).max(0));
    handle.send_mouse_move(
        (i64::from(x) * i64::from(frame.width) / i64::from((r.right - r.left).max(1))) as i32,
        (i64::from(y) * i64::from(frame.height) / i64::from((r.bottom - r.top).max(1))) as i32,
    );
    true
}

fn release_keys(a: &mut App) {
    let keys = std::mem::take(&mut a.keys);
    if let Some(handle) = &a.shared.lock().unwrap().handle {
        for key in keys {
            handle.send_key(key, false);
        }
    }
}

fn release_buttons(a: &mut App) {
    let buttons = std::mem::take(&mut a.buttons);
    if let Some(handle) = &a.shared.lock().unwrap().handle {
        for button in buttons {
            handle.send_mouse_button(button, false);
        }
    }
}

fn remote_input_enabled(a: &App) -> bool {
    let state = a.shared.lock().unwrap();
    state.connected && !state.view_only && !a.moving_window
}

fn ime_anchor(a: &App) -> POINT {
    let area = a.layout.canvas;
    let pad = view::scale(12, a.dpi);
    let point = a.ime_anchor.unwrap_or(POINT {
        x: area.left + pad,
        y: area.top + pad,
    });
    POINT {
        x: point.x.clamp(area.left, (area.right - pad).max(area.left)),
        y: point.y.clamp(area.top, (area.bottom - pad).max(area.top)),
    }
}

fn send_ime_text(a: &App, text: &[u16]) {
    let state = a.shared.lock().unwrap();
    if state.connected && !state.view_only && !a.moving_window {
        if let Some(handle) = &state.handle {
            handle.send_text(text);
        }
    }
}

unsafe fn cancel_composition(hwnd: HWND) {
    if std::mem::take(&mut (*APP).composing) {
        crate::ime::cancel(hwnd);
    }
}

fn drain_updates(a: &mut App) -> bool {
    let mut changed = false;
    while let Some(event) = a
        .updates
        .as_ref()
        .and_then(|updates| updates.try_recv().ok())
    {
        let status = match event {
            UpdateEvent::Status(status) => status,
            UpdateEvent::Ready(update) => {
                let status = UpdateStatus::Ready(update.version.clone());
                a.ready_update = Some(update);
                status
            }
        };
        a.shared.lock().unwrap().update_status = status;
        changed = true;
    }
    changed
}

fn drain_events(a: &mut App) -> (bool, bool, bool) {
    let mut chrome = false;
    let mut canvas = false;
    let mut leave_fullscreen = false;
    let mut events_seen = false;
    {
        let mut state = a.shared.lock().unwrap();
        while let Some(event) = state
            .events
            .as_ref()
            .and_then(|events| events.try_recv().ok())
        {
            events_seen = true;
            if !matches!(&event, NetEvent::Frame(_)) {
                chrome = true;
            }
            match event {
                NetEvent::Connecting(status) => state.status = status,
                NetEvent::Error(status) => {
                    state.switching_display = false;
                    state.status = status;
                }
                NetEvent::Connected(route, peer) => {
                    state.route = route;
                    state.peer = Some(peer);
                    state.connected = true;
                    state.page = Page::Home;
                    a.disconnected_until = None;
                    state.status.clear();
                    a.frame = None;
                    a.metrics = RenderMetrics::new();
                    if let Some(h) = &state.handle {
                        apply_stream_settings(&state);
                        h.set_clipboard_sync(state.clipboard_sync && !state.view_only);
                        if !state.view_only {
                            h.query_shared_files();
                        }
                    }
                }
                NetEvent::DisplayModes(modes) => {
                    if modes.monitor == state.monitor {
                        state.display_modes = Some(modes);
                    }
                }
                NetEvent::ScreenInfo {
                    w,
                    h,
                    monitor,
                    monitors,
                } => {
                    if state.monitor != monitor || state.remote_size != (w, h) {
                        a.frame = None;
                    }
                    state.remote_size = (w, h);
                    state.monitor = monitor;
                    state.monitors = monitors;
                    state.display_modes = None;
                    if state.switching_display {
                        state.switching_display = false;
                        if state.status == "正在切换远端分辨率" {
                            state.status.clear();
                        }
                    }
                }
                NetEvent::Frame(latest) => {
                    if let Some(frame) = latest.lock().unwrap().take() {
                        state.remote_size = (frame.width, frame.height);
                        state.monitor = frame.monitor;
                        state.actual_true_color = frame.true_color;
                        a.frame = Some(frame);
                        canvas = true;
                    }
                }
                NetEvent::Disconnected(reason) | NetEvent::ConnectionFailed(reason) => {
                    if state.connected {
                        state.status.clear();
                        let timer = unsafe {
                            SetTimer(a.hwnd, DISCONNECT_TOAST_TIMER, DISCONNECT_TOAST_MS, None)
                        };
                        if timer != 0 {
                            a.disconnected_until = Some(
                                Instant::now()
                                    + Duration::from_millis(u64::from(DISCONNECT_TOAST_MS)),
                            );
                        }
                    } else {
                        state.status = reason;
                    }
                    state.connected = false;
                    state.peer = None;
                    state.rate_panel = false;
                    state.session_bar = false;
                    state.display_modes = None;
                    state.switching_display = false;
                    state.handle = None;
                    state.events = None;
                    state.shared_files = None;
                    state.audio = false;
                    state.remote_size = (0, 0);
                    state.fps = 0;
                    state.kbps = 0;
                    state.rtt = None;
                    state.limited = false;
                    state.monitors = 0;
                    state.actual_true_color = false;
                    state.lock_after_disconnect = false;
                    state.monitor = 0;
                    a.frame = None;
                    a.keys.clear();
                    a.buttons.clear();
                    leave_fullscreen = state.fullscreen;
                }
                NetEvent::FileStatus { session, message } => {
                    if state.connected
                        && state.handle.as_ref().is_some_and(|h| h.session == session)
                    {
                        state.status = message;
                    }
                }
                NetEvent::SharedFiles { session, files } => {
                    if state.handle.as_ref().is_some_and(|h| h.session == session) {
                        if state.status == "正在刷新远端共享文件" {
                            state.status = if files.is_empty() {
                                "远端共享文件夹为空"
                            } else {
                                "远端共享文件已更新，在文件菜单中选择下载"
                            }
                            .into();
                        }
                        state.shared_files = Some(files);
                    }
                }
                NetEvent::AudioFailed {
                    session,
                    id,
                    message,
                } => {
                    if state
                        .handle
                        .as_ref()
                        .is_some_and(|h| h.session == session && h.audio_failed(id))
                    {
                        state.audio = false;
                        state.status = message.into();
                    }
                }
                NetEvent::Stat { fps, kbps, rtt } => {
                    state.fps = fps;
                    state.kbps = kbps;
                    state.rtt = rtt;
                }
                NetEvent::ServerStat {
                    fps,
                    kbps,
                    limited,
                    dropped,
                } => {
                    state.limited = limited;
                    rcremote::dbg2!(
                        "host stats fps={fps} kbps={kbps} legacy_deferred_tiles={dropped}"
                    );
                }
            }
        }
    }
    (chrome || !events_seen, canvas, leave_fullscreen)
}

fn apply_stream_settings(state: &AppState) {
    if let Some(handle) = &state.handle {
        handle.set_quality(
            state.quality,
            state.target_fps,
            state.bitrate_kbps,
            state.true_color,
            state.lock_after_disconnect,
        );
    }
}

unsafe fn start_transfer(hwnd: HWND, paths: Vec<PathBuf>) {
    if APP.is_null() || paths.is_empty() {
        return;
    }
    {
        let mut state = (*APP).shared.lock().unwrap();
        if !state.connected || state.view_only {
            return;
        }
        if paths.iter().any(|path| !path.is_file()) {
            state.status = "请选择文件。文件夹可以压缩后发送".into();
        } else if let Some(handle) = &state.handle {
            state.status = if handle.send_files(paths) {
                "正在准备文件".into()
            } else {
                "已有文件正在发送".into()
            };
        }
    }
    sync_status(&mut *APP);
    invalidate_chrome(&*APP);
    let _ = hwnd;
}

unsafe fn open_session_menu(hwnd: HWND, action: Action) {
    let (menu, anchor, shared_files) = {
        let app = &*APP;
        let state = app.shared.lock().unwrap();
        let Some(menu) = controls::session_menu(action, &state) else {
            return;
        };
        let Some(button) = app.layout.buttons.iter().find(|b| b.action == action) else {
            return;
        };
        let files = if action == Action::Files {
            state.shared_files.clone()
        } else {
            None
        };
        (
            menu,
            POINT {
                x: button.rect.left,
                y: button.rect.bottom + 2,
            },
            files,
        )
    };
    let command = menu.select(hwnd, anchor);
    if APP.is_null() || !(*APP).shared.lock().unwrap().connected {
        return;
    }
    match command {
        Some(Command::Action(action)) => run_action(hwnd, action, None),
        Some(Command::Monitor(index)) => {
            let state = (*APP).shared.lock().unwrap();
            if let Some(handle) = &state.handle {
                handle.select_monitor(index);
            }
        }
        Some(Command::Resolution(monitor, mode)) => {
            let mut state = (*APP).shared.lock().unwrap();
            if !state.view_only
                && !state.switching_display
                && state.monitor == monitor
                && state
                    .display_modes
                    .as_ref()
                    .is_some_and(|modes| modes.modes.contains(&mode))
            {
                if let Some(handle) = &state.handle {
                    handle.set_display_mode(monitor, mode);
                    state.switching_display = true;
                    state.status = "正在切换远端分辨率".into();
                }
            }
        }
        Some(Command::Fps(fps)) => {
            let mut state = (*APP).shared.lock().unwrap();
            state.target_fps = fps;
            apply_stream_settings(&state);
        }
        Some(Command::Bandwidth(kbps)) => {
            let mut state = (*APP).shared.lock().unwrap();
            state.bitrate_kbps = kbps;
            apply_stream_settings(&state);
        }
        Some(Command::Download(index)) => {
            let name =
                shared_files.and_then(|files| files.get(index).map(|(name, _)| name.clone()));
            let mut state = (*APP).shared.lock().unwrap();
            if let (Some(name), Some(handle)) = (name, &state.handle) {
                if !state.view_only && handle.download_file(name) {
                    state.status = "远端正在准备文件".into();
                }
            }
        }
        _ => {}
    }
    invalidate_chrome(&*APP);
}

unsafe fn open_devices(hwnd: HWND) {
    let (menu, anchor) = {
        let app = &*APP;
        let state = app.shared.lock().unwrap();
        let Some(button) = app
            .layout
            .buttons
            .iter()
            .find(|b| b.action == Action::Devices)
        else {
            return;
        };
        let Some(mut menu) = controls::Menu::new() else {
            return;
        };
        menu.item(
            "收藏当前连接码",
            false,
            GetWindowTextLengthW(app.input) > 0,
            Command::Bookmark,
        );
        if !state.devices.is_empty() {
            menu.separator();
        }
        for (index, device) in state.devices.iter().enumerate() {
            let lan = device.lan_address().is_some();
            menu.group(
                device.label(),
                &[
                    ("连接", false, true, Command::ConnectDevice(index)),
                    ("识别唤醒网卡", false, lan, Command::DiscoverDevice(index)),
                    (
                        "局域网唤醒",
                        false,
                        lan && device.mac.is_some(),
                        Command::WakeDevice(index),
                    ),
                    ("移除收藏", false, true, Command::RemoveDevice(index)),
                ],
            );
        }
        (
            menu,
            POINT {
                x: button.rect.left,
                y: button.rect.bottom + 2,
            },
        )
    };
    let Some(command) = menu.select(hwnd, anchor) else {
        return;
    };
    if APP.is_null() {
        return;
    }
    let app = &mut *APP;
    let mut state = app.shared.lock().unwrap();
    if state.handle.is_some() {
        return;
    }
    match command {
        Command::Bookmark => {
            let mut text = [0u16; 769];
            let n = GetWindowTextW(app.input, &mut text).max(0) as usize;
            state.status = match devices::bookmark(
                &mut state.devices,
                &String::from_utf16_lossy(&text[..n]),
            ) {
                Ok(()) => "已收藏设备".into(),
                Err(error) => error,
            };
        }
        Command::ConnectDevice(index) => {
            let Some(device) = state.devices.get(index) else {
                return;
            };
            let input = device.input.clone();
            drop(state);
            crate::uiact::connect_with(&input, app.shared.clone());
            return;
        }
        Command::RemoveDevice(index) => {
            if index >= state.devices.len() {
                return;
            }
            let mut updated = state.devices.clone();
            updated.remove(index);
            state.status = match devices::update(&mut state.devices, updated) {
                Ok(()) => "已移除收藏".into(),
                Err(error) => error,
            };
        }
        Command::DiscoverDevice(index) | Command::WakeDevice(index) => {
            let Some(device) = state.devices.get(index).cloned() else {
                return;
            };
            let Some(target) = device.lan_address() else {
                return;
            };
            let shared = app.shared.clone();
            state.status = "正在访问局域网设备".into();
            std::thread::spawn(move || {
                let status = match command {
                    Command::DiscoverDevice(_) => devices::discover(target).and_then(|mac| {
                        let mut state = shared.lock().unwrap();
                        let mut updated = state.devices.clone();
                        let saved = updated
                            .iter_mut()
                            .find(|saved| saved.addr == device.addr)
                            .ok_or("设备已移除")?;
                        saved.mac = Some(mac);
                        devices::update(&mut state.devices, updated)?;
                        Ok("已保存唤醒网卡")
                    }),
                    _ => device
                        .mac
                        .ok_or("请先识别唤醒网卡".into())
                        .and_then(|mac| devices::wake(target, mac))
                        .map(|()| "已发送局域网唤醒请求"),
                };
                let mut state = shared.lock().unwrap();
                if state.handle.is_none() {
                    state.status = status.map(str::to_string).unwrap_or_else(|error| error);
                }
                drop(state);
                post_redraw();
            });
        }
        _ => {}
    }
    drop(state);
    sync_status(app);
    invalidate_chrome(app);
}

unsafe fn open_local_options(hwnd: HWND) {
    let (menu, anchor) = {
        let app = &*APP;
        let state = app.shared.lock().unwrap();
        let Some(button) = app
            .layout
            .buttons
            .iter()
            .find(|b| b.action == Action::LocalOptions)
        else {
            return;
        };
        let Some(mut menu) = controls::Menu::new() else {
            return;
        };
        for (label, action) in [
            ("打开本机共享文件夹", Action::SharedFolder),
            ("打开本机接收文件夹", Action::ReceivedFolder),
        ] {
            menu.item(label, false, true, Command::Action(action));
        }
        menu.separator();
        menu.item(
            "更换局域网连接码…",
            false,
            !state.host_code.is_empty(),
            Command::Action(Action::Renew),
        );
        (
            menu,
            POINT {
                x: button.rect.left,
                y: button.rect.bottom + 2,
            },
        )
    };
    if let Some(Command::Action(action)) = menu.select(hwnd, anchor) {
        if !APP.is_null() {
            run_action(hwnd, action, None);
        }
    }
}

/// The close-window choice for a segment index.
fn close_choice(segment: u8) -> Option<CloseBehavior> {
    match segment {
        0 => Some(CloseBehavior::Ask),
        1 => Some(CloseBehavior::Tray),
        2 => Some(CloseBehavior::Quit),
        _ => None,
    }
}

unsafe fn run_action(hwnd: HWND, action: Action, at: Option<(i32, i32)>) {
    if action == Action::Overlay {
        let mut state = (*APP).shared.lock().unwrap();
        state.overlay = !state.overlay;
        drop(state);
        layout_window(hwnd);
        invalidate_chrome(&*APP);
        return;
    }
    if action == Action::SessionBar {
        let mut state = (*APP).shared.lock().unwrap();
        state.session_bar = !state.session_bar;
        if !state.session_bar {
            state.rate_panel = false;
        }
        drop(state);
        layout_window(hwnd);
        invalidate_chrome(&*APP);
        return;
    }
    if matches!(
        action,
        Action::BandwidthPanel
            | Action::BandwidthUp
            | Action::BandwidthDown
            | Action::BandwidthSlider
            | Action::BandwidthPreset
    ) {
        {
            let mut state = (*APP).shared.lock().unwrap();
            match action {
                Action::BandwidthPanel => state.rate_panel = !state.rate_panel,
                Action::BandwidthUp => {
                    let next = if state.bitrate_kbps == 0 {
                        rcremote::rate::BITRATE_MAX_KBPS
                    } else {
                        rcremote::rate::snap_kbps(state.bitrate_kbps + 1_000)
                    };
                    state.bitrate_kbps = next;
                    apply_stream_settings(&state);
                }
                Action::BandwidthDown => {
                    let next = if state.bitrate_kbps == 0 {
                        rcremote::rate::BITRATE_MAX_KBPS
                    } else {
                        rcremote::rate::snap_kbps(state.bitrate_kbps.saturating_sub(1_000))
                    };
                    state.bitrate_kbps = next.max(rcremote::rate::BITRATE_MIN_KBPS);
                    apply_stream_settings(&state);
                }
                Action::BandwidthSlider => {
                    if let Some(point) = at {
                        let track = (*APP).layout.rate_track;
                        let span = (track.right - track.left).max(1);
                        let position = ((point.0 - track.left) as f32 / span as f32).clamp(0.0, 1.0);
                        state.bitrate_kbps = rcremote::rate::slider_to_kbps(position);
                        apply_stream_settings(&state);
                    }
                }
                Action::BandwidthPreset => {
                    if let Some(point) = at {
                        let index = (*APP).layout.preset_at(point);
                        state.bitrate_kbps = view::preset_kbps(index);
                        apply_stream_settings(&state);
                    }
                }
                _ => {}
            }
        }
        layout_window(hwnd);
        invalidate_chrome(&*APP);
        return;
    }
    if action == Action::PublicRoute {
        let open = (*APP).shared.lock().unwrap().public_route.is_none();
        if open {
            crate::hostsvc::open_public_route((*APP).shared.clone());
        } else {
            crate::hostsvc::close_public_route(&(*APP).shared);
        }
        layout_window(hwnd);
        invalidate_chrome(&*APP);
        return;
    }
    if action == Action::CopyPublicCode {
        let code = (*APP)
            .shared
            .lock()
            .unwrap()
            .public_route
            .as_ref()
            .map(|route| route.code.clone());
        if let Some(code) = code {
            let copied = crate::clipboard::set_text(&code);
            (*APP).shared.lock().unwrap().host_notice = Some(if copied {
                "已复制公网连接码"
            } else {
                "无法访问剪贴板"
            });
        }
        sync_status(&mut *APP);
        layout_window(hwnd);
        invalidate_chrome(&*APP);
        return;
    }
    if action == Action::Appearance {
        let segment = at.map_or(0, |point| (*APP).layout.segment_of(action, point));
        let choice = theme::Appearance::of(segment);
        let saved = preferences::set_appearance(choice);
        theme::set_appearance(choice);
        let mut state = (*APP).shared.lock().unwrap();
        state.appearance = choice;
        if let Err(error) = saved {
            rcremote::warn2!("[settings] write_appearance_failed error={error}");
            state.status = "无法保存外观设置".into();
        }
        drop(state);
        layout_window(hwnd);
        sync_status(&mut *APP);
        invalidate_chrome(&*APP);
        return;
    }
    if action == Action::CloseBehavior {
        // The click was on the segmented control; the segment decides the value.
        let segment = at.map_or(0, |point| (*APP).layout.segment_of(action, point));
        if let Some(behavior) = close_choice(segment) {
            let mut state = (*APP).shared.lock().unwrap();
            if state.close_behavior != behavior {
                match behavior.save() {
                    Ok(()) => state.close_behavior = behavior,
                    Err(error) => {
                        rcremote::warn2!("[tray] save_close_behavior_failed error={error}");
                        state.status = "无法保存关窗设置".into();
                    }
                }
            }
        }
        layout_window(hwnd);
        sync_status(&mut *APP);
        invalidate_chrome(&*APP);
        return;
    }
    if action == Action::ToggleNote {
        // The explanation follows the pointer, so there is nothing to toggle.
        return;
    }
    if action == Action::PublicRoute {
        let open = (*APP).shared.lock().unwrap().public_route.is_none();
        if open {
            crate::hostsvc::open_public_route((*APP).shared.clone());
        } else {
            crate::hostsvc::close_public_route(&(*APP).shared);
        }
        layout_window(hwnd);
        invalidate_chrome(&*APP);
        return;
    }
    if action == Action::CopyPublicCode {
        let code = (*APP)
            .shared
            .lock()
            .unwrap()
            .public_route
            .as_ref()
            .map(|route| route.code.clone());
        if let Some(code) = code {
            let copied = crate::clipboard::set_text(&code);
            (*APP).shared.lock().unwrap().host_notice = Some(if copied {
                "已复制公网连接码"
            } else {
                "无法访问剪贴板"
            });
        }
        sync_status(&mut *APP);
        layout_window(hwnd);
        invalidate_chrome(&*APP);
        return;
    }
    if action == Action::Appearance {
        let segment = at.map_or(0, |point| (*APP).layout.segment_of(action, point));
        let choice = theme::Appearance::of(segment);
        let saved = preferences::set_appearance(choice);
        theme::set_appearance(choice);
        let mut state = (*APP).shared.lock().unwrap();
        state.appearance = choice;
        if let Err(error) = saved {
            rcremote::warn2!("[settings] write_appearance_failed error={error}");
            state.status = "无法保存外观设置".into();
        }
        drop(state);
        layout_window(hwnd);
        sync_status(&mut *APP);
        invalidate_chrome(&*APP);
        return;
    }
    if action == Action::CloseBehavior {
        // The click was on the segmented control; the segment decides the value.
        let segment = at.map_or(0, |point| (*APP).layout.segment_of(action, point));
        if let Some(behavior) = close_choice(segment) {
            let mut state = (*APP).shared.lock().unwrap();
            if state.close_behavior != behavior {
                match behavior.save() {
                    Ok(()) => state.close_behavior = behavior,
                    Err(error) => {
                        rcremote::warn2!("[tray] save_close_behavior_failed error={error}");
                        state.status = "无法保存关窗设置".into();
                    }
                }
            }
        }
        layout_window(hwnd);
        sync_status(&mut *APP);
        invalidate_chrome(&*APP);
        return;
    }
    if action == Action::ToggleNote {
        let row = at.and_then(|point| (*APP).layout.note_of(point));
        let mut state = (*APP).shared.lock().unwrap();
        state.note_row = match (state.note_row, row) {
            (Some(open), Some(row)) if open == row => None,
            (_, Some(row)) => Some(row),
            (open, None) => open,
        };
        drop(state);
        layout_window(hwnd);
        invalidate_chrome(&*APP);
        return;
    }
    if action == Action::Devices {
        open_devices(hwnd);
        return;
    }
    if action == Action::LocalOptions {
        open_local_options(hwnd);
        return;
    }
    if matches!(action, Action::Renew | Action::RenewRelayCode)
        && MessageBoxW(
            hwnd,
            w!("更换后，之前分享的连接码将失效。"),
            if action == Action::Renew {
                w!("更换局域网连接码？")
            } else {
                w!("更换中继连接码？")
            },
            MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2,
        ) != IDYES
    {
        return;
    }
    if matches!(
        action,
        Action::Monitor | Action::Resolution | Action::Operations | Action::Files
    ) {
        open_session_menu(hwnd, action);
        return;
    }
    if action == Action::SendFiles {
        let paths = controls::pick_files(hwnd);
        start_transfer(hwnd, paths);
        return;
    }
    if matches!(action, Action::ReceivedFolder | Action::SharedFolder) {
        let path = if action == Action::ReceivedFolder {
            crate::paths::received_dir()
        } else {
            crate::paths::shared_dir()
        };
        let _ = std::fs::create_dir_all(&path);
        let _ = std::process::Command::new("explorer.exe").arg(path).spawn();
        return;
    }
    if action == Action::Fullscreen {
        toggle_fullscreen(hwnd);
        return;
    }
    if matches!(action, Action::Disconnect | Action::ViewOnly) {
        let had_remote_capture = !(*APP).buttons.is_empty();
        release_buttons(&mut *APP);
        release_keys(&mut *APP);
        if had_remote_capture && GetCapture() == hwnd {
            let _ = ReleaseCapture();
        }
        cancel_composition(hwnd);
    }
    let a = &mut *APP;
    a.motion.press(action);
    schedule_motion(a);
    if settings_action(a, action) || relay_action(a, action) {
        layout_window(hwnd);
        invalidate_chrome(&*APP);
        return;
    }
    if action == Action::Connect && a.layout.home() {
        submit_connection(a);
    } else if action == Action::PasteCode && a.layout.home() {
        if let Some(code) = crate::clipboard::get_text().filter(|text| !text.trim().is_empty()) {
            let code = code.trim();
            if code.encode_utf16().count() <= 768 {
                set_edit_text(a.input, code);
                SetFocus(a.input).ok();
                a.shared.lock().unwrap().status.clear();
            } else {
                a.shared.lock().unwrap().status = "剪贴板内容太长，请只复制连接码".into();
            }
        } else {
            a.shared.lock().unwrap().status = "请先复制对方发来的连接码".into();
        }
    } else if action == Action::CancelConnect {
        let mut state = a.shared.lock().unwrap();
        if !state.connected {
            if let Some(handle) = state.handle.take() {
                state.events = None;
                handle.cancel_connection();
                state.status.clear();
            }
        }
        drop(state);
        set_hover(a, None);
    } else if action == Action::Renew {
        crate::hostsvc::regenerate(&a.shared);
    } else if action == Action::Copy {
        let code = a.shared.lock().unwrap().host_code.clone();
        if !code.is_empty() {
            let copied = crate::clipboard::set_text(&code);
            a.shared.lock().unwrap().host_notice = Some(if copied {
                "已复制局域网连接码"
            } else {
                "无法访问剪贴板"
            });
        }
    } else {
        {
            let mut s = a.shared.lock().unwrap();
            if action == Action::ClipboardSync {
                s.clipboard_sync = !s.clipboard_sync;
            }
            if action == Action::Audio {
                s.audio = !s.audio;
            }
            if action == Action::ViewOnly {
                s.view_only = !s.view_only;
            }
            if action == Action::RefreshFiles {
                s.status = "正在刷新远端共享文件".into();
            }
            let setting = match action {
                Action::QualityUp => {
                    s.quality = (s.quality + 6).min(100);
                    true
                }
                Action::QualityDown => {
                    s.quality = s.quality.saturating_sub(6).max(20);
                    true
                }
                Action::TrueColor => {
                    s.true_color = !s.true_color;
                    true
                }
                Action::LockAfterDisconnect => {
                    s.lock_after_disconnect = !s.lock_after_disconnect;
                    true
                }
                _ => false,
            };
            if setting {
                apply_stream_settings(&s);
            }
            if let Some(h) = &s.handle {
                match action {
                    Action::Refresh => h.request_keyframe(),
                    Action::ClipboardSync | Action::ViewOnly => {
                        h.set_clipboard_sync(s.clipboard_sync && !s.view_only);
                        if s.view_only {
                            h.cancel_files();
                        } else if action == Action::ViewOnly {
                            h.query_shared_files();
                        }
                    }
                    Action::RefreshFiles => h.query_shared_files(),
                    Action::Audio => h.set_audio(s.audio),
                    Action::CancelFiles => h.cancel_files(),
                    Action::Disconnect => h.disconnect(),
                    _ => {}
                }
            }
        }
    }
    layout_window(hwnd);
    sync_status(&mut *APP);
    invalidate_chrome(&*APP);
}

unsafe fn submit_connection(app: &mut App) {
    use crate::relayui::{is_node_invitation, parse_invitation};
    let text = edit_text(app.input);
    let raw = text.trim();
    if is_node_invitation(raw) {
        {
            let mut state = app.shared.lock().unwrap();
            if state.handle.is_some() {
                return;
            }
            if let Err(error) = parse_invitation(raw) {
                state.status = error;
                return;
            }
            if state.relay.registration.is_some() {
                state.status = "这是节点接入信息。切换节点前，请先停止本机上线".into();
                return;
            }
            state.page = Page::RelayHost;
            state.relay.registration_notice.clear();
            state.status.clear();
        }
        let target = app.relay_edits[2];
        let hwnd = app.hwnd;
        set_edit_text(target, raw);
        set_edit_text(app.input, "");
        layout_window(hwnd);
        SetFocus(target).ok();
    } else if raw.is_empty() {
        app.shared.lock().unwrap().status = "请粘贴对方发来的连接码".into();
    } else if rcremote::relay::valid_secret(raw) {
        app.shared.lock().unwrap().status = "只有一段密钥，请复制完整的连接码".into();
    } else {
        crate::uiact::connect_with(raw, app.shared.clone());
    }
}

unsafe fn relay_action(app: &mut App, action: Action) -> bool {
    use Action::*;
    if !matches!(
        action,
        RelayHostPage
            | RelayNodePage
            | NodeToggle
            | CopyInvitation
            | RegistrationToggle
            | CopyRelayCode
            | RenewRelayCode
    ) {
        return false;
    }
    let mut state = app.shared.lock().unwrap();
    match action {
        RelayHostPage => state.page = Page::RelayHost,
        RelayNodePage => state.page = Page::RelayNode,
        NodeToggle if state.page == Page::RelayNode => {
            if state.relay.node.take().is_some() {
                state.relay.node_status = "节点已停止".into();
            } else if let Err(error) = state.relay.start_node(
                &edit_text(app.relay_edits[0]),
                &edit_text(app.relay_edits[1]),
            ) {
                state.relay.node_status = error;
            }
        }
        CopyInvitation if state.page == Page::RelayNode && state.relay.node.is_some() => {
            state.relay.node_status = if crate::clipboard::set_text(&state.relay.invitation()) {
                format!("已复制接入信息 · TCP {}", state.relay.profile.port)
            } else {
                "无法访问剪贴板".into()
            };
        }
        RegistrationToggle if state.page == Page::RelayHost => {
            state.relay.registration_notice.clear();
            if state.relay.registration.take().is_some() {
                state.relay.registration_notice = "已停止上线".into();
            } else if let Err(error) = state
                .relay
                .start_registration(&edit_text(app.relay_edits[2]))
            {
                state.relay.registration_notice = error;
            }
        }
        CopyRelayCode if state.page == Page::RelayHost => {
            state.relay.registration_notice.clear();
            if let Some(host) = &mut state.relay.registration {
                let copied = host.code().is_some_and(crate::clipboard::set_text);
                host.copy_result = Some(copied);
            }
        }
        RenewRelayCode if state.page == Page::RelayHost => {
            state.relay.registration_notice = match state.relay.renew_registration_code() {
                Ok(()) => "已更换中继连接码，旧码已失效".into(),
                Err(error) => {
                    rcremote::warn2!("[relay] renew_access_failed error={error}");
                    "无法保存新码，已保留原中继连接码".into()
                }
            };
        }
        _ => {}
    }
    true
}

fn settings_action(app: &mut App, action: Action) -> bool {
    if !matches!(
        action,
        Action::Settings
            | Action::Back
            | Action::ToggleStartup
            | Action::ToggleAutoUpdate
            | Action::Appearance
            | Action::CheckUpdate
            | Action::InstallUpdate
    ) {
        return false;
    }
    let mut state = app.shared.lock().unwrap();
    if state.connected {
        return true;
    }
    match action {
        Action::Settings => {
            state.page = Page::Settings;
            match preferences::startup() {
                Ok(startup) => {
                    state.startup = startup;
                    state.startup_error = None;
                }
                Err(error) => {
                    state.startup_error = Some("无法读取开机自启状态");
                    rcremote::warn2!("[settings] read_startup_failed error={error}");
                }
            }
        }
        Action::Back => {
            state.page = if state.page == Page::RelayNode {
                Page::Settings
            } else {
                Page::Home
            };
        }
        Action::ToggleStartup if state.page == Page::Settings => {
            let enabled = state.startup != Startup::ThisCopy;
            match preferences::set_startup(enabled) {
                Ok(()) => {
                    state.startup = if enabled {
                        Startup::ThisCopy
                    } else {
                        Startup::Off
                    };
                    state.startup_error = None;
                }
                Err(error) => {
                    state.startup_error = Some("无法保存开机自启设置");
                    rcremote::warn2!("[settings] write_startup_failed error={error}");
                }
            }
        }
        Action::ToggleAutoUpdate
            if state.page == Page::Settings && cfg!(target_arch = "x86_64") =>
        {
            let enabled = !state.auto_update;
            match preferences::set_auto_update(enabled) {
                Ok(()) => {
                    state.auto_update = enabled;
                    state.auto_update_error = false;
                }
                Err(error) => {
                    state.auto_update_error = true;
                    rcremote::warn2!("[settings] write_update_preference_failed error={error}");
                }
            }
        }
        Action::CheckUpdate if state.page == Page::Settings && state.update_status.can_check() => {
            state.update_status = UpdateStatus::Checking;
            app.updates = Some(updater::check_in_background());
        }
        Action::InstallUpdate if state.page == Page::Settings && app.ready_update.is_some() => {
            let _ = unsafe { PostMessageW(app.hwnd, QUIT_FOR_UPDATE, WPARAM(0), LPARAM(0)) };
        }
        _ => {}
    }
    true
}

unsafe fn toggle_fullscreen(hwnd: HWND) {
    let (was_fullscreen, saved) = {
        let a = &mut *APP;
        let mut state = a.shared.lock().unwrap();
        let fullscreen = state.fullscreen;
        if !state.connected && !fullscreen {
            return;
        }
        if !fullscreen {
            a.saved.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
            let _ = GetWindowPlacement(hwnd, &mut a.saved);
        }
        state.fullscreen = !fullscreen;
        (fullscreen, a.saved)
    };
    (*APP).motion.enter();
    schedule_motion(&mut *APP);
    if was_fullscreen {
        SetWindowLongW(
            hwnd,
            GWL_STYLE,
            (WS_OVERLAPPEDWINDOW | WS_VISIBLE | WS_CLIPCHILDREN).0 as i32,
        );
        let _ = SetWindowPlacement(hwnd, &saved);
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED,
        );
    } else {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            let r = info.rcMonitor;
            SetWindowLongW(
                hwnd,
                GWL_STYLE,
                (WS_POPUP | WS_VISIBLE | WS_CLIPCHILDREN).0 as i32,
            );
            let _ = SetWindowPos(
                hwnd,
                None,
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_NOZORDER | SWP_FRAMECHANGED,
            );
        }
    }
    layout_window(hwnd);
    let _ = InvalidateRect(hwnd, None, false);
}

unsafe fn paint(a: &mut App) {
    let mut ps = PAINTSTRUCT::default();
    let target = BeginPaint(a.hwnd, &mut ps);
    let layout = &a.layout;
    let size = (layout.window.right, layout.window.bottom);
    if size.0 > 0 && size.1 > 0 {
        if a.back.as_ref().is_none_or(|buffer| buffer.size != size) {
            a.back = BackBuffer::new(target, size.0, size.1);
        }
        let dc = a.back.as_ref().map_or(target, |back| back.dc);
        let area = layout.canvas;
        let clip = ps.rcPaint;
        let mut sample = None;
        if layout.remote() && RectVisible(target, &area).as_bool() {
            let start = Instant::now();
            theme::fill(dc, area, theme::CANVAS);
            if let Some(f) = &a.frame {
                if let Some(rect) = fit(area, f.width, f.height) {
                    if draw_frame(dc, rect, f) {
                        sample = Some((f, start));
                    }
                }
            } else {
                theme::type_line(
                    dc,
                    area,
                    "正在等待远端画面",
                    theme::BAR_INK,
                    view::scale(17, a.dpi),
                    Face::Body,
                    DT_CENTER,
                );
            }
        }
        if !layout.remote() || clip.top < area.top || clip.bottom > area.bottom {
            view::chrome(
                dc,
                layout,
                &a.shared.lock().unwrap(),
                a.hover,
                a.focus.map(|action| (action, a.focus_group)),
                a.motion.sample(),
            );
        }
        // The figures overlay lies over the picture, so it is painted with
        // every frame rather than only when the chrome is repainted.
        if layout.remote() {
            let state = a.shared.lock().unwrap();
            if state.overlay {
                view::draw_overlay(dc, layout, &state);
            }
        }
        if (layout.home() || layout.relay())
            && a.disconnected_until
                .is_some_and(|until| Instant::now() < until)
        {
            view::disconnect_toast(dc, layout);
        }
        let painted = a.back.is_none()
            || BitBlt(
                target,
                clip.left,
                clip.top,
                clip.right - clip.left,
                clip.bottom - clip.top,
                dc,
                clip.left,
                clip.top,
                SRCCOPY,
            )
            .is_ok();
        if let Some((f, start)) = sample.filter(|_| painted) {
            if a.metrics.last_frame != Some((f.session, f.frame_id)) {
                a.metrics.last_frame = Some((f.session, f.frame_id));
                a.metrics
                    .wait
                    .record(start.saturating_duration_since(f.ready_at));
                a.metrics.paint.record(start.elapsed());
            }
        }
    }
    let _ = EndPaint(a.hwnd, &ps);
}

unsafe fn draw_frame(dc: HDC, r: RECT, f: &FrameInfo) -> bool {
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: f.width as i32,
            biHeight: -(f.height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            biSizeImage: (f.stride * f.height as usize) as u32,
            ..Default::default()
        },
        ..Default::default()
    };
    SetStretchBltMode(dc, COLORONCOLOR);
    let result = StretchDIBits(
        dc,
        r.left,
        r.top,
        r.right - r.left,
        r.bottom - r.top,
        0,
        0,
        f.width as i32,
        f.height as i32,
        Some(f.data.as_ptr().cast()),
        &info,
        DIB_RGB_COLORS,
        SRCCOPY,
    );
    result > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letterboxing_preserves_screen_aspect() {
        assert_eq!(
            fit(theme::rc(0, 10, 800, 610), 1920, 1080),
            Some(theme::rc(0, 85, 800, 535))
        );
        assert!(fit(theme::rc(0, 10, 0, 0), 1920, 1080).is_none());
    }
}
