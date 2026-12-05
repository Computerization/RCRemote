//! 主界面 —— 两卡片极简布局
//!
//! 结构上刻意做得简单：整屏只有两件事要做
//!   1. 让本机可以被连接（给出连接码）
//!   2. 去连接别人（粘一个连接码）
//!
//! 版面纪律：
//!   * 单列居中，宽度自适应但不超过 680，保证任何窗口尺寸下都不会溢出裁切
//!   * 所有元素先由 `layout()` 算出矩形，再由 `draw()` 按矩形绘制；
//!     绘制阶段不再做任何位置计算，因此不存在"算的和画的差一像素"
//!   * 所有说明都不进界面，只有 "?" 角标，悬停才浮出
//!   * 字号只有 6 级、间距只有 3 档，避免视觉噪音

#![cfg(windows)]

use crate::client::{ClientHandle, FrameInfo, MonitorDesc, NetEvent};
use crate::theme::*;
use std::collections::BTreeSet;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

pub const HOST_KIND_IDLE: u8 = 0;
pub const HOST_KIND_LISTEN: u8 = 1;

// ─────────────────────────── 按钮 / 提示 标识 ───────────────────────────

pub const ID_COPY: u32 = 1;
pub const ID_NEW: u32 = 2;
pub const ID_CONNECT: u32 = 3;
pub const ID_FULLSCREEN: u32 = 4;
pub const ID_QUA_UP: u32 = 5;
pub const ID_QUA_DOWN: u32 = 6;
pub const ID_MONITOR: u32 = 7;
pub const ID_CLIP: u32 = 8;
pub const ID_CAD: u32 = 9;
pub const ID_KEYFRAME: u32 = 10;
pub const ID_DISCONNECT: u32 = 11;
// v1.1：帧率与码率控制
pub const ID_FPS_UP: u32 = 12;
pub const ID_FPS_DOWN: u32 = 13;
pub const ID_BR_UP: u32 = 14;
pub const ID_BR_DOWN: u32 = 15;

mod help {
    pub const CODE: &str = "对方粘上这串码就能连到本机";
    pub const COPY: &str = "复制到剪贴板";
    pub const NEW: &str = "换一串新码，旧的立刻失效";
    pub const INPUT: &str = "粘贴连接码，或输入地址 / 中继地址加空格和令牌";
    pub const CONNECT: &str = "发起连接，同按回车";
    pub const PILL: &str = "本机已在等待连接，随时可以接受控制";
    pub const FULLSCREEN: &str = "全屏看远端（Esc 退出）";
    pub const QUALITY: &str = "画质：同一码率下清晰度与残影的取舍";
    pub const MONITOR: &str = "远端有多台显示器时切换";
    pub const CLIP: &str = "把本机剪贴板发送到远端";
    pub const CAD: &str = "尝试发送 Ctrl+Alt+Del；普通应用不能操作 Windows 安全桌面";
    pub const KEYFRAME: &str = "花屏或卡住时强制刷新整幅画面";
    pub const DISCONNECT: &str = "断开远端";
    pub const FPS: &str = "目标帧率上限。60 更流畅，但更吃 CPU 和带宽";
    pub const BITRATE: &str = "码率上限：每秒最多发多少数据。0 为不限。\
网络卡顿时调低它，比降帧率更能稳住操作手感";
    pub const LIMITED: &str = "正在因码率上限丢块，画面局部可能更新滞后";
}

// ─────────────────────────── 状态 ───────────────────────────

pub struct AppState {
    // 被控侧
    pub host_code: String,
    pub host_status: String,
    pub host_kind: u8,
    pub host_session: Option<(std::net::Ipv4Addr, u16, Arc<Mutex<String>>)>,
    // 主控侧
    pub handle: Option<ClientHandle>,
    pub frame: Option<Arc<FrameInfo>>,
    pub events: Option<Receiver<NetEvent>>,
    pub status: String,
    pub connect_input: String,
    pub editing: bool,
    pub monitors: Vec<MonitorDesc>,
    pub connected: bool,
    pub last_scale: f32,
    pub last_off: (i32, i32),
    pub fps: u32,
    pub kbps: u32,
    pub rtt: u32,
    pub quality: u32,
    pub target_fps: u32,
    /// 码率上限（kbps），0 = 不限
    pub bitrate_kbps: u32,
    /// 服务端实测帧率 / 码率 / 是否被限速（v1.1）
    pub srv_fps: u32,
    pub srv_kbps: u32,
    pub limited: bool,
    pub remote_size: (u32, u32),
    pub fullscreen: bool,
    pub saved_rect: (i32, i32, i32, i32),
    pub clipboard_sync: bool,
    pub last_clip: String,
    pub error: Option<String>,
    pub error_until: std::time::Instant,
}

impl Default for AppState {
    fn default() -> Self {
        AppState {
            host_code: String::new(),
            host_status: String::new(),
            host_kind: HOST_KIND_IDLE,
            host_session: None,
            handle: None,
            frame: None,
            events: None,
            status: String::new(),
            connect_input: String::new(),
            editing: true,
            monitors: Vec::new(),
            connected: false,
            last_scale: 1.0,
            last_off: (0, 0),
            fps: 0,
            kbps: 0,
            rtt: 0,
            quality: 78,
            target_fps: 30,
            bitrate_kbps: 20_000,
            srv_fps: 0,
            srv_kbps: 0,
            limited: false,
            remote_size: (0, 0),
            fullscreen: false,
            saved_rect: (0, 0, 1280, 800),
            clipboard_sync: true,
            last_clip: String::new(),
            error: None,
            error_until: std::time::Instant::now(),
        }
    }
}

// ─────────────────────────── 版面 ───────────────────────────

#[derive(Clone)]
struct Btn {
    id: u32,
    rect: RECT,
    label: String,
    primary: bool,
    danger: bool,
    enabled: bool,
}

struct Help {
    rect: RECT,
    text: &'static str,
}

/// 一帧的完整版面：只由它决定位置，绘制不再算数
struct L {
    header: RECT,
    pill: RECT,
    pill_dot: RECT,
    pill_text: (i32, i32),
    card1: RECT,
    l1_label: (i32, i32),
    code_pos: (i32, i32),
    code_size: i32,
    code_max_w: i32,
    card2: RECT,
    l2_label: (i32, i32),
    input: RECT,
    err_pos: (i32, i32),
    err_max_w: i32,
    canvas: RECT,
    bar: RECT,
    bar_stats: (i32, i32),
    status_bar: RECT,
    status_text: (i32, i32),
    btns: Vec<Btn>,
    helps: Vec<Help>,
}

fn p(v: f32, dpi: f32) -> i32 {
    (v * dpi).round() as i32
}

