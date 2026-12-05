//! 主控端窗口：Win32 原生窗口 + GDI 绘制（零外部 GUI 依赖，秒启动）
//!
//! 功能：
//! * 启动即有连接栏，地址/令牌可直接输入
//! * F1~F12 快捷键（全屏 / 切屏 / 画质 / 剪贴板 / Ctrl+Alt+Del / 关键帧）
//! * 双缓冲 + StretchDIBits 直接缩放，避免闪烁和额外拷贝

#![cfg(windows)]

use crate::client::{ClientHandle, FrameInfo, MonitorDesc, NetEvent};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

pub struct AppState {
    pub handle: Option<ClientHandle>,
    pub frame: Option<Arc<FrameInfo>>,
    pub events: Option<Receiver<NetEvent>>,
    pub status: String,
    pub addr: String,
    pub token: String,
    pub monitors: Vec<MonitorDesc>,
    pub connected: bool,
    pub last_scale: f32,
    pub last_off: (i32, i32),
    pub fps: u32,
    pub kbps: u32,
    pub rtt: u32,
    pub quality: u32,
    pub target_fps: u32,
    pub remote_size: (u32, u32),
    pub fullscreen: bool,
    pub saved_rect: (i32, i32, i32, i32),
    pub editing: u8, // 0=none 1=addr 2=token
    pub clipboard_sync: bool,
    pub last_clip: String,
    pub auto_connect: bool,
}

impl Default for AppState {
    fn default() -> Self {
        AppState {
            handle: None,
            frame: None,
            events: None,
            status: "输入地址后按 Enter 连接".into(),
            addr: String::new(),
            token: String::new(),
            monitors: Vec::new(),
            connected: false,
            last_scale: 1.0,
            last_off: (0, 0),
            fps: 0,
            kbps: 0,
            rtt: 0,
            quality: 75,
            target_fps: 30,
            remote_size: (0, 0),
            fullscreen: false,
            saved_rect: (0, 0, 1280, 800),
            editing: 1,
            clipboard_sync: true,
            last_clip: String::new(),
            auto_connect: false,
        }
    }
}

pub struct App {
    pub hwnd: HWND,
    pub state: Arc<Mutex<AppState>>,
    pub ev_tx: Sender<NetEvent>,
    mem_dc: HDC,
    mem_bmp: HBITMAP,
    old_bmp: HGDIOBJ,
    back_w: i32,
    back_h: i32,
}

unsafe impl Send for App {}

static mut APP_PTR: *mut App = std::ptr::null_mut();

