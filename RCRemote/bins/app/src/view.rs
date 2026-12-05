//! Layout and drawing for the Windows home screen, settings and remote console.

use crate::motion::{progress, MotionFrame};
use crate::preferences::Startup;
use crate::theme::*;
use crate::ui::AppState;
use crate::updater::UpdateStatus;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Gdi::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Copy,
    Renew,
    Connect,
    CancelConnect,
    Devices,
    Settings,
    Back,
    ToggleStartup,
    ToggleAutoUpdate,
    CheckUpdate,
    InstallUpdate,
    ToggleRelay,
    CloseBehavior,
    RelayPage,
    RelayHelp,
    NodeToggle,
    CopyInvitation,
    RegistrationToggle,
    CopyRelayCode,
    RelayConnect,
    Fullscreen,
    Monitor,
    Refresh,
    Picture,
    Operations,
    Files,
    SendFiles,
    CancelFiles,
    ReceivedFolder,
    SharedFolder,
    RefreshFiles,
    ViewOnly,
    TrueColor,
    LockAfterDisconnect,
    QualityUp,
    QualityDown,
    ClipboardSync,
    Audio,
    Disconnect,
}

pub struct Button {
    pub action: Action,
    pub rect: RECT,
    label: &'static str,
    primary: bool,
    pub enabled: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Home,
    Settings,
    Relay,
    Remote,
}

pub struct Layout {
    pub window: RECT,
    pub canvas: RECT,
    pub input: RECT,
    pub buttons: Vec<Button>,
    pub dpi: u32,
    pub page: Page,
    pub header: RECT,
    host: RECT,
    guest: RECT,
    settings_rows: [RECT; 5],
    relay_rows: [RECT; 3],
    pub relay_inputs: [RECT; 4],
    pub footer: RECT,
}

pub fn scale(n: i32, dpi: u32) -> i32 {
    (n * dpi as i32 + 48) / 96
}

