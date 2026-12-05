//! Layout and drawing for the Windows home screen and remote console.

use crate::theme::*;
use crate::ui::AppState;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Gdi::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Copy,
    Renew,
    Connect,
    Fullscreen,
    Monitor,
    Refresh,
    QualityUp,
    QualityDown,
    FpsUp,
    FpsDown,
    BitrateUp,
    BitrateDown,
    ClipboardOut,
    ClipboardIn,
    SecureKeys,
    Disconnect,
}

pub struct Button {
    pub action: Action,
    pub rect: RECT,
    label: &'static str,
    primary: bool,
    pub enabled: bool,
}

pub struct Layout {
    pub window: RECT,
    pub canvas: RECT,
    pub input: RECT,
    pub buttons: Vec<Button>,
    pub dpi: u32,
    pub remote: bool,
    header: RECT,
    host: RECT,
    guest: RECT,
    footer: RECT,
}

pub fn scale(n: i32, dpi: u32) -> i32 {
    (n * dpi as i32 + 48) / 96
}

impl Layout {
    pub fn new(window: RECT, dpi: u32, state: &AppState) -> Self {
        use Action::*;
        let p = |n| scale(n, dpi);
        let (w, h) = (window.right, window.bottom);
        let remote = state.connected;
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

        if remote {
            let rows = [
                [
                    (
                        Fullscreen,
                        if state.fullscreen {
                            "退出全屏"
                        } else {
                            "全屏"
                        },
                        88,
                        false,
                        true,
                    ),
                    (Monitor, "切屏", 56, false, state.monitors > 1),
                    (Refresh, "刷新", 56, false, true),
                    (ClipboardOut, "发送剪贴板", 100, false, true),
                    (ClipboardIn, "接收剪贴板", 100, false, true),
                    (SecureKeys, "Ctrl+Alt+Del", 104, false, true),
                    (Disconnect, "断开", 72, true, true),
                ],
                [
                    (QualityDown, "画质 −", 76, false, state.quality > 20),
                    (QualityUp, "画质 +", 76, false, state.quality < 100),
                    (FpsDown, "帧率 −", 76, false, state.target_fps > 15),
                    (FpsUp, "帧率 +", 76, false, state.target_fps < 120),
                    (
                        BitrateDown,
                        "码率 −",
                        76,
                        false,
                        state.bitrate_kbps != 2_000,
                    ),
                    (BitrateUp, "码率 +", 76, false, state.bitrate_kbps != 0),
                    (Disconnect, "", 0, false, false),
                ],
            ];
            let compact = w < p(1260);
            let mut x = p(20);
            let mut y = p(12);
            for (row, items) in rows.into_iter().enumerate() {
                if row > 0 && compact {
                    x = p(20);
                    y += p(42);
                }
                for (action, label, width, primary, enabled) in items {
                    if width == 0 {
                        continue;
                    }
                    let rect = rc(x, y, x + p(width), y + p(34));
                    add(action, rect, label, primary, enabled);
                    x = rect.right + p(6);
                }
                x += p(14);
            }
            header.bottom = if compact { p(100) } else { p(58) };
            footer.top = h - p(56);
            canvas = rc(0, header.bottom, w, footer.top);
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
            input = rc(r, top + p(166), guest.right - p(22), top + p(202));
            add(
                Connect,
                rc(r, baseline, r + p(144), baseline + p(42)),
                "连接远端",
                true,
                state.handle.is_none(),
            );
        }

        Self {
            window,
            header,
            host,
            guest,
            canvas,
            input,
            buttons,
            footer,
            dpi,
            remote,
        }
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

pub fn chrome(dc: HDC, layout: &Layout, state: &AppState, hover: Option<Action>) {
    let p = |n| scale(n, layout.dpi);
    let line =
        |r, label: &str, color, size, face| type_line(dc, r, label, color, p(size), face, DT_LEFT);
    let w = layout.window.right;
    let h = layout.window.bottom;
    fill(dc, layout.header, INK);
    if layout.remote {
        let footer = layout.footer;
        fill(dc, footer, PAPER);
        fill(dc, rc(0, footer.top, w, footer.top + 1), RULE);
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
            format!("  /  限速 · 延后 {} 块", state.deferred)
        } else {
            String::new()
        };
        let view = format!(
            "{resolution}  /  接收 {} FPS  /  {bitrate}  /  RTT {rtt}{limit}",
            state.fps
        );
        let tuning = format!(
            "显示器 {} / {}   │   画质 {}   │   目标 {} FPS   │   上限 {br}",
            state.monitor as usize + 1,
            state.monitors.max(1),
            state.quality,
            state.target_fps
        );
        line(
            rc(p(20), footer.top + p(4), w - p(20), footer.top + p(28)),
            &view,
            INK,
            14,
            Face::Bold,
        );
        let details = if state.status.is_empty() {
            &tuning
        } else {
            &state.status
        };
        line(
            rc(p(20), footer.top + p(26), w - p(20), h - p(6)),
            details,
            MUTED,
            12,
            Face::Body,
        );
    } else {
        fill(dc, rc(0, layout.header.bottom, w, h), PAPER);
        line(
            rc(p(32), p(20), w - p(32), p(80)),
            "RCREMOTE",
            WHITE,
            50,
            Face::Display,
        );
        line(
            rc(p(34), p(78), w - p(32), p(103)),
            "// 远程桌面",
            SILVER,
            15,
            Face::Bold,
        );
        let status_label = if state.host_code.is_empty() {
            "被控服务"
        } else {
            "本机可连接"
        };
        let badge = rc(w - p(158), p(37), w - p(32), p(70));
        fill(
            dc,
            badge,
            if state.host_code.is_empty() {
                SILVER
            } else {
                ACCENT
            },
        );
        type_line(dc, badge, status_label, INK, p(14), Face::Bold, DT_CENTER);

        let home = layout.host;
        let guest = layout.guest;
        let t = home.top;
        let l = home.left + p(22);
        let r = guest.left + p(22);
        fill(dc, home, DECK);
        hatch(
            dc,
            rc(home.right - p(85), t, home.right, t + p(18)),
            MUTED,
            DECK,
        );
        fill(dc, guest, WHITE);
        fill(dc, rc(guest.left, t, guest.right, t + 1), RULE);
        line(
            rc(l, t + p(21), home.right - p(16), t + p(45)),
            "//  THIS DEVICE",
            SILVER,
            14,
            Face::Label,
        );
        line(
            rc(l, t + p(45), home.right - p(16), t + p(91)),
            "允许控制本机",
            WHITE,
            32,
            Face::Bold,
        );
        line(
            rc(l, t + p(91), home.right - p(16), t + p(119)),
            "复制连接码并发给你信任的人。",
            SILVER,
            14,
            Face::Body,
        );
        fill(dc, rc(l, t + p(133), home.right - p(22), t + p(134)), MUTED);
        line(
            rc(l, t + p(145), home.right - p(16), t + p(164)),
            "本机连接码",
            SILVER,
            12,
            Face::Body,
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
            rc(l, t + p(165), home.right - p(16), t + p(208)),
            &code,
            WHITE,
            22,
            Face::Mono,
        );

        line(
            rc(r, t + p(21), guest.right - p(16), t + p(45)),
            "//  REMOTE ACCESS",
            MUTED,
            14,
            Face::Label,
        );
        line(
            rc(r, t + p(45), guest.right - p(16), t + p(91)),
            "连接远端设备",
            INK,
            32,
            Face::Bold,
        );
        line(
            rc(r, t + p(91), guest.right - p(16), t + p(119)),
            "输入对方的连接码，或地址与令牌。",
            MUTED,
            14,
            Face::Body,
        );
        fill(dc, rc(r, t + p(133), guest.right - p(22), t + p(134)), RULE);
        line(
            rc(r, t + p(145), guest.right - p(16), t + p(164)),
            "连接信息",
            INK,
            12,
            Face::Bold,
        );
        let input = layout.input;
        fill(
            dc,
            rc(input.left, input.top - 1, input.right, input.bottom + 1),
            RULE,
        );
        if !state.status.is_empty() {
            let y = home.bottom + p(9);
            line(
                rc(home.left, y, guest.right, y + p(28)),
                &state.status,
                INK,
                14,
                Face::Bold,
            );
        }
        fill(dc, rc(0, layout.footer.top, w, layout.footer.top + 1), RULE);
        let footer = rc(p(32), layout.footer.top, w - p(32), h);
        line(footer, &state.host_status, MUTED, 13, Face::Body);
        type_line(
            dc,
            footer,
            &format!("V{}", rcremote::VERSION_STR),
            MUTED,
            p(13),
            Face::Mono,
            DT_RIGHT,
        );
    }

    for b in &layout.buttons {
        let dark = layout.remote || matches!(b.action, Action::Copy | Action::Renew);
        let highlight = b.enabled && (b.primary || hover == Some(b.action));
        let (bg, fg) = if highlight {
            (ACCENT, INK)
        } else if dark && b.enabled {
            (if layout.remote { DECK } else { INK }, WHITE)
        } else if dark {
            (DECK, SILVER)
        } else {
            (PAPER, MUTED)
        };
        clipped_corner(dc, b.rect, p(8), bg);
        type_line(dc, b.rect, b.label, fg, p(14), Face::Bold, DT_CENTER);
    }
}
