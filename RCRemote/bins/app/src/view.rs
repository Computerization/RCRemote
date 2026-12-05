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
    PasteCode,
    Renew,
    RenewRelayCode,
    Connect,
    CancelConnect,
    Devices,
    LocalOptions,
    Settings,
    Back,
    ToggleStartup,
    ToggleAutoUpdate,
    CheckUpdate,
    InstallUpdate,
    ToggleRelay,
    CloseBehavior,
    RelayHostPage,
    RelayNodePage,
    RelayHelp,
    NodeToggle,
    CopyInvitation,
    RegistrationToggle,
    CopyRelayCode,
    Fullscreen,
    Monitor,
    Resolution,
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
    RelayHost,
    RelayNode,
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
    relay_panel: RECT,
    pub relay_inputs: [Option<RECT>; 3],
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
        } else {
            state.page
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
        let mut relay_panel = RECT::default();
        let mut relay_inputs = [None; 3];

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
                    84,
                    false,
                    true,
                ),
                (Monitor, "屏幕 ▾", 78, false, state.monitors > 0),
                (Resolution, "分辨率 ▾", 100, false, state.monitors > 0),
                (Picture, "画质 ▾", 78, false, true),
                (Operations, "操作 ▾", 78, false, true),
                (Files, "文件 ▾", 78, false, true),
            ];
            for (action, label, width, primary, enabled) in options {
                let rect = rc(x, p(12), x + p(width), p(46));
                add(action, rect, label, primary, enabled);
                x = rect.right + p(6);
            }
            add(
                Disconnect,
                rc(w - p(110), p(12), w - p(20), p(46)),
                "断开连接",
                false,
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
            if state.relay.enabled {
                let row = settings_rows[3];
                let y = control(row).top;
                add(
                    RelayNodePage,
                    rc(right - p(316), y, right - p(180), y + p(38)),
                    "管理中继节点",
                    false,
                    true,
                );
            }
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
        } else if matches!(page, Page::RelayHost | Page::RelayNode) {
            header.bottom = p(92);
            let width = (w - pad * 2).min(p(760));
            let left = (w - width) / 2;
            let right = left + width;
            let node_page = page == Page::RelayNode;
            relay_panel = rc(left, p(120), right, p(350));
            add(
                Back,
                rc(w - p(152), p(27), w - pad, p(65)),
                if node_page {
                    "返回设置"
                } else {
                    "返回首页"
                },
                false,
                true,
            );
            let l = left + p(24);
            let r = right - p(24);
            let field = |x, end| rc(x, p(187), end, p(229));
            let main = rc(l, p(253), l + p(172), p(295));
            let secondary = rc(l + p(184), p(253), l + p(318), p(295));
            if node_page {
                add(
                    RelayHelp,
                    rc(w - p(282), p(27), w - p(162), p(65)),
                    "公网接入帮助",
                    false,
                    true,
                );
                relay_inputs[0] = Some(field(l, l + p(126)));
                relay_inputs[1] = Some(field(l + p(142), r));
                if state.relay.node.is_some() {
                    add(CopyInvitation, main, "复制节点接入信息", true, true);
                    add(NodeToggle, secondary, "停止节点", false, true);
                } else {
                    add(NodeToggle, main, "启动节点", true, true);
                }
            } else {
                relay_inputs[2] = Some(field(l, r));
                if let Some(host) = &state.relay.registration {
                    add(
                        CopyRelayCode,
                        main,
                        match host.copy_result {
                            Some(true) => "已复制 · 再复制",
                            Some(false) => "复制失败 · 重试",
                            None => "复制中继连接码",
                        },
                        true,
                        host.code().is_some(),
                    );
                    add(RegistrationToggle, secondary, "停止跨网接入", false, true);
                    add(
                        RenewRelayCode,
                        rc(l + p(330), p(253), l + p(490), p(295)),
                        "更换中继连接码",
                        false,
                        host.code().is_some(),
                    );
                } else {
                    add(RegistrationToggle, main, "接入中继", true, true);
                }
            }
        } else {
            let width = (w - pad * 2).min(p(1180));
            let left = (w - width) / 2;
            let gap = p(20);
            let split = left + (width - gap) * 55 / 100;
            let top = p(126) + ((h - p(554)) / 6).max(0);
            let bottom = top + p(300);
            guest = rc(left, top, split, bottom);
            host = rc(split + gap, top, left + width, bottom);
            let r = guest.left + p(22);
            let end = guest.right - p(22);
            input = rc(r, top + p(111), end - p(72), top + p(153));
            let connecting = state.handle.is_some();
            add(
                PasteCode,
                rc(end - p(64), input.top, end, input.bottom),
                "粘贴",
                false,
                !connecting,
            );
            add(
                if connecting { CancelConnect } else { Connect },
                rc(r, top + p(175), r + p(124), top + p(217)),
                if connecting { "取消连接" } else { "连接" },
                true,
                true,
            );
            add(
                Devices,
                rc(r + p(134), top + p(175), r + p(268), top + p(217)),
                "收藏设备 ▾",
                false,
                !connecting,
            );
            let local_right = host.right - p(22);
            let host_button = |y| {
                rc(
                    local_right - p(120),
                    top + p(y),
                    local_right,
                    top + p(y + 42),
                )
            };
            add(
                Copy,
                host_button(91),
                "复制连接码",
                false,
                !state.host_code.is_empty(),
            );
            if state.relay.enabled {
                add(
                    RelayHostPage,
                    host_button(151),
                    if state.relay.registration.is_some() {
                        "管理中继接入"
                    } else {
                        "接入中继"
                    },
                    false,
                    true,
                );
            }
            add(LocalOptions, host_button(242), "本机选项 ▾", false, true);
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
            relay_panel,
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
        matches!(self.page, Page::RelayHost | Page::RelayNode)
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

    let title = rc(p(32), p(20), w - p(178), p(92));
    reveal(dc, title, progress(t, 0, 245), p(24), || {
        line(title, "RCRemote", WHITE, 46, Face::Display);
    });
    if let Some(settings) = layout.buttons.iter().find(|b| b.action == Action::Settings) {
        draw_button(dc, settings, true, hover, motion, layout.dpi);
    }

    let local = layout.host;
    let remote = layout.guest;
    let l = local.left + p(22);
    let r = remote.left + p(22);
    fill(dc, remote, WHITE);
    fill(
        dc,
        rc(remote.left, remote.top, remote.right, remote.top + p(4)),
        ACCENT,
    );
    line(
        rc(
            r,
            remote.top + p(18),
            remote.right - p(22),
            remote.top + p(66),
        ),
        "连接远端设备",
        INK,
        30,
        Face::Bold,
    );
    line(
        rc(
            r,
            remote.top + p(78),
            remote.right - p(22),
            remote.top + p(106),
        ),
        "对方的连接码",
        INK,
        16,
        Face::Bold,
    );
    draw_input(dc, layout.input);

    fill(dc, local, DECK);
    line(
        rc(l, local.top + p(18), local.right - p(22), local.top + p(66)),
        "本机远程访问",
        WHITE,
        30,
        Face::Bold,
    );
    line(
        rc(
            l,
            local.top + p(91),
            local.right - p(146),
            local.top + p(133),
        ),
        "局域网直连",
        WHITE,
        16,
        Face::Bold,
    );
    if state.relay.enabled {
        let label = match &state.relay.registration {
            Some(host) if host.code().is_some() => "跨网已上线",
            Some(_) => "正在接入",
            None => "跨网连接",
        };
        line(
            rc(
                l,
                local.top + p(151),
                local.right - p(146),
                local.top + p(193),
            ),
            label,
            WHITE,
            16,
            Face::Bold,
        );
    }
    line(
        rc(
            l,
            local.top + p(204),
            local.right - p(22),
            local.top + p(236),
        ),
        state.host_notice.unwrap_or(&state.host_status),
        WHITE,
        16,
        Face::Body,
    );

    for b in layout
        .buttons
        .iter()
        .filter(|b| b.action != Action::Settings)
    {
        let dark = b.rect.left >= local.left;
        draw_button(dc, b, dark, hover, motion, layout.dpi);
    }
    if !state.status.is_empty() {
        let y = local.bottom + p(9);
        let strip = rc(remote.left, y, local.right, y + p(32));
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
    let node_page = layout.page == Page::RelayNode;
    let title = rc(
        p(32),
        p(20),
        layout.window.right - p(if node_page { 292 } else { 168 }),
        p(72),
    );
    type_line(
        dc,
        title,
        if node_page {
            "中继节点"
        } else {
            "中继接入"
        },
        WHITE,
        p(32),
        Face::Bold,
        DT_LEFT,
    );
    fill(dc, layout.relay_panel, WHITE);
    for (input, label) in
        layout
            .relay_inputs
            .iter()
            .zip(["监听端口", "公网地址和端口", "节点接入信息（RCR-NODE）"])
    {
        if let Some(input) = *input {
            type_line(
                dc,
                rc(input.left, input.top - p(36), input.right, input.top - p(6)),
                label,
                INK,
                p(17),
                Face::Bold,
                DT_LEFT,
            );
            draw_input(dc, input);
        }
    }
    let status = if node_page {
        state.relay.node_status.clone()
    } else if !state.relay.registration_notice.is_empty() {
        state.relay.registration_notice.clone()
    } else if let Some(host) = &state.relay.registration {
        host.status()
    } else {
        String::new()
    };
    let panel = layout.relay_panel;
    type_line(
        dc,
        rc(panel.left + p(24), p(306), panel.right - p(24), p(338)),
        &status,
        INK,
        p(16),
        Face::Body,
        DT_LEFT,
    );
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

fn draw_input(dc: HDC, input: RECT) {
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
            "中继接入与节点",
            if state.relay.settings_error {
                "无法保存中继设置"
            } else if state.relay.enabled {
                "已开启"
            } else {
                "已关闭"
            },
        ),
        ("关闭窗口时", state.close_behavior.label()),
    ]) {
        fill(dc, *row, WHITE);
        let left = row.left + p(20);
        let right = row.right
            - p(if label == "中继接入与节点" && state.relay.enabled {
                328
            } else {
                188
            });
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
        PAPER
    } else if matches!(
        b.action,
        Action::Copy | Action::RelayHostPage | Action::LocalOptions
    ) {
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