impl Layout {
    pub fn new(window: RECT, dpi: u32, state: &AppState) -> Self {
        use Action::*;
        let p = |n| scale(n, dpi);
        let (w, h) = (window.right, window.bottom);
        let page = if state.connected {
            Page::Remote
        } else if state.settings_open {
            Page::Settings
        } else if state.relay.enabled && state.relay.page_open {
            Page::Relay
        } else {
            Page::Home
        };
        let mut buttons = Vec::new();
        let mut add = |action, rect, label, primary, enabled| {
            buttons.push(Button {
                action,
                rect,
                label,
                primary,
                enabled,
            });
        };
        let pad = p(32);
        let mut header = rc(0, 0, w, p(112));
        let mut footer = rc(0, h - p(44), w, h);
        let mut canvas = RECT::default();
        let mut input = RECT::default();
        let mut host = RECT::default();
        let mut guest = RECT::default();
        let mut settings_rows = [RECT::default(); 5];
        let mut relay_rows = [RECT::default(); 3];
        let mut relay_inputs = [RECT::default(); 4];

        if page == Page::Remote {
            let mut x = p(20);
            let options = [
                (
                    Fullscreen,
                    if state.fullscreen {
                        "退出全屏"
                    } else {
                        "全屏"
                    },
                    92,
                    false,
                    true,
                ),
                (Monitor, "屏幕 ▾", 88, false, state.monitors > 0),
                (Picture, "画面 ▾", 88, false, true),
                (Operations, "操作 ▾", 88, false, true),
                (Files, "文件 ▾", 88, false, true),
            ];
            for (action, label, width, primary, enabled) in options {
                let rect = rc(x, p(12), x + p(width), p(46));
                add(action, rect, label, primary, enabled);
                x = rect.right + p(6);
            }
            add(
                Disconnect,
                rc(w - p(110), p(12), w - p(20), p(46)),
                "断开",
                true,
                true,
            );
            header.bottom = p(58);
            footer.top = h - p(56);
            canvas = rc(0, header.bottom, w, footer.top);
        } else if page == Page::Settings {
            header.bottom = p(92);
            let width = (w - pad * 2).min(p(960));
            let left = (w - width) / 2;
            let right = left + width;
            settings_rows = [
                rc(left, p(108), right, p(182)),
                rc(left, p(190), right, p(264)),
                rc(left, p(264), right, p(338)),
                rc(left, p(346), right, p(420)),
                rc(left, p(428), right, p(502)),
            ];
            let control = |row: RECT| {
                let y = (row.top + row.bottom - p(38)) / 2;
                rc(right - p(172), y, right - p(20), y + p(38))
            };
            add(
                Back,
                rc(w - p(152), p(27), w - pad, p(65)),
                "返回首页",
                false,
                true,
            );
            add(
                ToggleStartup,
                control(settings_rows[0]),
                match state.startup {
                    Startup::Off => "开启",
                    Startup::ThisCopy => "关闭",
                    Startup::OtherCopy => "使用当前版本",
                },
                false,
                true,
            );
            add(
                ToggleAutoUpdate,
                control(settings_rows[1]),
                if state.auto_update {
                    "关闭"
                } else {
                    "开启"
                },
                false,
                !matches!(state.update_status, UpdateStatus::Unsupported),
            );
            add(
                CloseBehavior,
                control(settings_rows[4]),
                "更改",
                false,
                true,
            );
            add(
                ToggleRelay,
                control(settings_rows[3]),
                if state.relay.enabled {
                    "关闭"
                } else {
                    "开启"
                },
                false,
                true,
            );
            if matches!(state.update_status, UpdateStatus::Ready(_)) {
                add(
                    InstallUpdate,
                    control(settings_rows[2]),
                    "安装并重启",
                    true,
                    true,
                );
            } else {
                add(
                    CheckUpdate,
                    control(settings_rows[2]),
                    "检查更新",
                    true,
                    state.update_status.can_check(),
                );
            }
        } else if page == Page::Relay {
            header.bottom = p(92);
            let width = (w - pad * 2).min(p(960));
            let left = (w - width) / 2;
            let right = left + width;
            relay_rows = [108, 232, 356].map(|y| rc(left, p(y), right, p(y + 112)));
            add(
                Back,
                rc(w - p(152), p(27), w - pad, p(65)),
                "返回首页",
                false,
                true,
            );
            add(
                RelayHelp,
                rc(w - p(282), p(27), w - p(162), p(65)),
                "公网接入帮助",
                false,
                true,
            );
            let l = left + p(18);
            let r = right - p(18);
            let field = |row: RECT, x, end| rc(x, row.top + p(52), end, row.top + p(92));
            relay_inputs = [
                field(relay_rows[0], l, l + p(112)),
                field(relay_rows[0], l + p(122), r - p(252)),
                field(relay_rows[1], l, r - p(252)),
                field(relay_rows[2], l, r - p(128)),
            ];
            let node_running = state.relay.node.is_some();
            add(
                NodeToggle,
                field(relay_rows[0], r - p(242), r - p(124)),
                if node_running {
                    "停止节点"
                } else {
                    "启动节点"
                },
                false,
                true,
            );
            add(
                CopyInvitation,
                field(relay_rows[0], r - p(118), r),
                "复制接入信息",
                false,
                node_running,
            );
            let registration = state.relay.registration.as_ref();
            add(
                RegistrationToggle,
                field(relay_rows[1], r - p(242), r - p(124)),
                if registration.is_some() {
                    "停止上线"
                } else {
                    "被控端上线"
                },
                false,
                true,
            );
            add(
                CopyRelayCode,
                field(relay_rows[1], r - p(118), r),
                match registration.and_then(|host| host.copy_result) {
                    Some(true) => "已复制",
                    Some(false) => "复制失败 · 重试",
                    None => "复制连接码",
                },
                false,
                registration.and_then(|host| host.code()).is_some(),
            );
            let connecting = state.handle.is_some();
            add(
                if connecting {
                    CancelConnect
                } else {
                    RelayConnect
                },
                field(relay_rows[2], r - p(118), r),
                if connecting {
                    "取消连接"
                } else {
                    "连接远端"
                },
                true,
                true,
            );
        } else {
            let width = (w - pad * 2).min(p(1180));
            let left = (w - width) / 2;
            let gap = p(20);
            let split = left + (width - gap) * 44 / 100;
            let top = p(144) + ((h - p(540)) / 5).max(0);
            let bottom = (footer.top - p(50)).min(top + p(318));
            host = rc(left, top, split, bottom);
            guest = rc(split + gap, top, left + width, bottom);
            let baseline = bottom - p(68);
            let l = host.left + p(22);
            let r = guest.left + p(22);
            let host_ready = !state.host_code.is_empty();
            add(
                Copy,
                rc(l, baseline, l + p(124), baseline + p(42)),
                "复制连接码",
                false,
                host_ready,
            );
            add(
                Renew,
                rc(l + p(132), baseline, l + p(218), baseline + p(42)),
                "换新码",
                false,
                host_ready,
            );
            input = rc(r, top + p(158), guest.right - p(22), top + p(199));
            let connecting = state.handle.is_some();
            add(
                if connecting { CancelConnect } else { Connect },
                rc(r, baseline, r + p(144), baseline + p(42)),
                if connecting {
                    "取消连接"
                } else {
                    "连接远端"
                },
                true,
                true,
            );
            add(
                Devices,
                rc(r + p(152), baseline, r + p(264), baseline + p(42)),
                "设备 ▾",
                false,
                state.handle.is_none(),
            );
            if state.relay.enabled {
                add(
                    RelayPage,
                    rc(w - p(312), p(37), w - p(180), p(73)),
                    "中继",
                    false,
                    true,
                );
            }
            add(
                Settings,
                rc(w - p(168), p(37), w - pad, p(73)),
                if matches!(state.update_status, UpdateStatus::Ready(_)) {
                    "设置 · 有更新"
                } else {
                    "设置"
                },
                false,
                true,
            );
        }

        Self {
            window,
            header,
            host,
            guest,
            settings_rows,
            relay_rows,
            relay_inputs,
            canvas,
            input,
            buttons,
            footer,
            dpi,
            page,
        }
    }