fn layout(win: RECT, s: &Snap, dpi: f32) -> L {
    let mut btns = Vec::new();
    let mut helps = Vec::new();

    let w = win.right - win.left;
    let _ = w;
    let header_h = p(64.0, dpi);

    let header = rc(0, 0, win.right, header_h);

    // 顶栏右侧状态胶囊
    let pill_h = p(30.0, dpi);
    let pill_w = p(if s.host_ready { 132.0 } else { 116.0 }, dpi);
    let pill = rc(
        win.right - p(28.0, dpi) - pill_w,
        (header_h - pill_h) / 2,
        win.right - p(28.0, dpi),
        (header_h - pill_h) / 2 + pill_h,
    );
    let dot_sz = p(7.0, dpi);
    let pill_dot = rc(
        pill.left + p(14.0, dpi),
        pill.top + (pill_h - dot_sz) / 2,
        pill.left + p(14.0, dpi) + dot_sz,
        pill.top + (pill_h - dot_sz) / 2 + dot_sz,
    );
    let pill_text = (pill.left + p(29.0, dpi), pill.top + p(6.0, dpi));
    let _ = pill_text;
    // 角标永远是小方块，独立于它说明的对象；放在胶囊左侧
    let badge = p(18.0, dpi);
    helps.push(Help {
        rect: rc(
            pill.left - p(8.0, dpi) - badge,
            pill.top + (pill_h - badge) / 2,
            pill.left - p(8.0, dpi),
            pill.top + (pill_h - badge) / 2 + badge,
        ),
        text: help::PILL,
    });

    let status_h = p(34.0, dpi);
    let status_bar = rc(0, win.bottom - status_h, win.right, win.bottom);

    // 远端画面区（连接态用）
    let canvas = rc(0, 0, win.right, win.bottom);

    if s.remote && s.has_frame {
        // ---- 连接态：画面铺满，工具条悬浮在画面之上 ----
        //
        // 工具条宽度策略：按内容自适应，而不是写死宽度。
        // 早期写死 1080，窗口窄于这个值时按钮被右边界裁掉，
        // 用户看不到「断开」。现在先算内容需要多宽，再夹到窗口内；
        // 仍放不下就自动降级成精简按钮组（只留最常用的几个）。
        let bar_h = p(42.0, dpi);
        let bar_top = p(12.0, dpi);
        let pad = p(6.0, dpi);
        let bh = bar_h - pad * 2;
        let btn_sz = p(13.0, dpi);
        let avail = win.right - p(16.0, dpi);

        // 完整按钮组
        let full: [(&str, u32, bool, bool); 11] = [
            ("全屏", ID_FULLSCREEN, false, true),
            ("画质+", ID_QUA_UP, false, true),
            ("画质-", ID_QUA_DOWN, false, true),
            ("帧率+", ID_FPS_UP, false, true),
            ("帧率-", ID_FPS_DOWN, false, true),
            ("码率+", ID_BR_UP, false, true),
            ("码率-", ID_BR_DOWN, false, true),
            ("切屏", ID_MONITOR, false, s.monitors > 1),
            ("剪贴板", ID_CLIP, false, true),
            ("CAD", ID_CAD, false, true),
            ("断开", ID_DISCONNECT, true, true),
        ];
        let full_tips = [
            help::FULLSCREEN,
            help::QUALITY,
            help::QUALITY,
            help::FPS,
            help::FPS,
            help::BITRATE,
            help::BITRATE,
            help::MONITOR,
            help::CLIP,
            help::CAD,
            help::DISCONNECT,
        ];
        // 精简按钮组：窄窗口下保留「最不可能被替代」的那几个
        let compact: [(&str, u32, bool, bool); 5] = [
            ("全屏", ID_FULLSCREEN, false, true),
            ("帧率", ID_FPS_UP, false, true),
            ("码率", ID_BR_UP, false, true),
            ("CAD", ID_CAD, false, true),
            ("断开", ID_DISCONNECT, true, true),
        ];
        let compact_tips = [
            help::FULLSCREEN,
            help::FPS,
            help::BITRATE,
            help::CAD,
            help::DISCONNECT,
        ];

        // 量一下完整组需要多宽
        let width_of = |labels: &[(&str, u32, bool, bool)]| -> i32 {
            let mut w = pad * 2;
            for (label, _, _, _) in labels {
                w += p(14.0, dpi) + btn_sz * (label.chars().count() as i32).max(2);
                w += p(4.0, dpi);
            }
            // 右侧指标区预留
            w + p(300.0, dpi)
        };
        let (specs, tips): (Vec<_>, Vec<_>) = if width_of(&full) <= avail {
            (full.iter().copied().collect(), full_tips.to_vec())
        } else {
            (compact.iter().copied().collect(), compact_tips.to_vec())
        };

        let bar_w = width_of(&specs).min(avail).max(p(240.0, dpi));
        let bar = rc(
            (win.right - bar_w) / 2,
            bar_top,
            (win.right - bar_w) / 2 + bar_w,
            bar_top + bar_h,
        );
        // 画面区：整个客户区，工具条半透明悬浮其上
        let canvas = rc(0, 0, win.right, win.bottom);

        let mut x = bar.left + pad;
        for (i, (label, id, danger, enabled)) in specs.iter().enumerate() {
            let tw = p(14.0, dpi) + btn_sz * (label.chars().count() as i32).max(2);
            let r = rc(x, bar.top + pad, x + tw, bar.top + pad + bh);
            btns.push(Btn {
                id: *id,
                rect: r,
                label: (*label).to_string(),
                primary: false,
                danger: *danger,
                enabled: *enabled,
            });
            helps.push(Help {
                rect: r,
                text: tips[i],
            });
            x += tw + p(4.0, dpi);
        }
        let bar_stats = (bar.left, bar.top);

        return L {
            header: RECT::default(),
            pill,
            pill_dot,
            pill_text,
            card1: RECT::default(),
            l1_label: (0, 0),
            code_pos: (0, 0),
            code_size: 0,
            code_max_w: 0,
            card2: RECT::default(),
            l2_label: (0, 0),
            input: RECT::default(),
            err_pos: (0, 0),
            err_max_w: 0,
            canvas,
            bar,
            bar_stats,
            status_bar: RECT::default(),
            status_text: (0, 0),
            btns,
            helps,
        };
    }

    // ---- 未连接：两卡片居中 ----
    let col_w = p(640.0, dpi).min(win.right - p(56.0, dpi)).max(p(360.0, dpi));
    let col_x = (win.right - col_w) / 2;

    let card1_h = p(176.0, dpi);
    let card2_h = p(124.0, dpi);
    let gap = p(22.0, dpi);
    let block_h = card1_h + gap + card2_h;

    // 垂直居中，但永远留出上下边距
    let top_min = header_h + p(24.0, dpi);
    let avail = (win.bottom - status_h - p(24.0, dpi)) - top_min;
    let top = if avail > block_h {
        top_min + (avail - block_h) / 2
    } else {
        top_min
    };

    let card1 = rc(col_x, top, col_x + col_w, top + card1_h);
    let card2 = rc(
        col_x,
        card1.bottom + gap,
        col_x + col_w,
        card1.bottom + gap + card2_h,
    );

    let inner = p(26.0, dpi);
    let l1_label = (card1.left + inner, card1.top + p(22.0, dpi));
    let code_pos = (card1.left + inner, card1.top + p(56.0, dpi));
    let code_max_w = col_w - inner * 2;

    let l2_label = (card2.left + inner, card2.top + p(20.0, dpi));
    let box_h = p(44.0, dpi);
    let btn_w = p(96.0, dpi);
    let row_y = card2.top + p(48.0, dpi);
    let input = rc(
        card2.left + inner,
        row_y,
        card2.right - inner - btn_w - p(10.0, dpi),
        row_y + box_h,
    );
    let connect_rect = rc(card2.right - inner - btn_w, row_y, card2.right - inner, row_y + box_h);

    let err_pos = (card2.left + inner, card2.bottom + p(10.0, dpi));
    let err_max_w = col_w;

    // 卡片 1 的按钮行
    let btn_h = p(38.0, dpi);
    let by = card1.bottom - p(22.0, dpi) - btn_h;
    let copy_w = p(92.0, dpi);
    let new_w = p(92.0, dpi);
    let copy_rect = rc(card1.left + inner, by, card1.left + inner + copy_w, by + btn_h);
    let new_rect = rc(
        copy_rect.right + p(10.0, dpi),
        by,
        copy_rect.right + p(10.0, dpi) + new_w,
        by + btn_h,
    );

    btns.push(Btn {
        id: ID_COPY,
        rect: copy_rect,
        label: "复制".into(),
        primary: true,
        danger: false,
        enabled: !s.host_code.is_empty(),
    });
    btns.push(Btn {
        id: ID_NEW,
        rect: new_rect,
        label: "换一个".into(),
        primary: false,
        danger: false,
        enabled: !s.host_code.is_empty(),
    });
    btns.push(Btn {
        id: ID_CONNECT,
        rect: connect_rect,
        label: "连接".into(),
        primary: true,
        danger: false,
        enabled: !s.input.trim().is_empty(),
    });

    helps.push(Help {
        // 紧跟标题文字末尾，与标题同基线，不漂在按钮上方
        rect: rc(
            card1.left + inner + p(82.0, dpi),
            card1.top + p(22.0, dpi),
            card1.left + inner + p(82.0, dpi) + p(16.0, dpi),
            card1.top + p(22.0, dpi) + p(16.0, dpi),
        ),
        text: help::CODE,
    });
    helps.push(Help {
        rect: rc(
            copy_rect.right + p(6.0, dpi),
            copy_rect.top + (btn_h - p(16.0, dpi)) / 2,
            copy_rect.right + p(6.0, dpi) + p(16.0, dpi),
            copy_rect.top + (btn_h - p(16.0, dpi)) / 2 + p(16.0, dpi),
        ),
        text: help::COPY,
    });
    helps.push(Help {
        rect: rc(
            input.right - p(30.0, dpi),
            input.top + p(13.0, dpi),
            input.right - p(30.0, dpi) + p(18.0, dpi),
            input.top + p(13.0, dpi) + p(18.0, dpi),
        ),
        text: help::INPUT,
    });
    helps.push(Help {
        rect: rc(
            l2_label.0 + p(66.0, dpi),
            l2_label.1,
            l2_label.0 + p(66.0, dpi) + p(16.0, dpi),
            l2_label.1 + p(16.0, dpi),
        ),
        text: help::CONNECT,
    });

    let status_text = (p(28.0, dpi), status_bar.top + p(9.0, dpi));

    L {
        header,
        pill,
        pill_dot,
        pill_text,
        card1,
        l1_label,
        code_pos,
        code_size: p(26.0, dpi),
        code_max_w,
        card2,
        l2_label,
        input,
        err_pos,
        err_max_w,
        canvas,
        bar: RECT::default(),
        bar_stats: (0, 0),
        status_bar,
        status_text,
        btns,
        helps,
    }
}