pub fn run(addr: String, token: String) -> Result<(), String> {
    unsafe {
        let hinst = match GetModuleHandleW(None) {
            Ok(h) => h,
            Err(e) => return Err(e.to_string()),
        };
        let class_name = w!("RCRemoteControlWnd");

        let wc = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as isize as *mut _),
            lpszClassName: class_name,
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 {
            let e = windows::Win32::Foundation::GetLastError();
            return Err(format!("RegisterClassW failed: GetLastError={:?}", e));
        }

        let (ev_tx, ev_rx) = std::sync::mpsc::channel::<NetEvent>();
        let mut st = AppState::default();
        st.addr = addr.clone();
        st.token = token.clone();
        // 命令行给了地址就自动连接，而不是只显示提示（修复：此前只更新状态文本不连接）
        st.auto_connect = !addr.trim().is_empty();
        if !addr.is_empty() {
            st.status = format!("正在连接到 {addr} …");
        } else {
            st.status = "输入地址后按 Enter 连接".into();
        }
        st.events = Some(ev_rx);
        let state = Arc::new(Mutex::new(st));

        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            w!("RCRemote 主控端"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1280,
            800,
            None,
            None,
            hinst,
            None,
        ) {
            Ok(h) => h,
            Err(e) => return Err(format!("CreateWindowExW failed: {e}")),
        };

        let ev_tx2 = ev_tx.clone();
        let app = Box::new(App {
            hwnd,
            state: state.clone(),
            ev_tx,
            mem_dc: HDC::default(),
            mem_bmp: HBITMAP::default(),
            old_bmp: HGDIOBJ::default(),
            back_w: 0,
            back_h: 0,
        });
        APP_PTR = Box::into_raw(app);

        // 命令行带地址时自动发起连接（修复：此前只更新状态文本，不真正连接）
        let auto = state.lock().unwrap().auto_connect;
        if auto && !addr.trim().is_empty() {
            let (host, port) = parse_addr(&addr);
            match crate::client::start(host.clone(), port, token.clone(), true, ev_tx2) {
                Ok(h) => {
                    let mut st = state.lock().unwrap();
                    st.handle = Some(h);
                    st.editing = 0;
                    st.auto_connect = false;
                    st.status = format!("正在连接 {host}:{port} …");
                }
                Err(e) => {
                    state.lock().unwrap().status = format!("连接失败: {e}");
                }
            }
        }
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = UpdateWindow(hwnd);
        let _ = SetTimer(hwnd, 1, 16, None);
        let _ = SetFocus(hwnd);

        let mut msg = MSG::default();
        loop {
            let r = GetMessageW(&mut msg, None, 0, 0);
            if r.0 == 0 || r.0 == -1 {
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        Ok(())
    }
}

fn app() -> Option<&'static mut App> {
    unsafe {
        if APP_PTR.is_null() {
            None
        } else {
            Some(&mut *APP_PTR)
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TIMER => {
            if let Some(a) = app() {
                drain_events(a);
                render(a);
            }
            LRESULT(0)
        }
        WM_PAINT => {
            if let Some(a) = app() {
                render(a);
            }
            LRESULT(0)
        }
        WM_SIZE => {
            if let Some(a) = app() {
                render(a);
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
        | WM_MBUTTONUP | WM_MOUSEMOVE | WM_MOUSEWHEEL => {
            if let Some(a) = app() {
                let (mx, my) = (lo16(lp.0 as u32), hi16(lp.0 as u32));
                handle_mouse(a, msg, mx, my, wp);
            }
            LRESULT(0)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            if let Some(a) = app() {
                let vk = wp.0 as u16;
                handle_keydown(a, vk);
            }
            LRESULT(0)
        }
        WM_CHAR => {
            if let Some(a) = app() {
                let ch = wp.0 as u32;
                handle_char(a, ch);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            if let Some(a) = app() {
                let st = a.state.lock().unwrap();
                if let Some(h) = &st.handle {
                    h.disconnect();
                }
                drop(st);
            }
            let _ = KillTimer(hwnd, 1);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

fn drain_events(a: &mut App) {
    let mut events: Vec<NetEvent> = Vec::new();
    {
        let st = a.state.lock().unwrap();
        if let Some(rx) = &st.events {
            while let Ok(e) = rx.try_recv() {
                events.push(e);
                if events.len() > 400 {
                    break;
                }
            }
        }
    }
    if events.is_empty() {
        return;
    }
    let mut st = a.state.lock().unwrap();
    let mut clip_out: Option<String> = None;
    for e in events {
        match e {
            NetEvent::Connected => {
                st.connected = true;
                st.status = "已连接".into();
                if let Some(h) = &st.handle {
                    h.set_quality(st.quality, st.target_fps);
                }
            }
            NetEvent::ScreenInfo { w, h, monitors, .. } => {
                st.remote_size = (w, h);
                st.monitors = monitors;
                st.status = format!("远端分辨率 {w}x{h}");
            }
            NetEvent::Frame(f) => {
                st.frame = Some(f);
            }
            NetEvent::Disconnected(r) => {
                st.connected = false;
                st.status = format!("连接断开: {r}");
                st.frame = None;
            }
            NetEvent::Error(r) => {
                st.status = r;
            }
            NetEvent::Clipboard(t) => {
                if st.clipboard_sync && t != st.last_clip {
                    st.last_clip = t.clone();
                    clip_out = Some(t);
                }
            }
            NetEvent::Stat { fps, kbps, rtt } => {
                st.fps = fps;
                st.kbps = kbps;
                st.rtt = rtt;
            }
            _ => {}
        }
    }
    drop(st);
    if let Some(t) = clip_out {
        crate::clipboard::set_text(&t);
    }
}

fn handle_keydown(a: &mut App, vk: u16) {
    let mut st = a.state.lock().unwrap();
    // 编辑态：Backspace / Enter / Esc
    if st.editing != 0 {
        match vk {
            0x1B => {
                st.editing = 0;
            }
            0x08 => {
                if st.editing == 1 {
                    st.addr.pop();
                } else {
                    st.token.pop();
                }
            }
            0x0D => {
                let addr = st.addr.trim().to_string();
                let token = st.token.trim().to_string();
                if addr.is_empty() {
                    st.status = "请先输入地址，例如 192.168.1.10:9000".into();
                } else {
                    let (host, port) = parse_addr(&addr);
                    match crate::client::start(
                        host.clone(),
                        port,
                        token.clone(),
                        true,
                        a.ev_tx.clone(),
                    ) {
                        Ok(h) => {
                            st.handle = Some(h);
                            st.status = format!("正在连接 {host}:{port} …");
                            st.connected = false;
                            st.editing = 0;
                        }
                        Err(e) => st.status = format!("连接失败: {e}"),
                    }
                }
            }
            0x09 => {
                st.editing = if st.editing == 1 { 2 } else { 1 };
            }
            _ => {}
        }
        drop(st);
        render(a);
        return;
    }

    match VIRTUAL_KEY(vk) {
        VIRTUAL_KEY(0x70) => {
            st.status = "快捷键: F2全屏 F3自适应 F4画质+ F5画质- F6切屏 F7 Ctrl+Alt+Del F8剪贴板 F9关键帧 F10统计 F11重连 F12断开 Tab输入栏".into()
        }
        VIRTUAL_KEY(0x71) => {
            drop(st);
            toggle_fullscreen(a);
            return;
        }
        VIRTUAL_KEY(0x73) => {
            st.quality = (st.quality + 10).min(100);
            if let Some(h) = &st.handle {
                h.set_quality(st.quality, st.target_fps);
            }
            st.status = format!("画质 {}", st.quality);
        }
        VIRTUAL_KEY(0x74) => {
            st.quality = st.quality.saturating_sub(10).max(10);
            if let Some(h) = &st.handle {
                h.set_quality(st.quality, st.target_fps);
            }
            st.status = format!("画质 {}", st.quality);
        }
        VIRTUAL_KEY(0x75) => {
            if st.monitors.len() > 1 {
                let cur = st.frame.as_ref().map(|f| f.monitor as usize).unwrap_or(0);
                let next = ((cur + 1) % st.monitors.len()) as u8;
                if let Some(h) = &st.handle {
                    h.select_monitor(next);
                }
                st.status = format!("切换显示器 -> {}", next + 1);
            }
        }
        VIRTUAL_KEY(0x76) => {
            if let Some(h) = &st.handle {
                h.ctrl_alt_del();
                st.status = "已发送 Ctrl+Alt+Del".into();
            }
        }
        VIRTUAL_KEY(0x77) => {
            if let (Some(h), Some(t)) = (&st.handle, crate::clipboard::get_text()) {
                h.send_clipboard(&t);
                st.status = format!("剪贴板已同步 ({} 字符)", t.chars().count());
            }
        }
        VIRTUAL_KEY(0x78) => {
            if let Some(h) = &st.handle {
                h.request_keyframe();
                st.status = "已请求关键帧".into();
            }
        }
        VIRTUAL_KEY(0x7A) => {
            let addr = st.addr.clone();
            let token = st.token.clone();
            if !addr.is_empty() {
                let (host, port) = parse_addr(&addr);
                if let Ok(h) = crate::client::start(host.clone(), port, token, true, a.ev_tx.clone())
                {
                    st.handle = Some(h);
                    st.status = format!("重连 {host}:{port} …");
                }
            }
        }
        VIRTUAL_KEY(0x7B) => {
            if let Some(h) = &st.handle {
                h.disconnect();
            }
            st.connected = false;
            st.frame = None;
            st.status = "已断开".into();
        }
        VIRTUAL_KEY(0x09) => {
            st.editing = 1;
        }
        VIRTUAL_KEY(0x1B) => {
            if st.fullscreen {
                drop(st);
                toggle_fullscreen(a);
                return;
            }
        }
        _ => {
            // 普通按键转发到远端
            if st.connected {
                if let Some(h) = &st.handle {
                    h.send_key(vk, true);
                }
            }
        }
    }
    drop(st);
    render(a);
}

fn handle_char(a: &mut App, ch: u32) {
    let mut st = a.state.lock().unwrap();
    if st.editing != 0 {
        if ch == 0x09 || ch == 0x0D || ch == 0x1B || ch == 0x08 {
            return;
        }
        if let Some(c) = char::from_u32(ch) {
            if st.editing == 1 {
                st.addr.push(c);
            } else {
                st.token.push(c);
            }
        }
        drop(st);
        render(a);
        return;
    }
    drop(st);
    if ch < 32 && ch != 9 && ch != 13 {
        return;
    }
    let st = a.state.lock().unwrap();
    if st.connected {
        if let Some(h) = &st.handle {
            if let Some(c) = char::from_u32(ch) {
                h.send_unicode(&c.to_string());
            }
        }
    }
}

fn handle_mouse(a: &mut App, msg: u32, mx: i32, my: i32, wp: WPARAM) {
    let mut st = a.state.lock().unwrap();
    let (rw, rh) = st.remote_size;
    if rw == 0 || rh == 0 || !st.connected {
        return;
    }
    let scale = st.last_scale;
    let off = st.last_off;
    if scale <= 0.0 {
        return;
    }
    let rx = ((mx - off.0) as f32 / scale) as i32;
    let ry = ((my - off.1) as f32 / scale) as i32;
    let h = match &st.handle {
        Some(h) => h,
        None => return,
    };
    match msg {
        WM_MOUSEMOVE => {
            if rx >= 0 && ry >= 0 && rx < rw as i32 && ry < rh as i32 {
                h.send_mouse_move(rx, ry);
            }
        }
        WM_LBUTTONDOWN => {
            h.send_mouse_move(rx, ry);
            h.send_mouse_button(0, true);
        }
        WM_LBUTTONUP => h.send_mouse_button(0, false),
        WM_RBUTTONDOWN => {
            h.send_mouse_move(rx, ry);
            h.send_mouse_button(1, true);
        }
        WM_RBUTTONUP => h.send_mouse_button(1, false),
        WM_MBUTTONDOWN => h.send_mouse_button(2, true),
        WM_MBUTTONUP => h.send_mouse_button(2, false),
        WM_MOUSEWHEEL => {
            let delta = ((wp.0 as i32) >> 16) as i16;
            h.send_wheel(delta);
        }
        _ => {}
    }
}

fn lo16(v: u32) -> i32 {
    (v & 0xFFFF) as i16 as i32
}
fn hi16(v: u32) -> i32 {
    ((v >> 16) & 0xFFFF) as i16 as i32
}

fn toggle_fullscreen(a: &mut App) {
    unsafe {
        let mut st = a.state.lock().unwrap();
        if st.fullscreen {
            st.fullscreen = false;
            let (x, y, w, h) = st.saved_rect;
            drop(st);
            let _ = SetWindowLongW(
                a.hwnd,
                GWL_STYLE,
                (WS_OVERLAPPEDWINDOW | WS_VISIBLE).0 as i32,
            );
            let _ = SetWindowPos(
                a.hwnd,
                HWND_TOPMOST,
                x,
                y,
                w,
                h,
                SWP_NOZORDER | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
            );
        } else {
            let mut rc = RECT::default();
            let _ = GetWindowRect(a.hwnd, &mut rc);
            st.saved_rect = (rc.left, rc.top, rc.right - rc.left, rc.bottom - rc.top);
            st.fullscreen = true;
            drop(st);
            let _ = SetWindowLongW(a.hwnd, GWL_STYLE, (WS_POPUP | WS_VISIBLE).0 as i32);
            let mon = MonitorFromWindow(a.hwnd, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let _ = GetMonitorInfoW(mon, &mut mi);
            let _ = SetWindowPos(
                a.hwnd,
                HWND_TOPMOST,
                mi.rcMonitor.left,
                mi.rcMonitor.top,
                mi.rcMonitor.right - mi.rcMonitor.left,
                mi.rcMonitor.bottom - mi.rcMonitor.top,
                SWP_NOZORDER | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
            );
        }
    }
    render(a);
}

fn ensure_back(a: &mut App, w: i32, h: i32) {
    if a.back_w == w && a.back_h == h && !a.mem_dc.is_invalid() {
        return;
    }
    unsafe {
        if !a.mem_dc.is_invalid() {
            if !a.old_bmp.is_invalid() {
                let _ = SelectObject(a.mem_dc, a.old_bmp);
            }
            if !a.mem_bmp.is_invalid() {
                let _ = DeleteObject(a.mem_bmp);
            }
            let _ = DeleteDC(a.mem_dc);
        }
        let screen = GetDC(None);
        a.mem_dc = CreateCompatibleDC(screen);
        a.mem_bmp = CreateCompatibleBitmap(screen, w.max(1), h.max(1));
        let _ = ReleaseDC(None, screen);
        a.old_bmp = SelectObject(a.mem_dc, a.mem_bmp);
        a.back_w = w;
        a.back_h = h;
    }
}

fn render(a: &mut App) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(a.hwnd, &mut ps);
        let mut rc = RECT::default();
        let _ = GetClientRect(a.hwnd, &mut rc);
        let cw = rc.right - rc.left;
        let ch = rc.bottom - rc.top;
        if cw <= 0 || ch <= 0 {
            let _ = EndPaint(a.hwnd, &ps);
            return;
        }
        ensure_back(a, cw, ch);
        let mdc = a.mem_dc;

        let bg = CreateSolidBrush(COLORREF(0x0018_1818));
        FillRect(mdc, &rc, bg);
        let _ = DeleteObject(bg);

        let (frame, connected, status, fps, kbps, rtt, monitors, quality, editing, addr, token) = {
            let st = a.state.lock().unwrap();
            (
                st.frame.clone(),
                st.connected,
                st.status.clone(),
                st.fps,
                st.kbps,
                st.rtt,
                st.monitors.clone(),
                st.quality,
                st.editing,
                st.addr.clone(),
                st.token.clone(),
            )
        };

        let mut scale = 1.0f32;
        let mut off = (0i32, 0i32);
        if let Some(f) = &frame {
            let sw = cw as f32 / f.width as f32;
            let sh = ch as f32 / f.height as f32;
            scale = sw.min(sh);
            let dw = (f.width as f32 * scale) as i32;
            let dh = (f.height as f32 * scale) as i32;
            off = ((cw - dw) / 2, (ch - dh) / 2);
            blit_bgra(
                mdc, &f.data, f.width as i32, f.height as i32, f.stride, off.0, off.1, dw, dh,
            );
        } else {
            let t = if connected { "等待画面…" } else { "未连接" };
            draw_text(mdc, t, 40, ch / 2 - 30, 0x00A0_A0A0, 30, false);
        }
        {
            let mut st = a.state.lock().unwrap();
            st.last_scale = scale;
            st.last_off = off;
        }

        // 顶栏（未全屏时显示）
        let show_bar = editing != 0 || !connected;
        if show_bar {
            let addr_txt = if addr.is_empty() { "127.0.0.1:9000" } else { &addr };
            let a1 = format!("地址: {addr_txt}{}", if editing == 1 { "  <-" } else { "" });
            let t1 = format!(
                "令牌: {}{}",
                if token.is_empty() { "(留空则不加密)" } else { &token },
                if editing == 2 { "  <-" } else { "" }
            );
            draw_text(mdc, &a1, 16, 12, if editing == 1 { 0x0060_C0FF } else { 0x00C0_C0C0 }, 18, editing == 1);
            draw_text(mdc, &t1, 16, 40, if editing == 2 { 0x0060_C0FF } else { 0x00C0_C0C0 }, 18, editing == 2);
            draw_text(mdc, "Enter 连接    Tab 切换字段    Esc 取消", 16, 70, 0x0088_8888, 14, false);
        }

        // 状态栏
        let bar = RECT { left: 0, top: ch - 30, right: cw, bottom: ch };
        let bb = CreateSolidBrush(COLORREF(0x000C_0C0C));
        FillRect(mdc, &bar, bb);
        let _ = DeleteObject(bb);
        let info = format!(
            "{}  |  {}x{}  |  {}fps {}kbps RTT{}ms  |  画质{}  |  屏幕{}",
            status,
            frame.as_ref().map(|f| f.width).unwrap_or(0),
            frame.as_ref().map(|f| f.height).unwrap_or(0),
            fps,
            kbps,
            rtt,
            quality,
            monitors.len()
        );
        draw_text(mdc, &info, 12, ch - 24, 0x00D0_D0D0, 14, false);
        draw_text(
            mdc,
            "F2全屏 F4/F5画质 F6切屏 F7 CAD F8剪贴板 F9关键帧 F11重连 F12断开",
            12,
            8,
            0x0070_7070,
            13,
            false,
        );

        let _ = BitBlt(hdc, 0, 0, cw, ch, mdc, 0, 0, SRCCOPY);
        let _ = EndPaint(a.hwnd, &ps);
    }
}

unsafe fn blit_bgra(
    hdc: HDC,
    data: &[u8],
    w: i32,
    h: i32,
    stride: usize,
    dx: i32,
    dy: i32,
    dw: i32,
    dh: i32,
) {
    let mut bi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            biSizeImage: (stride * h as usize) as u32,
            ..Default::default()
        },
        ..Default::default()
    };
    let _ = SetStretchBltMode(hdc, HALFTONE);
    let _ = SetBrushOrgEx(hdc, 0, 0, None);
    StretchDIBits(
        hdc,
        dx,
        dy,
        dw,
        dh,
        0,
        0,
        w,
        h,
        Some(data.as_ptr() as *const _),
        &mut bi,
        DIB_RGB_COLORS,
        SRCCOPY,
    );
}

unsafe fn draw_text(hdc: HDC, text: &str, x: i32, y: i32, color: u32, size: i32, bold: bool) {
    let mut wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let font = CreateFontW(
        size,
        0,
        0,
        0,
        if bold { FW_BOLD.0 as i32 } else { FW_NORMAL.0 as i32 },
        0,
        0,
        0,
        DEFAULT_CHARSET.0 as u32,
        OUT_TT_PRECIS.0 as u32,
        CLIP_DEFAULT_PRECIS.0 as u32,
        ANTIALIASED_QUALITY.0 as u32,
        (DEFAULT_PITCH.0 | (FF_DONTCARE.0 << 4)) as u32,
        w!("Microsoft YaHei"),
    );
    let old = SelectObject(hdc, font);
    SetBkMode(hdc, TRANSPARENT);
    SetTextColor(hdc, COLORREF(color));
    let mut r = RECT {
        left: x,
        top: y,
        right: x + 4000,
        bottom: y + size + 12,
    };
    let len = wide.len();
    DrawTextW(hdc, &mut wide[..len - 1], &mut r, DT_LEFT | DT_SINGLELINE);
    SelectObject(hdc, old);
    let _ = DeleteObject(font);
}

pub fn parse_addr(addr: &str) -> (String, u16) {
    let s = addr.trim();
    if let Some((h, p)) = s.rsplit_once(':') {
        if let Ok(port) = p.parse::<u16>() {
            return (h.to_string(), port);
        }
    }
    (s.to_string(), 9000)
}