    pub fn home(&self) -> bool {
        self.page == Page::Home
    }

    pub fn settings(&self) -> bool {
        self.page == Page::Settings
    }

    pub fn relay(&self) -> bool {
        self.page == Page::Relay
    }

    pub fn remote(&self) -> bool {
        self.page == Page::Remote
    }

    pub fn hit(&self, point: (i32, i32)) -> Option<Action> {
        self.buttons
            .iter()
            .find(|b| {
                if !b.enabled || !inside(b.rect, point) {
                    return false;
                }
                let cut = scale(8, self.dpi);
                point.0 < b.rect.right - cut
                    || point.1 - b.rect.top >= point.0 - (b.rect.right - cut)
            })
            .map(|b| b.action)
    }
}

pub fn chrome(
    dc: HDC,
    layout: &Layout,
    state: &AppState,
    hover: Option<Action>,
    motion: MotionFrame,
) {
    let p = |n| scale(n, layout.dpi);
    let line =
        |r, label: &str, color, size, face| type_line(dc, r, label, color, p(size), face, DT_LEFT);
    let w = layout.window.right;
    let h = layout.window.bottom;
    let t = motion.scene_ms;
    fill(dc, layout.header, INK);
    if layout.remote() {
        let footer = layout.footer;
        fill(dc, footer, PAPER);
        fill(dc, rc(0, footer.top, w, footer.top + 1), INK);
        let br = rcremote::rate::preset_label(state.bitrate_kbps);
        let resolution = if state.remote_size.0 > 0 {
            format!("{} × {}", state.remote_size.0, state.remote_size.1)
        } else {
            "等待画面".into()
        };
        let rtt = state.rtt.map_or("—".into(), |rtt| format!("{rtt} ms"));
        let bitrate = if state.kbps >= 1000 {
            format!("{:.1} Mbps", state.kbps as f64 / 1000.0)
        } else {
            format!("{} kbps", state.kbps)
        };
        let limit = if state.limited {
            "  /  码率受限"
        } else {
            ""
        };
        let data = format!(
            "{}  /  {resolution}  /  接收 {} FPS  /  {bitrate}  /  RTT {rtt}{limit}",
            state.route.label(),
            state.fps
        );
        let color = if state.actual_true_color {
            "真彩"
        } else {
            "标准色彩"
        };
        let operation = if state.view_only {
            "仅观看"
        } else if state.clipboard_sync {
            "剪贴板同步"
        } else {
            "剪贴板关闭"
        };
        let screen = if state.monitor == rcremote::proto::ALL_MONITORS {
            "全部屏幕".into()
        } else {
            format!(
                "屏幕 {}/{}",
                state.monitor as usize + 1,
                state.monitors.max(1)
            )
        };
        let tuning = format!(
            "{screen}  /  {color}  /  目标 {} FPS  /  {br}  /  {operation}",
            state.target_fps
        );
        let details = if state.status.is_empty() {
            &tuning
        } else {
            &state.status
        };
        let fields = rc(p(20), footer.top + p(3), w - p(20), h - p(2));
        let details_bounds = rc(fields.left, fields.top + p(26), fields.right, fields.bottom);
        reveal(dc, fields, progress(t, 76, 250), p(18), || {
            line(
                rc(fields.left, fields.top, fields.right, fields.top + p(25)),
                &data,
                INK,
                16,
                Face::Bold,
            );
            line(details_bounds, details, INK, 15, Face::Body);
        });
        for (i, b) in layout.buttons.iter().enumerate() {
            let delay = (i as u64 % 7) * 38;
            reveal(dc, b.rect, progress(t, delay, 220), p(13), || {
                draw_button(dc, b, true, hover, motion, layout.dpi);
            });
        }
        sweep(
            dc,
            rc(0, layout.header.bottom - p(3), w, layout.header.bottom),
            progress(t, 0, 310),
            p(140),
            ACCENT,
        );
        return;
    }

    fill(dc, rc(0, layout.header.bottom, w, h), PAPER);
    if layout.settings() {
        draw_settings(dc, layout, state, hover, motion);
        return;
    }
    if layout.relay() {
        draw_relay(dc, layout, state, hover, motion);
        return;
    }

    let title = rc(p(32), p(12), (w - p(316)).min(p(405)), p(106));
    let title_motion = progress(t, 0, 245);
    reveal(dc, title, title_motion, p(32), || {
        line(
            rc(title.left, p(20), title.right, p(80)),
            "RCREMOTE",
            WHITE,
            50,
            Face::Display,
        );
        line(
            rc(title.left + p(2), p(77), title.right, p(104)),
            "// 远程桌面",
            WHITE,
            17,
            Face::Bold,
        );
    });
    sweep(
        dc,
        rc(title.left, p(15), title.right, p(21)),
        title_motion,
        p(75),
        ACCENT,
    );

    let (status_label, background) = if state.host_code.is_empty() {
        ("被控服务", WHITE)
    } else {
        ("本机可连接", ACCENT)
    };
    let badge = rc(w - p(312), p(37), w - p(180), p(73));
    if !state.relay.enabled {
        reveal(dc, badge, progress(t, 76, 245), p(22), || {
            fill(dc, badge, background);
            type_line(dc, badge, status_label, INK, p(16), Face::Bold, DT_CENTER);
        });
    }
    for button in layout
        .buttons
        .iter()
        .filter(|b| matches!(b.action, Action::Settings | Action::RelayPage))
    {
        reveal(dc, button.rect, progress(t, 76, 245), p(22), || {
            draw_button(dc, button, true, hover, motion, layout.dpi);
        });
    }

    let local = layout.host;
    let remote = layout.guest;
    let local_open = progress(t, 38, 280);
    let remote_open = progress(t, 76, 270);
    let body_top = local.top;
    let l = local.left + p(22);
    let r = remote.left + p(22);
    reveal(dc, local, local_open, p(30), || {
        fill(dc, local, DECK);
        hatch(
            dc,
            rc(local.right - p(86), body_top, local.right, body_top + p(18)),
            RULE,
            DECK,
        );
        line(
            rc(l, body_top + p(22), local.right - p(16), body_top + p(49)),
            "//  THIS DEVICE",
            WHITE,
            16,
            Face::Label,
        );
        line(
            rc(l, body_top + p(47), local.right - p(16), body_top + p(98)),
            "允许控制本机",
            WHITE,
            32,
            Face::Bold,
        );
        fill(
            dc,
            rc(l, body_top + p(115), local.right - p(22), body_top + p(116)),
            WHITE,
        );
        line(
            rc(l, body_top + p(128), local.right - p(16), body_top + p(154)),
            "本机连接码",
            WHITE,
            16,
            Face::Bold,
        );
        let code = if state.host_code.is_empty() {
            "—".into()
        } else {
            let tail: String = state
                .host_code
                .chars()
                .rev()
                .take(4)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            format!("••••  ••••  {tail}")
        };
        line(
            rc(l, body_top + p(153), local.right - p(16), body_top + p(204)),
            &code,
            WHITE,
            27,
            Face::Mono,
        );
        for b in layout
            .buttons
            .iter()
            .filter(|b| matches!(b.action, Action::Copy | Action::Renew))
        {
            draw_button(dc, b, true, hover, motion, layout.dpi);
        }
    });
    reveal(dc, remote, remote_open, p(30), || {
        fill(dc, remote, WHITE);
        fill(
            dc,
            rc(remote.left, body_top, remote.right, body_top + 1),
            INK,
        );
        line(
            rc(r, body_top + p(22), remote.right - p(16), body_top + p(49)),
            "//  REMOTE ACCESS",
            INK,
            16,
            Face::Label,
        );
        line(
            rc(r, body_top + p(47), remote.right - p(16), body_top + p(98)),
            "连接远端设备",
            INK,
            32,
            Face::Bold,
        );
        fill(
            dc,
            rc(
                r,
                body_top + p(115),
                remote.right - p(22),
                body_top + p(116),
            ),
            INK,
        );
        line(
            rc(
                r,
                body_top + p(128),
                remote.right - p(16),
                body_top + p(154),
            ),
            "连接码或地址与令牌",
            INK,
            16,
            Face::Bold,
        );
        let input = layout.input;
        fill(
            dc,
            rc(
                input.left - 1,
                input.top - 1,
                input.right + 1,
                input.bottom + 1,
            ),
            INK,
        );
        fill(dc, input, WHITE);
        for b in layout.buttons.iter().filter(|b| {
            matches!(
                b.action,
                Action::Connect | Action::CancelConnect | Action::Devices
            )
        }) {
            draw_button(dc, b, false, hover, motion, layout.dpi);
        }
    });
    let edge_h = p(5);
    sweep(
        dc,
        rc(local.left, local.top, local.right, local.top + edge_h),
        local_open,
        p(130),
        ACCENT,
    );
    sweep(
        dc,
        rc(remote.left, remote.top, remote.right, remote.top + edge_h),
        remote_open,
        p(130),
        ACCENT,
    );
    if !state.status.is_empty() {
        let y = local.bottom + p(9);
        let strip = rc(local.left, y, remote.right, y + p(32));
        let open = progress(motion.status_ms, 0, 270);
        reveal(dc, strip, open, p(20), || {
            fill(dc, strip, INK);
            fill(
                dc,
                rc(strip.left, strip.top, strip.left + p(7), strip.bottom),
                ACCENT,
            );
            line(
                rc(
                    strip.left + p(16),
                    strip.top,
                    strip.right - p(12),
                    strip.bottom,
                ),
                &state.status,
                WHITE,
                16,
                Face::Bold,
            );
        });
        if state.handle.is_some() && motion.animated {
            let phase = (motion.status_ms % 920) as f32 / 920.0;
            sweep(
                dc,
                rc(strip.left, strip.bottom - p(4), strip.right, strip.bottom),
                phase,
                p(125),
                ACCENT,
            );
        } else {
            sweep(
                dc,
                rc(strip.left, strip.top, strip.right, strip.top + p(3)),
                open,
                p(60),
                ACCENT,
            );
        }
    }
    fill(dc, rc(0, layout.footer.top, w, layout.footer.top + 1), INK);
    let footer = rc(p(32), layout.footer.top, w - p(32), h);
    reveal(dc, footer, progress(t, 152, 310), p(16), || {
        line(
            rc(
                footer.left,
                footer.top,
                footer.right - p(112),
                footer.bottom,
            ),
            &state.host_status,
            INK,
            16,
            Face::Bold,
        );
        type_line(
            dc,
            footer,
            &format!("V{}", rcremote::VERSION_STR),
            INK,
            p(16),
            Face::Mono,
            DT_RIGHT,
        );
    });
}