struct Snap {
    host_code: String,
    host_ready: bool,
    remote: bool,
    has_frame: bool,
    frame: Option<Arc<FrameInfo>>,
    input: String,
    editing: bool,
    quality: u32,
    fps: u32,
    kbps: u32,
    rtt: u32,
    remote_size: (u32, u32),
    monitors: usize,
    error: Option<String>,
    error_visible: bool,
    status: String,
    host_status: String,
    fullscreen: bool,
    // ---- v1.1：码率控制 ----
    /// 码率上限 kbps，0 = 不限
    bitrate_kbps: u32,
    /// 服务端实测帧率（对方编码侧真实产出）
    srv_fps: u32,
    /// 服务端实测码率
    srv_kbps: u32,
    /// 服务端是否正被限速
    limited: bool,
    /// 目标帧率（用户设定）
    target_fps: u32,
}

// ─────────────────────────── App ───────────────────────────

pub struct App {
    pub hwnd: HWND,
    pub state: Arc<Mutex<AppState>>,
    pub ev_tx: Sender<NetEvent>,
    mem_dc: HDC,
    mem_bmp: HBITMAP,
    old_bmp: HGDIOBJ,
    back_w: i32,
    back_h: i32,
    mouse: (i32, i32),
    /// 上一帧缓存的命中区，事件处理直接查它（避免事件里重算版面）
    hit_btns: Vec<(u32, RECT)>,
    hit_helps: Vec<(RECT, &'static str)>,
    /// 本次绘制实际落笔的说明角标位置，绘完回填到 hit_helps
    pending_helps: Vec<(RECT, &'static str)>,
    dpi: f32,
    pub dirty: bool,
    forwarded_keys: BTreeSet<u16>,
}

// 后台线程只发送窗口消息；App 和 GDI 状态仅由窗口线程访问。
use std::sync::atomic::{AtomicUsize, Ordering};
const WM_RCR_REDRAW: u32 = WM_APP + 1;
static REDRAW_HWND: AtomicUsize = AtomicUsize::new(0);
static mut APP_PTR: *mut App = std::ptr::null_mut();

fn app() -> Option<&'static mut App> {
    unsafe { APP_PTR.as_mut() }
}

pub fn post_redraw() {
    let hwnd = REDRAW_HWND.load(Ordering::Acquire);
    if hwnd != 0 {
        unsafe {
            let _ = PostMessageW(HWND(hwnd as *mut _), WM_RCR_REDRAW, WPARAM(0), LPARAM(0));
        }
    }
}

pub fn run(initial_code: String, token: String) -> Result<(), String> {
    unsafe {
        let hinst = match GetModuleHandleW(None) {
            Ok(h) => h,
            Err(e) => return Err(e.to_string()),
        };
        let class_name = w!("RCRemoteAppWnd");

        let wc = WNDCLASSW {
            style: CS_DBLCLKS | CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH::default(),
            lpszClassName: class_name,
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 {
            return Err(format!(
                "RegisterClassW 失败: {:?}",
                windows::Win32::Foundation::GetLastError()
            ));
        }

        let (ev_tx, ev_rx) = std::sync::mpsc::channel::<NetEvent>();
        let ev_tx2 = ev_tx.clone();
        let mut st = AppState::default();
        st.events = Some(ev_rx);
        if !initial_code.trim().is_empty() {
            st.connect_input = initial_code.clone();
        }
        let state = Arc::new(Mutex::new(st));

        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            w!("RCRemote"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            900,
            720,
            None,
            None,
            hinst,
            None,
        ) {
            Ok(h) => h,
            Err(e) => return Err(format!("CreateWindowExW 失败: {e}")),
        };

        // 深色窗口 + 圆角，避免系统画一圈浅色边
        let dark = 1i32;
        let _ = DwmSetWindowAttributeRaw(hwnd, 20, &dark as *const i32);
        let dark2 = 1u32;
        let _ = DwmSetWindowAttributeRaw(hwnd, 19, &dark2 as *const u32);

        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
        let dpi_now = windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd);
        let dpi = if dpi_now > 0 { dpi_now as f32 / 96.0 } else { 1.0 };

        let appb = Box::new(App {
            hwnd,
            state: state.clone(),
            ev_tx,
            mem_dc: HDC::default(),
            mem_bmp: HBITMAP::default(),
            old_bmp: HGDIOBJ::default(),
            back_w: 0,
            back_h: 0,
            mouse: (-1, -1),
            hit_btns: Vec::new(),
            hit_helps: Vec::new(),
            pending_helps: Vec::new(),
            dpi,
            dirty: true,
            forwarded_keys: BTreeSet::new(),
        });
        APP_PTR = Box::into_raw(appb);
        REDRAW_HWND.store(hwnd.0 as usize, Ordering::Release);

        crate::hostsvc::start(state.clone(), token);

        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = UpdateWindow(hwnd);
        let _ = SetTimer(hwnd, 1, 16, None);
        let _ = SetFocus(hwnd);

        if !initial_code.trim().is_empty() {
            crate::uiact::connect_with(&initial_code, ev_tx2, state.clone());
        }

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

unsafe fn DwmSetWindowAttributeRaw<T>(hwnd: HWND, attr: u32, val: *const T) -> Result<(), ()> {
    use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWINDOWATTRIBUTE};
    DwmSetWindowAttribute(
        hwnd,
        DWMWINDOWATTRIBUTE(attr as i32),
        val as *const _,
        std::mem::size_of::<T>() as u32,
    )
    .map_err(|_| ())
}

// ─────────────────────────── 窗口过程 ───────────────────────────

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_RCR_REDRAW => {
            if let Some(a) = app() { a.dirty = true; }
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_TIMER => {
            if let Some(a) = app() {
                if drain_events(a) {
                    a.dirty = true;
                }
                // 关键点：BeginPaint 只在"无效区"内绘制，不调用 InvalidateRect
                // 的话新画的内容会被整块裁掉，屏幕永远停在第一帧。
                // 这里只在状态变化时标脏，静止时不产生任何重绘开销。
                if a.dirty {
                    a.dirty = false;
                    let _ = InvalidateRect(a.hwnd, None, false);
                }
            }
            LRESULT(0)
        }
        WM_PAINT => {
            if let Some(a) = app() {
                paint(a);
            }
            LRESULT(0)
        }
        WM_SIZE => {
            if let Some(a) = app() {
                a.dirty = true;
                let _ = InvalidateRect(a.hwnd, None, false);
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_MOUSEMOVE => {
            if let Some(a) = app() {
                let (mx, my) = (lo16(lp.0 as u32), hi16(lp.0 as u32));
                if a.mouse != (mx, my) {
                    a.mouse = (mx, my);
                    a.dirty = true;
                    let _ = InvalidateRect(a.hwnd, None, false);
                }
                forward_move(a, mx, my);
            }
            LRESULT(0)
        }
        WM_SETCURSOR => {
            if let Some(a) = app() {
                let over_ui = hit_btn(a, a.mouse).is_some() || hit_help(a, a.mouse).is_some();
                let viewing = {
                    let st = a.state.lock().unwrap();
                    st.connected && st.frame.is_some()
                };
                unsafe {
                    // 看远端画面时隐藏本地指针：远端截图里本来就已经画了指针，
                    // 不隐藏会出现"双指针"错位。
                    let cur = if over_ui {
                        LoadCursorW(None, IDC_HAND).unwrap_or_default()
                    } else if viewing {
                        LoadCursorW(None, IDC_ARROW).map(|_| HCURSOR::default()).unwrap_or_default()
                    } else {
                        LoadCursorW(None, IDC_ARROW).unwrap_or_default()
                    };
                    SetCursor(cur);
                }
            }
            LRESULT(1)
        }
        WM_LBUTTONDOWN => {
            if let Some(a) = app() {
                let (mx, my) = (lo16(lp.0 as u32), hi16(lp.0 as u32));
                if let Some(id) = hit_btn(a, (mx, my)) {
                    action(a, id);
                } else if hit_help(a, (mx, my)).is_none() {
                    forward_click(a, mx, my);
                }
                a.dirty = true;
            }
            LRESULT(0)
        }
        WM_RBUTTONDOWN => {
            if let Some(a) = app() {
                let st = a.state.lock().unwrap();
                if st.connected {
                    if let Some(h) = &st.handle {
                        h.send_mouse_button(1, true);
                        h.send_mouse_button(1, false);
                    }
                }
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            if let Some(a) = app() {
                let st = a.state.lock().unwrap();
                if st.connected {
                    if let Some(h) = &st.handle {
                        h.send_wheel(((wp.0 as i32) >> 16) as i16);
                    }
                }
            }
            LRESULT(0)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            if let Some(a) = app() {
                on_key(a, wp.0 as u16);
            }
            LRESULT(0)
        }
        WM_KEYUP | WM_SYSKEYUP => {
            if let Some(a) = app() { release_key(a, wp.0 as u16); }
            LRESULT(0)
        }
        WM_KILLFOCUS => {
            if let Some(a) = app() { release_keys(a); }
            LRESULT(0)
        }
        WM_CHAR => {
            if let Some(a) = app() {
                on_char(a, wp.0 as u32);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            REDRAW_HWND.store(0, Ordering::Release);
            if let Some(a) = app() {
                release_keys(a);
                let st = a.state.lock().unwrap();
                if let Some(h) = &st.handle {
                    h.disconnect();
                }
                drop(st);
            }
            rcremote::util::request_shutdown();
            let _ = KillTimer(hwnd, 1);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

fn hit_btn(a: &App, pt: (i32, i32)) -> Option<u32> {
    a.hit_btns
        .iter()
        .find(|(_, r)| inside(r, pt))
        .map(|(id, _)| *id)
}

fn hit_help(a: &App, pt: (i32, i32)) -> Option<&'static str> {
    a.hit_helps
        .iter()
        .find(|(r, _)| inside(r, pt))
        .map(|(_, t)| *t)
}

fn bar_contains(a: &App, pt: (i32, i32)) -> bool {
    // 工具条区域整体吞掉鼠标，避免点到条上的空白就传到远端
    a.hit_btns.iter().any(|(_, r)| {
        let padded = rc(r.left - 6, r.top - 6, r.right + 6, r.bottom + 6);
        inside(&padded, pt)
    })
}

fn forward_move(a: &App, mx: i32, my: i32) {
    let st = a.state.lock().unwrap();
    if !st.connected || st.remote_size.0 == 0 {
        return;
    }
    if bar_contains(a, (mx, my)) {
        return;
    }
    let scale = st.last_scale;
    if scale <= 0.0 {
        return;
    }
    let rx = ((mx - st.last_off.0) as f32 / scale) as i32;
    let ry = ((my - st.last_off.1) as f32 / scale) as i32;
    if rx < 0 || ry < 0 || rx >= st.remote_size.0 as i32 || ry >= st.remote_size.1 as i32 {
        return;
    }
    if let Some(h) = &st.handle {
        h.send_mouse_move(rx, ry);
    }
}

fn forward_click(a: &App, mx: i32, my: i32) {
    let st = a.state.lock().unwrap();
    if !st.connected || st.remote_size.0 == 0 {
        return;
    }
    let scale = st.last_scale;
    if scale <= 0.0 {
        return;
    }
    let rx = ((mx - st.last_off.0) as f32 / scale) as i32;
    let ry = ((my - st.last_off.1) as f32 / scale) as i32;
    if rx < 0 || ry < 0 || rx >= st.remote_size.0 as i32 || ry >= st.remote_size.1 as i32 {
        return;
    }
    if let Some(h) = &st.handle {
        h.send_mouse_move(rx, ry);
        h.send_mouse_button(0, true);
        h.send_mouse_button(0, false);
    }
}

fn drain_events(a: &mut App) -> bool {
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
        return false;
    }
    if std::env::var("RCR_DEBUG").is_ok() {
        for e in &events {
            eprintln!("[ui] event: {}", ev_name(e));
        }
    }
    let mut st = a.state.lock().unwrap();
    let mut clip_out: Option<String> = None;
    for e in events {
        match e {
            NetEvent::Connecting(status) => {
                st.status = status;
            }
            NetEvent::Connected => {
                st.connected = true;
                st.status = "已连接".into();
                st.error = None;
                if let Some(h) = &st.handle {
                    h.set_quality(st.quality, st.target_fps, st.bitrate_kbps);
                }
            }
            NetEvent::ScreenInfo { w, h, monitors, .. } => {
                st.remote_size = (w, h);
                st.monitors = monitors;
            }
            NetEvent::Frame(f) => {
                st.frame = Some(f);
            }
            NetEvent::Disconnected(r) => {
                a.forwarded_keys.clear();
                st.connected = false;
                st.handle = None;
                st.status = format!("已断开 · {r}");
                st.frame = None;
            }
            NetEvent::ConnectionFailed(r) => {
                st.handle = None;
                st.status = r.clone();
                st.error = Some(r);
                st.error_until = std::time::Instant::now() + std::time::Duration::from_secs(8);
            }
            NetEvent::Error(r) => {
                st.status = r.clone();
                if !st.connected {
                    st.error = Some(r);
                    st.error_until = std::time::Instant::now() + std::time::Duration::from_secs(8);
                }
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
            NetEvent::ServerStat {
                fps,
                kbps,
                limited,
                dropped: _,
            } => {
                st.srv_fps = fps;
                st.srv_kbps = kbps;
                st.limited = limited;
            }
            _ => {}
        }
    }
    drop(st);
    if let Some(t) = clip_out {
        crate::clipboard::set_text(&t);
    }
    true
}

/// 调试用：把事件泵的当前状态写进日志（连接异常时唯一能看见的线索）
fn log_pump(connected: bool, has_frame: bool, n: usize) {
    rcremote::util::log(
        2,
        format_args!("事件泵: {} 条, connected={connected}, frame={has_frame}", n),
    );
}

fn ev_name(e: &NetEvent) -> &'static str {
    match e {
        NetEvent::Connected => "Connected",
        NetEvent::Connecting(_) => "Connecting",
        NetEvent::ConnectionFailed(_) => "ConnectionFailed",
        NetEvent::ScreenInfo { .. } => "ScreenInfo",
        NetEvent::Frame(_) => "Frame",
        NetEvent::Disconnected(_) => "Disconnected",
        NetEvent::Error(_) => "Error",
        NetEvent::Clipboard(_) => "Clipboard",
        NetEvent::Stat { .. } => "Stat",
        NetEvent::ServerStat { .. } => "ServerStat",
        NetEvent::FileProgress { .. } => "FileProgress",
        NetEvent::FileDone(_) => "FileDone",
    }
}

fn release_key(a: &mut App, vk: u16) {
    if a.forwarded_keys.remove(&vk) {
        if let Some(h) = &a.state.lock().unwrap().handle {
            h.send_key(vk, false);
        }
    }
}

fn release_keys(a: &mut App) {
    let st = a.state.lock().unwrap();
    for vk in std::mem::take(&mut a.forwarded_keys) {
        if let Some(h) = &st.handle {
            h.send_key(vk, false);
        }
    }
}

fn on_key(a: &mut App, vk: u16) {
    let mut st = a.state.lock().unwrap();
    if st.editing && !st.connected {
        match vk {
            0x1B => st.connect_input.clear(),
            0x56 if unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0 => {
                if let Some(text) = crate::clipboard::get_text() {
                    st.connect_input = text.trim().chars().take(512).collect();
                }
            }
            0x08 => {
                st.connect_input.pop();
            }
            0x0D => {
                drop(st);
                action(a, ID_CONNECT);
                return;
            }
            _ => {}
        }
        drop(st);
        a.dirty = true;
        return;
    }
    match vk {
        0x1B => {
            if st.fullscreen {
                drop(st);
                toggle_fullscreen(a);
                return;
            }
        }
        0x72 => {
            drop(st);
            toggle_fullscreen(a);
            return;
        }
        0x73 => {
            st.quality = (st.quality + 6).min(100);
            if let Some(h) = &st.handle {
                h.set_quality(st.quality, st.target_fps, st.bitrate_kbps);
            }
        }
        0x74 => {
            st.quality = st.quality.saturating_sub(6).max(20);
            if let Some(h) = &st.handle {
                h.set_quality(st.quality, st.target_fps, st.bitrate_kbps);
            }
        }
        _ => {
            if st.connected {
                if let Some(h) = &st.handle {
                    h.send_key(vk, true);
                    a.forwarded_keys.insert(vk);
                }
            }
        }
    }
    drop(st);
    a.dirty = true;
}

fn on_char(a: &mut App, ch: u32) {
    let mut st = a.state.lock().unwrap();
    if st.editing && !st.connected {
        if ch == 0x09 || ch == 0x0D || ch == 0x1B || ch == 0x08 || ch < 0x20 {
            return;
        }
        if let Some(c) = char::from_u32(ch) {
            st.connect_input.push(c);
            st.editing = true;
        }
        drop(st);
        a.dirty = true;
        return;
    }
    // 已连接时按键用 keydown/keyup 转发，不能再重复转发本地 WM_CHAR。
}

/// 帧率档位：用固定档而不是 +5 递增，避免出现 35/45 这种非标准值。
/// 30 和 60 是两种刷新率的公约数，中间放 45 给弱机留一条退路。
fn next_fps(cur: u32, up: bool) -> u32 {
    const LADDER: [u32; 5] = [15, 24, 30, 45, 60];
    if up {
        LADDER
            .iter()
            .copied()
            .find(|v| *v > cur)
            .unwrap_or(60)
    } else {
        LADDER
            .iter()
            .copied()
            .rev()
            .find(|v| *v < cur)
            .unwrap_or(15)
    }
}

/// 码率档位：直接用预设表，0（不限）在表头
fn shift_bitrate(cur: u32, up: bool) -> u32 {
    use rcremote::rate::BITRATE_PRESETS_KBPS as P;
    if up {
        P.iter().copied().find(|v| *v > cur).unwrap_or(u32::MAX)
    } else {
        P.iter()
            .copied()
            .rev()
            .find(|v| *v < cur)
            .unwrap_or(P[0])
    }
}

fn action(a: &mut App, id: u32) {
    // 分流：会重入锁或需要脱离锁的动作先处理，其余在单次持锁内完成
    match id {
        ID_COPY => {
            let code = {
                let st = a.state.lock().unwrap();
                st.host_code.clone()
            };
            let copied = crate::clipboard::set_text(&code);
            let mut st = a.state.lock().unwrap();
            st.status = if copied { "连接码已复制" } else { "复制失败，请稍后重试" }.into();
            drop(st);
            a.dirty = true;
            return;
        }
        ID_NEW => {
            crate::hostsvc::regenerate(&a.state);
            a.dirty = true;
            return;
        }
        ID_CONNECT => {
            let code = {
                let st = a.state.lock().unwrap();
                if st.handle.is_some() {
                    return;
                }
                st.connect_input.trim().to_string()
            };
            if code.is_empty() {
                return;
            }
            {
                let mut st = a.state.lock().unwrap();
                st.error = None;
                st.status = "正在连接".into();
            }
            let tx = a.ev_tx.clone();
            crate::uiact::connect_with(&code, tx, a.state.clone());
            a.dirty = true;
            return;
        }
        ID_DISCONNECT => {
            release_keys(a);
        }
        ID_FULLSCREEN => {
            toggle_fullscreen(a);
            return;
        }
        _ => {}
    }

    let mut st = a.state.lock().unwrap();
    match id {
        ID_QUA_UP => {
            st.quality = (st.quality + 6).min(100);
            if let Some(h) = &st.handle {
                h.set_quality(st.quality, st.target_fps, st.bitrate_kbps);
            }
        }
        ID_QUA_DOWN => {
            st.quality = st.quality.saturating_sub(6).max(20);
            if let Some(h) = &st.handle {
                h.set_quality(st.quality, st.target_fps, st.bitrate_kbps);
            }
        }
        // ---- v1.1：帧率档位（30 / 60 为主，兼顾低配）----
        ID_FPS_UP => {
            st.target_fps = next_fps(st.target_fps, true);
            if let Some(h) = &st.handle {
                h.set_quality(st.quality, st.target_fps, st.bitrate_kbps);
            }
        }
        ID_FPS_DOWN => {
            st.target_fps = next_fps(st.target_fps, false);
            if let Some(h) = &st.handle {
                h.set_quality(st.quality, st.target_fps, st.bitrate_kbps);
            }
        }
        // ---- v1.1：码率档位 ----
        ID_BR_UP => {
            st.bitrate_kbps = shift_bitrate(st.bitrate_kbps, true);
            if let Some(h) = &st.handle {
                h.set_quality(st.quality, st.target_fps, st.bitrate_kbps);
            }
        }
        ID_BR_DOWN => {
            st.bitrate_kbps = shift_bitrate(st.bitrate_kbps, false);
            if let Some(h) = &st.handle {
                h.set_quality(st.quality, st.target_fps, st.bitrate_kbps);
            }
        }
        ID_MONITOR => {
            if let Some(h) = &st.handle {
                let cur = st.frame.as_ref().map(|f| f.monitor as usize).unwrap_or(0);
                let n = st.monitors.len().max(1);
                h.select_monitor(((cur + 1) % n) as u8);
            }
        }
        ID_CLIP => {
            if let (Some(h), Some(t)) = (&st.handle, crate::clipboard::get_text()) {
                h.send_clipboard(&t);
            }
        }
        ID_CAD => {
            if let Some(h) = &st.handle {
                h.ctrl_alt_del();
            }
        }
        ID_KEYFRAME => {
            if let Some(h) = &st.handle {
                h.request_keyframe();
            }
        }
        ID_DISCONNECT => {
            if let Some(h) = &st.handle {
                h.disconnect();
            }
            st.connected = false;
            st.frame = None;
            st.status = "正在断开".into();
        }
        _ => {}
    }
    drop(st);
    a.dirty = true;
}

fn toggle_fullscreen(a: &mut App) {
    unsafe {
        let mut st = a.state.lock().unwrap();
        if st.fullscreen {
            st.fullscreen = false;
            let (x, y, w, h) = st.saved_rect;
            drop(st);
            let _ = SetWindowLongW(a.hwnd, GWL_STYLE, (WS_OVERLAPPEDWINDOW | WS_VISIBLE).0 as i32);
            let _ = SetWindowPos(
                a.hwnd,
                HWND_TOP,
                x,
                y,
                w,
                h,
                SWP_NOZORDER | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
            );
        } else {
            let mut r = RECT::default();
            let _ = GetWindowRect(a.hwnd, &mut r);
            st.saved_rect = (r.left, r.top, r.right - r.left, r.bottom - r.top);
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
                HWND_TOP,
                mi.rcMonitor.left,
                mi.rcMonitor.top,
                mi.rcMonitor.right - mi.rcMonitor.left,
                mi.rcMonitor.bottom - mi.rcMonitor.top,
                SWP_NOZORDER | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
            );
        }
    }
    a.dirty = true;
}

// ─────────────────────────── 绘制 ───────────────────────────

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

fn snprintf_size(s: &str) -> String {
    let kb = s.parse::<u32>().unwrap_or(0);
    if kb >= 1024 {
        format!("{:.1} Mbps", kb as f32 / 1024.0)
    } else {
        format!("{kb} kbps")
    }
}

fn paint(a: &mut App) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(a.hwnd, &mut ps);
        let mut win = RECT::default();
        let _ = GetClientRect(a.hwnd, &mut win);
        if win.right <= 0 || win.bottom <= 0 {
            let _ = EndPaint(a.hwnd, &ps);
            return;
        }
        ensure_back(a, win.right, win.bottom);
        let mdc = a.mem_dc;
        fill(mdc, win, BG);

        let snap = {
            let st = a.state.lock().unwrap();
            Snap {
                host_code: st.host_code.clone(),
                host_ready: st.host_kind != HOST_KIND_IDLE,
                remote: st.connected,
                has_frame: st.frame.is_some(),
                frame: st.frame.clone(),
                input: st.connect_input.clone(),
                editing: st.editing,
                quality: st.quality,
                fps: st.fps,
                kbps: st.kbps,
                rtt: st.rtt,
                remote_size: st.remote_size,
                monitors: st.monitors.len(),
                error: st.error.clone(),
                error_visible: st.error.is_some() && std::time::Instant::now() <= st.error_until,
                status: st.status.clone(),
                host_status: st.host_status.clone(),
                fullscreen: st.fullscreen,
                bitrate_kbps: st.bitrate_kbps,
                srv_fps: st.srv_fps,
                srv_kbps: st.srv_kbps,
                limited: st.limited,
                target_fps: st.target_fps,
            }
        };

        let dpi = a.dpi;
        if std::env::var("RCR_DEBUG").is_ok() {
            eprintln!(
                "[ui] paint remote={} frame={} size={:?} status={:?}",
                snap.remote, snap.has_frame, snap.remote_size, snap.status
            );
        }
        let l = layout(win, &snap, dpi);

        // 命中区缓存（事件处理直接用）
        a.hit_btns = l.btns.iter().map(|b| (b.id, b.rect)).collect();
        a.hit_helps = l.helps.iter().map(|h| (h.rect, h.text)).collect();
        let hover_btn = hit_btn(a, a.mouse);

        if snap.remote && snap.has_frame {
            if let Some(f) = &snap.frame {
                if let Some((scale, off)) = draw_frame(mdc, l.canvas, f) {
                    let mut st = a.state.lock().unwrap();
                    st.last_scale = scale;
                    st.last_off = off;
                }
            }
            draw_toolbar(a, mdc, &l, &snap, dpi, hover_btn);
        } else {
            draw_header(a, mdc, win, &l, &snap, dpi, hover_btn);
            draw_cards(a, mdc, &l, &snap, dpi, hover_btn);
            draw_status(mdc, &l, &snap, dpi);
        }

        // ---- 悬停说明：永远最后画，浮在最上层 ----
        if let Some(t) = hit_help(a, a.mouse) {
            let anchor = (a.mouse.0 + 16, a.mouse.1 + 18);
            tooltip(mdc, t, anchor, win);
        }

        let _ = BitBlt(hdc, 0, 0, win.right, win.bottom, mdc, 0, 0, SRCCOPY);
        let _ = EndPaint(a.hwnd, &ps);
    }
}

fn draw_header(
    a: &App,
    mdc: HDC,
    win: RECT,
    l: &L,
    s: &Snap,
    dpi: f32,
    hover_btn: Option<u32>,
) {
    let _ = (hover_btn, a);
    fill(mdc, l.header, BG);
    text(
        mdc,
        "RCRemote",
        p(28.0, dpi),
        p(18.0, dpi),
        WHITE,
        p(20.0, dpi),
        true,
    );

    // 状态胶囊
    round_rect(mdc, l.pill, p(15.0, dpi), PANEL, Some(LINE));
    if s.host_ready {
        round_rect(mdc, l.pill_dot, p(7.0, dpi), YELLOW, None);
        text(
            mdc,
            "可以被连接",
            l.pill_text.0,
            l.pill_text.1,
            WHITE,
            p(13.0, dpi),
            false,
        );
    } else {
        round_rect(mdc, l.pill_dot, p(7.0, dpi), PANEL_HI, Some(LINE));
        text(
            mdc,
            "启动中",
            l.pill_text.0,
            l.pill_text.1,
            WHITE,
            p(13.0, dpi),
            false,
        );
    }

    // 胶囊的说明角标
    for h in l.helps.iter() {
        if h.text == help::PILL {
            let sz = h.rect.right - h.rect.left;
            help_badge(mdc, h.rect.left, h.rect.top, sz, hover_help_text(a, h.text));
        }
    }
    let _ = win;
}

/// 当前鼠标是否落在某个说明角标上
fn hover_help_text(a: &App, t: &'static str) -> bool {
    a.hit_helps
        .iter()
        .any(|(r, txt)| *txt == t && inside(r, a.mouse))
}

fn draw_cards(a: &App, mdc: HDC, l: &L, s: &Snap, dpi: f32, hover_btn: Option<u32>) {
    // ===== 卡片 1：本机连接码 =====
    round_rect(mdc, l.card1, p(14.0, dpi), PANEL, Some(LINE));
    text(
        mdc,
        "本机连接码",
        l.l1_label.0,
        l.l1_label.1,
        WHITE,
        p(15.0, dpi),
        true,
    );

    // 说明角标紧跟标题
    if let Some(h) = l.helps.iter().find(|h| h.text == help::CODE) {
        let sz = h.rect.right - h.rect.left;
        help_badge(mdc, h.rect.left, h.rect.top, sz, hover_help_text(a, h.text));
    }

    if s.host_code.is_empty() {
        text(
            mdc,
            "正在生成…",
            l.code_pos.0,
            l.code_pos.1,
            WHITE,
            p(20.0, dpi),
            false,
        );
    } else {
        let mut size = l.code_size;
        while size > p(14.0, dpi) && measure(mdc, &s.host_code, size, true) > l.code_max_w {
            size -= 1;
        }
        text_limit(
            mdc,
            &s.host_code,
            l.code_pos.0,
            l.code_pos.1,
            YELLOW,
            size,
            true,
            l.code_max_w,
        );
    }

    // ===== 卡片 2：连接对方 =====
    round_rect(mdc, l.card2, p(14.0, dpi), PANEL, Some(LINE));
    text(
        mdc,
        "连接对方",
        l.l2_label.0,
        l.l2_label.1,
        WHITE,
        p(15.0, dpi),
        true,
    );

    // 输入框
    let focused = s.editing && s.input.is_empty();
    round_rect(
        mdc,
        l.input,
        p(10.0, dpi),
        if focused { PANEL_HI } else { BLACK },
        Some(if focused { YELLOW } else { LINE }),
    );
    let shown = if s.input.is_empty() {
        "粘贴对方的连接码".to_string()
    } else {
        s.input.clone()
    };
    let color = if s.input.is_empty() { YELLOW_DEEP } else { WHITE };
    text_limit(
        mdc,
        &shown,
        l.input.left + p(14.0, dpi),
        l.input.top + p(12.0, dpi),
        color,
        p(15.0, dpi),
        false,
        l.input.right - l.input.left - p(50.0, dpi),
    );

    // 输入框内侧问号
    if let Some(h) = l.helps.iter().find(|h| h.text == help::INPUT) {
        help_badge(
            mdc,
            h.rect.left,
            h.rect.top,
            h.rect.right - h.rect.left,
            inside(&h.rect, a.mouse),
        );
    }

    // 错误行（只在出错时出现）
    if s.error_visible {
        if let Some(e) = &s.error {
            text_limit(
                mdc,
                e,
                l.err_pos.0,
                l.err_pos.1,
                DANGER,
                p(13.0, dpi),
                false,
                l.err_max_w,
            );
        }
    }

    // 按钮越晚画越在上层
    for b in &l.btns {
        let hovered = hover_btn == Some(b.id);
        draw_button(mdc, b, hovered, dpi);
    }

    // 复制 / 连接 的说明角标
    for h in l.helps.iter() {
        if h.text == help::COPY || h.text == help::CONNECT {
            let sz = h.rect.right - h.rect.left;
            help_badge(mdc, h.rect.left, h.rect.top, sz, hover_help_text(a, h.text));
        }
    }
}

fn draw_button(mdc: HDC, b: &Btn, hovered: bool, dpi: f32) {
    let radius = p(9.0, dpi);
    let size = p(14.0, dpi);
    if !b.enabled {
        round_rect(mdc, b.rect, radius, PANEL, Some(LINE));
        center_text(mdc, &b.label, b.rect, YELLOW_DEEP, size, false);
        return;
    }
    if b.danger {
        let (bg, fg, bd) = if hovered {
            (DANGER, WHITE, None)
        } else {
            (PANEL, DANGER, Some(DANGER))
        };
        round_rect(mdc, b.rect, radius, bg, bd);
        center_text(mdc, &b.label, b.rect, fg, size, true);
    } else if b.primary {
        let bg = if hovered { YELLOW } else { YELLOW_DEEP };
        round_rect(mdc, b.rect, radius, bg, None);
        center_text(mdc, &b.label, b.rect, BLACK, size, true);
    } else if hovered {
        round_rect(mdc, b.rect, radius, PANEL_HI, Some(YELLOW));
        center_text(mdc, &b.label, b.rect, YELLOW, size, false);
    } else {
        round_rect(mdc, b.rect, radius, PANEL_HI, Some(LINE));
        center_text(mdc, &b.label, b.rect, WHITE, size, false);
    }
}

fn draw_toolbar(a: &App, mdc: HDC, l: &L, s: &Snap, dpi: f32, hover_btn: Option<u32>) {
    // 工具条压在画面上，用近黑底 + 描边保证在任何画面内容上都读得清
    round_rect(mdc, l.bar, p(11.0, dpi), PANEL, Some(LINE));
    for b in &l.btns {
        draw_button(mdc, b, hover_btn == Some(b.id), dpi);
    }

    // 右侧运行指标：分辨率 · 实际帧率（目标）· 码率（上限）· RTT
    //
    // 显示「实测/目标」而不是只显示实测，是为了让用户一眼判断瓶颈：
    //   实测≈目标 → 跑满，画质合适
    //   实测<<目标 → 要么采集跟不上，要么被码率卡住（后面会标"限速"）
    let br = if s.bitrate_kbps == 0 {
        "不限".to_string()
    } else {
        snprintf_size(&s.bitrate_kbps.to_string())
    };
    let info = format!(
        "{}×{}   {}/{}fps   {} / {}   {}ms",
        s.remote_size.0,
        s.remote_size.1,
        s.fps,
        s.target_fps,
        snprintf_size(&s.kbps.to_string()),
        br,
        s.rtt
    );
    let fs = p(12.0, dpi);
    let iw = measure(mdc, &info, fs, false);
    let ix = l.bar.right - p(14.0, dpi) - iw;
    let after_btns = l.btns.last().map(|b| b.rect.right).unwrap_or(l.bar.left) + p(10.0, dpi);
    if ix > after_btns {
        text(mdc, &info, ix, l.bar.top + p(13.0, dpi), WHITE, fs, false);
    }

    // 限速标记：只在真被卡住时出现，黄底黑字，位置在指标左侧
    if s.limited {
        let label = "限速";
        let lw = measure(mdc, label, fs, true) + p(12.0, dpi);
        let lx = if ix > after_btns {
            ix - p(8.0, dpi) - lw
        } else {
            l.bar.right - p(14.0, dpi) - lw
        };
        if lx > after_btns {
            let r = rc(lx, l.bar.top + p(10.0, dpi), lx + lw, l.bar.top + p(10.0, dpi) + p(20.0, dpi));
            round_rect(mdc, r, p(5.0, dpi), YELLOW, None);
            center_text(mdc, label, r, BLACK, fs, true);
        }
    }
    let _ = a;
}

fn draw_status(mdc: HDC, l: &L, s: &Snap, dpi: f32) {
    let txt = if !s.status.is_empty() {
        s.status.clone()
    } else {
        s.host_status.clone()
    };
    if txt.is_empty() {
        return;
    }
    text(
        mdc,
        &txt,
        l.status_text.0,
        l.status_text.1,
        WHITE,
        p(12.0, dpi),
        false,
    );
}

fn draw_frame(mdc: HDC, area: RECT, f: &Arc<FrameInfo>) -> Option<(f32, (i32, i32))> {
    let cw = area.right - area.left;
    let ch = area.bottom - area.top;
    if cw <= 0 || ch <= 0 || f.width == 0 || f.height == 0 {
        return None;
    }
    let sw = cw as f32 / f.width as f32;
    let sh = ch as f32 / f.height as f32;
    let scale = sw.min(sh);
    let dw = (f.width as f32 * scale) as i32;
    let dh = (f.height as f32 * scale) as i32;
    let off = (area.left + (cw - dw) / 2, area.top + (ch - dh) / 2);
    unsafe {
        blit_bgra(
            mdc,
            f.data.as_slice(),
            f.width as i32,
            f.height as i32,
            f.stride,
            off.0,
            off.1,
            dw,
            dh,
        );
    }
    Some((scale, off))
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

fn lo16(v: u32) -> i32 {
    (v & 0xFFFF) as i16 as i32
}
fn hi16(v: u32) -> i32 {
    ((v >> 16) & 0xFFFF) as i16 as i32
}
