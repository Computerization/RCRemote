//! Win32 window lifecycle, local controls and remote input.

use crate::client::{ClientHandle, FrameInfo, NetEvent};
use crate::motion::Motion;
use crate::telemetry::Timing;
use crate::theme::{self, Face};
use crate::view::{self, Action, Layout};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

pub const HOST_KIND_IDLE: u8 = 0;
pub const HOST_KIND_LISTEN: u8 = 1;

pub struct AppState {
    pub host_code: String,
    pub host_status: String,
    pub host_kind: u8,
    pub host_session: Option<(std::net::Ipv4Addr, u16, Arc<Mutex<String>>)>,
    pub handle: Option<ClientHandle>,
    pub status: String,
    pub connected: bool,
    pub fps: u32,
    pub kbps: u32,
    pub rtt: Option<u32>,
    pub limited: bool,
    pub deferred: u64,
    pub quality: u32,
    pub target_fps: u32,
    pub bitrate_kbps: u32,
    pub remote_size: (u32, u32),
    pub monitor: u8,
    pub monitors: usize,
    pub fullscreen: bool,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            host_code: String::new(),
            host_status: "正在启动被控服务".into(),
            host_kind: HOST_KIND_IDLE,
            host_session: None,
            handle: None,
            status: String::new(),
            connected: false,
            fps: 0,
            kbps: 0,
            rtt: None,
            limited: false,
            deferred: 0,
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
    shared: Arc<Mutex<AppState>>,
    tx: Sender<NetEvent>,
    rx: Receiver<NetEvent>,
    dpi: u32,
    layout: Layout,
    hover: Option<Action>,
    keys: BTreeSet<u16>,
    buttons: BTreeSet<u8>,
    frame: Option<Arc<FrameInfo>>,
    back: Option<BackBuffer>,
    saved: WINDOWPLACEMENT,
    metrics: RenderMetrics,
    last_clip: String,
    input_visible: bool,
    motion: Motion,
    motion_timer: bool,
    previous_status: String,
}

const EM_LIMITTEXT: u32 = 0x00C5;
const EM_SETMARGINS: u32 = 0x00D3;
const MOTION_TIMER: usize = 2;
const WAKE: u32 = WM_APP + 1;
const CONNECT: u32 = WM_APP + 2;
const TAB_FROM_EDIT: u32 = WM_APP + 3;
static HWND_TARGET: AtomicUsize = AtomicUsize::new(0);
static WAKE_PENDING: AtomicBool = AtomicBool::new(false);
static EDIT_PROC: OnceLock<isize> = OnceLock::new();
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
        let input = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EDIT"),
            PCWSTR::null(),
            WS_CHILD | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32 | ES_PASSWORD as u32),
            0,
            0,
            1,
            1,
            hwnd,
            None,
            instance,
            None,
        )
        .map_err(|error| error.to_string())?;
        let previous = SetWindowLongPtrW(input, GWLP_WNDPROC, edit_proc as *const () as isize);
        if previous == 0 {
            return Err("无法初始化连接输入框".into());
        }
        let _ = EDIT_PROC.set(previous);
        SendMessageW(input, EM_LIMITTEXT, WPARAM(768), LPARAM(0));
        let (tx, rx) = std::sync::mpsc::channel();
        let state = Arc::new(Mutex::new(AppState::default()));
        let dpi = GetDpiForWindow(hwnd).max(96);
        let layout = layout_for(hwnd, dpi, &state);
        let mut app = Box::new(App {
            hwnd,
            input,
            shared: state.clone(),
            tx: tx.clone(),
            rx,
            dpi,
            layout,
            hover: None,
            keys: BTreeSet::new(),
            buttons: BTreeSet::new(),
            frame: None,
            back: None,
            saved: WINDOWPLACEMENT::default(),
            metrics: RenderMetrics::new(),
            last_clip: String::new(),
            input_visible: false,
            motion: Motion::new(animations_enabled()),
            motion_timer: false,
            previous_status: String::new(),
        });
        APP = &mut *app;
        HWND_TARGET.store(hwnd.0 as usize, Ordering::Release);
        crate::hostsvc::start(state.clone(), token);
        schedule_motion(&mut app);
        layout_window(hwnd);
        let _ = ShowWindow(hwnd, SW_SHOW);
        SetTimer(hwnd, 1, 1000, None);
        if !initial_code.trim().is_empty() {
            crate::uiact::connect_with(&initial_code, tx, state);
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
        Ok(())
    }
}