fn draw_relay(
    dc: HDC,
    layout: &Layout,
    state: &AppState,
    hover: Option<Action>,
    motion: MotionFrame,
) {
    let p = |n| scale(n, layout.dpi);
    let title = rc(p(32), p(20), layout.window.right - p(292), p(72));
    type_line(dc, title, "中继", WHITE, p(36), Face::Bold, DT_LEFT);
    let host_status = if !state.relay.registration_notice.is_empty() {
        state.relay.registration_notice.clone()
    } else if let Some(host) = &state.relay.registration {
        host.status()
    } else {
        String::new()
    };
    for (row, (title, status)) in layout.relay_rows.iter().zip([
        ("中继节点", state.relay.node_status.as_str()),
        ("本机作为被控端", host_status.as_str()),
        ("连接远端设备", state.status.as_str()),
    ]) {
        fill(dc, *row, DECK);
        let left = row.left + p(18);
        let top = row.top + p(10);
        type_line(
            dc,
            rc(left, top, left + p(154), top + p(32)),
            title,
            WHITE,
            p(18),
            Face::Bold,
            DT_LEFT,
        );
        type_line(
            dc,
            rc(left + p(154), top, row.right - p(18), top + p(32)),
            status,
            WHITE,
            p(15),
            Face::Body,
            DT_LEFT,
        );
    }
    for input in layout.relay_inputs {
        fill(
            dc,
            rc(
                input.left - 1,
                input.top - 1,
                input.right + 1,
                input.bottom + 1,
            ),
            INK,
        );
        fill(dc, input, WHITE);
    }
    for button in &layout.buttons {
        draw_button(
            dc,
            button,
            button.rect.top < layout.header.bottom,
            hover,
            motion,
            layout.dpi,
        );
    }
}

fn draw_settings(
    dc: HDC,
    layout: &Layout,
    state: &AppState,
    hover: Option<Action>,
    motion: MotionFrame,
) {
    let p = |n| scale(n, layout.dpi);
    let title = rc(p(32), p(20), layout.window.right - p(168), p(72));
    type_line(dc, title, "设置", WHITE, p(36), Face::Bold, DT_LEFT);
    let startup = state.startup_error.unwrap_or(match state.startup {
        Startup::Off => "关闭 · 登录 Windows 后手动打开",
        Startup::ThisCopy => "开启 · 登录 Windows 后自动打开",
        Startup::OtherCopy => "当前由另一份 RCRemote 自启",
    });
    let automatic = if state.auto_update_error {
        "无法读取或保存此设置"
    } else if state.auto_update {
        "已开启"
    } else {
        "已关闭"
    };
    let update = match &state.update_status {
        UpdateStatus::Idle => "可以手动从 GitHub 检查新版".into(),
        UpdateStatus::Checking => "正在检查更新".into(),
        UpdateStatus::Current => "已是最新版本".into(),
        UpdateStatus::Downloading(version) => format!("正在下载 {version}"),
        UpdateStatus::Ready(version) => format!("{version} 已就绪，退出时安装并重新打开"),
        UpdateStatus::Failed => "获取更新失败，请重试".into(),
        UpdateStatus::Unsupported => "自动更新适用于 Windows x64".into(),
    };
    let version = format!("软件更新 · v{}", rcremote::VERSION_STR);
    for (row, (label, detail)) in layout.settings_rows.iter().zip([
        ("开机自启", startup),
        ("启动时检查更新", automatic),
        (&version, &update),
        (
            "中继功能",
            if state.relay.settings_error {
                "无法保存中继设置"
            } else if state.relay.enabled {
                "已开启 · 可从首页进入中继"
            } else {
                "已关闭"
            },
        ),
        ("关闭窗口时", state.close_behavior.label()),
    ]) {
        fill(dc, *row, WHITE);
        let left = row.left + p(20);
        let right = row.right - p(188);
        type_line(
            dc,
            rc(left, row.top + p(14), right, row.top + p(42)),
            label,
            INK,
            p(18),
            Face::Bold,
            DT_LEFT,
        );
        type_line(
            dc,
            rc(left, row.top + p(42), right, row.bottom - p(10)),
            detail,
            INK,
            p(15),
            Face::Body,
            DT_LEFT,
        );
    }
    let divider = layout.settings_rows[2];
    fill(
        dc,
        rc(
            divider.left + p(20),
            divider.top,
            divider.right - p(20),
            divider.top + 1,
        ),
        RULE,
    );
    for button in &layout.buttons {
        draw_button(
            dc,
            button,
            button.action == Action::Back,
            hover,
            motion,
            layout.dpi,
        );
    }
}