unsafe extern "system" fn edit_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_CHAR && wp.0 == 13 {
        let _ = PostMessageW(
            GetParent(hwnd).unwrap_or_default(),
            CONNECT,
            WPARAM(0),
            LPARAM(0),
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
    let Some(&original) = EDIT_PROC.get() else {
        return DefWindowProcW(hwnd, msg, wp, lp);
    };
    let proc: WNDPROC = std::mem::transmute(original);
    CallWindowProcW(proc, hwnd, msg, wp, lp)
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_GETMINMAXINFO {
        let dpi = GetDpiForWindow(hwnd).max(96);
        let info = &mut *(lp.0 as *mut MINMAXINFO);
        let mut bounds = theme::rc(0, 0, view::scale(700, dpi), view::scale(520, dpi));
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
    match msg {
        WAKE => {
            WAKE_PENDING.store(false, Ordering::Release);
            let (chrome, canvas, leave_fullscreen) = drain_events(&mut *APP);
            if leave_fullscreen {
                toggle_fullscreen(hwnd);
            }
            if GetCapture() == hwnd && (*APP).buttons.is_empty() {
                ReleaseCapture().ok();
            }
            if chrome {
                layout_window(hwnd);
                sync_status(&mut *APP);
                let _ = InvalidateRect(hwnd, None, false);
            } else if canvas {
                let rect = (*APP).layout.canvas;
                let _ = InvalidateRect(hwnd, Some(&rect), false);
            }
        }
        CONNECT => run_action(hwnd, Action::Connect),
        TAB_FROM_EDIT => {
            SetFocus(hwnd).ok();
            set_hover(&mut *APP, Some(Action::Connect));
        }
        WM_PAINT => paint(&mut *APP),
        WM_ERASEBKGND => return LRESULT(1),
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
        WM_TIMER if wp.0 == MOTION_TIMER => {
            if !(*APP).layout.remote && !(*APP).input_visible && (*APP).motion.input_ready() {
                layout_window(hwnd);
            }
            invalidate_chrome(&*APP);
            if !motion_active(&*APP) {
                let _ = KillTimer(hwnd, MOTION_TIMER);
                (*APP).motion_timer = false;
            }
        }
        WM_TIMER => (*APP).metrics.report(),
        WM_SETTINGCHANGE => {
            (*APP).motion.set_enabled(animations_enabled());
            layout_window(hwnd);
            schedule_motion(&mut *APP);
            invalidate_chrome(&*APP);
        }
        WM_MOUSEMOVE => {
            let point = mouse_point(lp);
            let app = &mut *APP;
            let hover = if app.buttons.is_empty() {
                app.layout.hit(point)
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
                    run_action(hwnd, action);
                    return LRESULT(0);
                }
            }
            let button = mouse_button(msg);
            if forward_position(&*APP, point, false) {
                if GetFocus() != hwnd {
                    SetFocus(hwnd).ok();
                }
                let app = &mut *APP;
                app.buttons.insert(button);
                if let Some(handle) = &app.shared.lock().unwrap().handle {
                    handle.send_mouse_button(button, true);
                }
                SetCapture(hwnd);
            }
        }
        WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP => {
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
            release_keys(&mut *APP);
            release_buttons(&mut *APP);
            if GetCapture() == hwnd {
                ReleaseCapture().ok();
            }
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let key = wp.0 as u16;
            let (connected, fullscreen) = {
                let state = (*APP).shared.lock().unwrap();
                (state.connected, state.fullscreen)
            };
            match key {
                0x09 if !connected => {
                    SetFocus((*APP).input).ok();
                }
                0x0D if !connected => run_action(hwnd, (*APP).hover.unwrap_or(Action::Connect)),
                0x72 if connected => toggle_fullscreen(hwnd),
                0x1B if fullscreen => toggle_fullscreen(hwnd),
                0x73 if connected => run_action(hwnd, Action::QualityUp),
                0x74 if connected => run_action(hwnd, Action::QualityDown),
                _ if connected => {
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
            HWND_TARGET.store(0, Ordering::Release);
            release_keys(&mut *APP);
            release_buttons(&mut *APP);
            if let Some(h) = &(*APP).shared.lock().unwrap().handle {
                h.disconnect();
            }
            rcremote::util::request_shutdown();
            let _ = KillTimer(hwnd, 1);
            let _ = KillTimer(hwnd, MOTION_TIMER);
            PostQuitMessage(0);
        }
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    LRESULT(0)
}

const WM_MOUSELEAVE_MESSAGE: u32 = 0x02A3;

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
    let connecting = !app.layout.remote && app.shared.lock().unwrap().handle.is_some();
    app.motion.active(connecting)
}

unsafe fn schedule_motion(app: &mut App) {
    if !app.motion_timer && motion_active(app) {
        app.motion_timer = SetTimer(app.hwnd, MOTION_TIMER, 15, None) != 0;
    }
}

unsafe fn invalidate_chrome(app: &App) {
    if app.layout.remote {
        let _ = InvalidateRect(app.hwnd, Some(&app.layout.header), false);
        let _ = InvalidateRect(app.hwnd, Some(&app.layout.footer), false);
    } else {
        let _ = InvalidateRect(app.hwnd, None, false);
    }
}

unsafe fn set_hover(app: &mut App, hover: Option<Action>) {
    if app.hover == hover {
        return;
    }
    app.hover = hover;
    app.motion.hover(hover);
    schedule_motion(app);
    invalidate_chrome(app);
}

unsafe fn sync_status(app: &mut App) {
    let state = app.shared.lock().unwrap();
    if state.status == app.previous_status {
        return;
    }
    app.previous_status.clone_from(&state.status);
    drop(state);
    app.motion.status();
    schedule_motion(app);
}

unsafe fn layout_window(hwnd: HWND) {
    let (edit, rect, dpi, visible, changed) = {
        let a = &mut *APP;
        let previous = a.layout.remote;
        a.layout = layout_for(hwnd, a.dpi, &a.shared);
        if previous != a.layout.remote {
            a.hover = None;
            a.motion.enter();
            schedule_motion(a);
        }
        let visible = !a.layout.remote && (a.motion.input_ready() || !a.motion_timer);
        let changed = a.input_visible != visible;
        a.input_visible = visible;
        (a.input, a.layout.input, a.dpi, visible, changed)
    };
    if !visible {
        if changed {
            let _ = ShowWindow(edit, SW_HIDE);
            SetFocus(hwnd).ok();
        }
        return;
    }
    let font = theme::font(view::scale(18, dpi), Face::Mono);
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
        SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
    );
    if changed {
        SetFocus(edit).ok();
    }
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
    if !state.connected || frame.monitor != state.monitor {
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

fn drain_events(a: &mut App) -> (bool, bool, bool) {
    let mut chrome = false;
    let mut canvas = false;
    let mut leave_fullscreen = false;
    let mut clipboard = None;
    let mut events_seen = false;
    {
        let mut state = a.shared.lock().unwrap();
        while let Ok(event) = a.rx.try_recv() {
            events_seen = true;
            if !matches!(&event, NetEvent::Frame(_)) {
                chrome = true;
            }
            match event {
                NetEvent::Connecting(status) | NetEvent::Error(status) => state.status = status,
                NetEvent::Connected => {
                    state.connected = true;
                    state.status.clear();
                    a.frame = None;
                    a.metrics = RenderMetrics::new();
                    a.last_clip.clear();
                    if let Some(h) = &state.handle {
                        h.set_quality(state.quality, state.target_fps, state.bitrate_kbps);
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
                }
                NetEvent::Frame(latest) => {
                    if let Some(frame) = latest.lock().unwrap().take() {
                        state.remote_size = (frame.width, frame.height);
                        state.monitor = frame.monitor;
                        a.frame = Some(frame);
                        canvas = true;
                    }
                }
                NetEvent::Disconnected(reason) | NetEvent::ConnectionFailed(reason) => {
                    state.status = if state.connected {
                        format!("连接已结束  /  {reason}")
                    } else {
                        reason
                    };
                    state.connected = false;
                    state.handle = None;
                    state.remote_size = (0, 0);
                    state.fps = 0;
                    state.kbps = 0;
                    state.rtt = None;
                    state.limited = false;
                    state.deferred = 0;
                    state.monitors = 0;
                    state.monitor = 0;
                    a.frame = None;
                    a.keys.clear();
                    a.buttons.clear();
                    leave_fullscreen = state.fullscreen;
                }
                NetEvent::Clipboard(text) => {
                    if text != a.last_clip {
                        a.last_clip = text.clone();
                        clipboard = Some(text);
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
                    state.deferred = dropped;
                    rcremote::dbg2!("host stats fps={fps} kbps={kbps} deferred={dropped}");
                }
            }
        }
    }
    if let Some(text) = clipboard {
        crate::clipboard::set_text(&text);
    }
    (chrome || !events_seen, canvas, leave_fullscreen)
}

fn next_fps(current: u32, up: bool) -> u32 {
    let presets = [15, 24, 30, 45, 60, 90, 120];
    if up {
        presets
            .into_iter()
            .find(|&f| f > current)
            .unwrap_or(current)
    } else {
        presets
            .into_iter()
            .rev()
            .find(|&f| f < current)
            .unwrap_or(current)
    }
}

fn next_bitrate(current: u32, up: bool) -> u32 {
    let presets = [2_000, 5_000, 10_000, 20_000, 50_000, 0];
    let index = presets
        .iter()
        .position(|&value| value == current)
        .unwrap_or(3);
    presets[if up {
        (index + 1).min(presets.len() - 1)
    } else {
        index.saturating_sub(1)
    }]
}

unsafe fn run_action(hwnd: HWND, action: Action) {
    if action == Action::Fullscreen {
        toggle_fullscreen(hwnd);
        return;
    }
    let a = &mut *APP;
    a.motion.press(action);
    schedule_motion(a);
    if action == Action::Connect {
        let mut text = [0u16; 769];
        let n = GetWindowTextW(a.input, &mut text).max(0) as usize;
        if n == 0 {
            a.shared.lock().unwrap().status = "请输入连接信息".into();
        } else {
            crate::uiact::connect_with(
                &String::from_utf16_lossy(&text[..n]),
                a.tx.clone(),
                a.shared.clone(),
            );
        }
    } else if action == Action::Renew {
        crate::hostsvc::regenerate(&a.shared);
    } else if action == Action::Copy {
        let code = a.shared.lock().unwrap().host_code.clone();
        if !code.is_empty() {
            let copied = crate::clipboard::set_text(&code);
            a.shared.lock().unwrap().status = if copied {
                "已复制本机连接码"
            } else {
                "无法访问剪贴板"
            }
            .into();
        }
    } else {
        if action == Action::Disconnect {
            release_buttons(a);
            release_keys(a);
        }
        {
            let mut s = a.shared.lock().unwrap();
            let setting = match action {
                Action::QualityUp => {
                    s.quality = (s.quality + 6).min(100);
                    true
                }
                Action::QualityDown => {
                    s.quality = s.quality.saturating_sub(6).max(20);
                    true
                }
                Action::FpsUp | Action::FpsDown => {
                    s.target_fps = next_fps(s.target_fps, action == Action::FpsUp);
                    true
                }
                Action::BitrateUp | Action::BitrateDown => {
                    s.bitrate_kbps = next_bitrate(s.bitrate_kbps, action == Action::BitrateUp);
                    true
                }
                _ => false,
            };
            if let Some(h) = &s.handle {
                if setting {
                    h.set_quality(s.quality, s.target_fps, s.bitrate_kbps);
                }
                match action {
                    Action::Monitor if s.monitors > 1 => {
                        h.select_monitor(((s.monitor as usize + 1) % s.monitors) as u8)
                    }
                    Action::Refresh => h.request_keyframe(),
                    Action::ClipboardOut => {
                        if let Some(text) = crate::clipboard::get_text() {
                            h.send_clipboard(&text);
                        }
                    }
                    Action::ClipboardIn => h.request_clipboard(),
                    Action::SecureKeys => h.ctrl_alt_del(),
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
        if layout.remote && RectVisible(target, &area).as_bool() {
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
                    theme::WHITE,
                    view::scale(18, a.dpi),
                    Face::Body,
                    DT_CENTER,
                );
            }
        }
        if !layout.remote || clip.top < area.top || clip.bottom > area.bottom {
            view::chrome(
                dc,
                layout,
                &a.shared.lock().unwrap(),
                a.hover,
                a.motion.sample(),
            );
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