pub fn disconnect_toast_bounds(layout: &Layout) -> RECT {
    let p = |n| scale(n, layout.dpi);
    let x = layout.window.right / 2;
    let y = layout.footer.top - p(8);
    rc(x - p(56), y - p(34), x + p(56), y)
}

pub fn disconnect_toast(dc: HDC, layout: &Layout) {
    let rect = disconnect_toast_bounds(layout);
    fill(dc, rect, INK);
    type_line(
        dc,
        rect,
        "已断开",
        WHITE,
        scale(16, layout.dpi),
        Face::Bold,
        DT_CENTER,
    );
}

fn draw_button(
    dc: HDC,
    b: &Button,
    dark: bool,
    hover: Option<Action>,
    motion: MotionFrame,
    dpi: u32,
) {
    let cut = scale(8, dpi);
    let center = |color| {
        type_line(
            dc,
            b.rect,
            b.label,
            color,
            scale(16, dpi),
            Face::Bold,
            DT_CENTER,
        )
    };
    let base = if !dark {
        WHITE
    } else if b.action == Action::Copy || b.action == Action::Renew {
        INK
    } else {
        DECK
    };
    let color = if dark { WHITE } else { INK };
    let active = b.enabled && (b.primary || hover == Some(b.action));
    clipped_corner(dc, b.rect, cut, base);
    center(color);
    if !b.enabled {
        fill(
            dc,
            rc(
                b.rect.left + scale(8, dpi),
                b.rect.bottom - scale(3, dpi),
                b.rect.right - scale(8, dpi),
                b.rect.bottom - scale(2, dpi),
            ),
            RULE,
        );
    }
    if active {
        let amount = if b.primary {
            1.0
        } else {
            motion.hover_fill(b.action)
        };
        reveal(dc, b.rect, amount, 0, || {
            clipped_corner(dc, b.rect, cut, ACCENT);
            center(INK);
        });
    }
    if let Some(amount) = motion.press_band(b.action) {
        let inset = scale(3, dpi);
        sweep(
            dc,
            rc(
                b.rect.left + inset,
                b.rect.bottom - inset,
                b.rect.right - inset,
                b.rect.bottom,
            ),
            amount,
            scale(37, dpi),
            if active { INK } else { ACCENT },
        );
    }
}

fn reveal(dc: HDC, rect: RECT, amount: f32, travel: i32, draw: impl FnOnce()) {
    if amount <= 0.0 {
        return;
    }
    if amount >= 1.0 {
        draw();
        return;
    }
    let x = rect.left + ((rect.right - rect.left) as f32 * amount) as i32;
    unsafe {
        let saved = SaveDC(dc);
        if saved == 0 {
            return;
        }
        IntersectClipRect(dc, rect.left, rect.top, x, rect.bottom);
        let shift = ((1.0 - amount) * travel as f32) as i32;
        if shift != 0 {
            let _ = OffsetViewportOrgEx(dc, -shift, 0, None);
        }
        draw();
        let _ = RestoreDC(dc, saved);
    }
}

fn sweep(dc: HDC, rect: RECT, amount: f32, width: i32, color: u32) {
    if amount <= 0.0 || amount >= 1.0 {
        return;
    }
    let x = rect.left + (((rect.right - rect.left + width) as f32) * amount) as i32;
    let right = x.min(rect.right);
    let left = (x - width).max(rect.left);
    if left < right {
        fill(dc, rc(left, rect.top, right, rect.bottom), color);
    }
}
