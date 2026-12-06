//! Layout and drawing for the Windows home screen, settings, relay pages and
//! the remote session chrome.
//!
//! Home and the session chrome are a console: a dark command bar, then paper.
//! Settings and the relay pages are reading screens: quiet rows split by
//! hairlines.
//!
//! Rules that hold everywhere: one accent, used only as a fill under ink text;
//! a shape with one corner cut is pressable and nothing else is; hairlines
//! split sections instead of cards; every figure on screen is a real value.
//! Explanations are hidden behind a disclosure, never set in small grey text.

use crate::motion::{progress, MotionFrame};
use crate::preferences::Startup;
use crate::theme::*;
use crate::ui::AppState;
use crate::updater::UpdateStatus;
use windows::Win32::Foundation::{COLORREF, RECT};
use windows::Win32::Graphics::Gdi::*;

mod layout;
mod session;
pub use layout::{scale, Action, Layout, Page};
use layout::{Button, Kind, BUTTON_H, FIELD_H};
use session::draw_session_bar;
pub use session::{draw_overlay, preset_kbps};

// ───────────────────────────── drawing ─────────────────────────────

/// Draws the chrome for the current page. The remote picture itself is painted
/// by the caller before this runs.
pub fn chrome(
    dc: HDC,
    layout: &Layout,
    state: &AppState,
    hover: Option<(Action, u8)>,
    focus: Option<(Action, u8)>,
    motion: MotionFrame,
) {
    let pal = palette();
    let p = |n| scale(n, layout.dpi);
    let w = layout.window.right;
    let h = layout.window.bottom;

    if layout.remote() {
        fill(dc, rc(0, 0, w, h), CANVAS);
        draw_session_bar(dc, layout, state, hover, focus, motion, pal);
        return;
    }

    fill(dc, rc(0, 0, w, h), pal.paper);
    draw_bar(dc, layout, hover, focus, motion, pal);

    match layout.page {
        Page::Settings => draw_settings(dc, layout, state, hover, focus, motion, pal),
        Page::RelayHost | Page::RelayNode => {
            draw_relay(dc, layout, state, hover, focus, motion, pal)
        }
        _ => draw_home(dc, layout, state, hover, focus, motion, pal),
    }

    // The tri-colour strip closes the command bar and sweeps in once per page.
    let y = layout.header.bottom;
    reveal(
        dc,
        rc(0, y, w, y + p(STRIP_H)),
        progress(motion.scene_ms, 0, 600),
        0,
        || strip(dc, 0, w, y, p(STRIP_H)),
    );
}

/// The dark command bar: seal, wordmark, current page, version, page actions.
fn draw_bar(
    dc: HDC,
    layout: &Layout,
    hover: Option<(Action, u8)>,
    focus: Option<(Action, u8)>,
    motion: MotionFrame,
    pal: Palette,
) {
    let p = |n| scale(n, layout.dpi);
    let w = layout.window.right;
    let bottom = layout.header.bottom;
    fill(dc, rc(0, 0, w, bottom), pal.bar);

    // Seal: an accent square with one corner cut, carrying the initial.
    let seal = rc(p(32), p(20), p(32 + 24), p(20 + 24));
    clipped_corner(dc, seal, p(6), pal.accent);
    type_line(dc, seal, "R", pal.on_accent, p(16), Face::Wordmark, DT_CENTER);

    let mark = rc(p(66), p(18), p(66 + 160), p(46));
    reveal(dc, mark, progress(motion.scene_ms, 0, 320), p(18), || {
        type_tracked(
            dc,
            mark,
            "RCREMOTE",
            pal.bar_ink,
            p(18),
            Face::Wordmark,
            p(1),
            DT_LEFT,
        );
    });

    // Current page: the only accent on the bar, and it reads the same in both
    // themes because the bar is dark in both.
    let crumb = rc(p(232), p(20), p(232) + layout.crumb_width, p(20 + 24));
    fill(dc, crumb, pal.accent);
    type_line(dc, crumb, layout.crumb, pal.on_accent, p(14), Face::Bold, DT_CENTER);

    // The version is a fact about the app, so it lives with the other facts in
    // the bar rather than in a bottom bar.
    let version = format!("V{}", rcremote::VERSION_STR);
    let reserved = if layout.home() { p(96 + 16) } else { 0 };
    type_tracked(
        dc,
        rc(w - p(32) - reserved - p(100), p(22), w - p(32) - reserved, p(44)),
        &version,
        pal.bar_ink2,
        p(13),
        Face::Field,
        p(1),
        DT_RIGHT,
    );

    for b in &layout.buttons {
        if b.rect.bottom <= bottom {
            draw_button(dc, b, hover, focus, motion, layout.dpi, pal);
        }
    }
}

/// Home: two panels of equal height, then a message strip when there is
/// something to say.
fn draw_home(
    dc: HDC,
    layout: &Layout,
    state: &AppState,
    hover: Option<(Action, u8)>,
    focus: Option<(Action, u8)>,
    motion: MotionFrame,
    pal: Palette,
) {
    let p = |n| scale(n, layout.dpi);
    let t = motion.scene_ms;
    let [guest, host] = layout.panels;
    let connecting = state.handle.is_some();

    // The two panels are split by one hairline, not by card borders.
    vline(
        dc,
        (guest.right + host.left) / 2,
        guest.top,
        guest.bottom,
        pal.rule,
    );

    // Left panel: connect to a remote device.
    reveal(dc, guest, progress(t, 0, 360), p(24), || {
        let x = guest.left + p(28);
        let end = guest.right - p(28);
        type_tracked(
            dc,
            rc(x, guest.top + p(26), end, guest.top + p(44)),
            "// CONNECT",
            pal.ink2,
            p(11),
            Face::Eyebrow,
            p(2),
            DT_LEFT,
        );
        type_line(
            dc,
            rc(x, guest.top + p(46), end, guest.top + p(88)),
            "连接远端设备",
            pal.ink,
            p(30),
            Face::Bold,
            DT_LEFT,
        );
        // The field's own label, above the field.
        type_line(
            dc,
            rc(x, guest.top + p(98), end, guest.top + p(120)),
            "对方的连接码",
            pal.ink,
            p(15),
            Face::Bold,
            DT_LEFT,
        );
    });
    draw_input(dc, layout.input, pal, layout.dpi);
    for b in &layout.buttons {
        if b.rect.left < guest.right && b.rect.top > guest.top {
            draw_button(dc, b, hover, focus, motion, layout.dpi, pal);
        }
    }
    if connecting {
        // Work whose end is not known: a run of lit segments travels the bar.
        let bar = rc(
            layout.input.left,
            layout.input.bottom + p(8),
            layout.input.right,
            layout.input.bottom + p(12),
        );
        let phase = (motion.status_ms % 1400) as f32 / 1400.0;
        segment_bar(dc, bar, phase, pal.accent, pal.chip);
    }
    for (index, text) in state.preview.lines().iter().enumerate() {
        let top = guest.top + p(228 + 27 * index as i32);
        draw_status_line(dc, rc(guest.left + p(28), top, guest.right - p(28), top + p(24)), text, pal, p(14));
    }
    // A real figure that belongs to this panel: how many devices are saved.
    let saved = state.saved_devices();
    let saved_label = match saved {
        0 => "还没有收藏设备".to_string(),
        1 => "已收藏 1 台设备".to_string(),
        n => format!("已收藏 {n} 台设备"),
    };
    type_line(
        dc,
        rc(
            guest.left + p(28),
            guest.bottom - p(28) - p(24),
            guest.right - p(28),
            guest.bottom - p(28),
        ),
        &saved_label,
        pal.ink2,
        p(14),
        Face::Note,
        DT_LEFT,
    );

    // Right panel: this machine's remote access, one row per route.
    reveal(dc, host, progress(t, 100, 360), p(24), || {
        let x = host.left + p(28);
        let end = host.right - p(28);
        type_tracked(
            dc,
            rc(x, host.top + p(26), end, host.top + p(44)),
            "// THIS DEVICE",
            pal.ink2,
            p(11),
            Face::Eyebrow,
            p(2),
            DT_LEFT,
        );

        if let Some(status) = state.controllers.status() {
            draw_status_line(dc, rc(x, host.top + p(90), end, host.top + p(114)), &status, pal, p(14));
        }
        type_line(
            dc,
            rc(x, host.top + p(46), end, host.top + p(88)),
            "本机远程访问",
            pal.ink,
            p(30),
            Face::Bold,
            DT_LEFT,
        );

        let port = state.host_session.as_ref().map(|(_, port, _)| *port);
        let row_top = host.top + p(116);
        let text_right = end - p(136);
        let route = |y: i32, name: &str, status: &str, live: bool| {
            // State mark: filled when in effect, outlined when not. The fill
            // carries the state, so it does not rely on colour alone.
            let mark = rc(x, y + p(9), x + p(11), y + p(21));
            if live {
                fill(dc, mark, pal.ink);
            } else {
                frame(dc, mark, pal.ink2);
            }
            let text_left = x + p(22);
            type_line(
                dc,
                rc(text_left, y, text_right, y + p(26)),
                name,
                pal.ink,
                p(17),
                Face::Bold,
                DT_LEFT,
            );
            type_mixed(
                dc,
                rc(text_left, y + p(24), text_right, y + p(46)),
                status,
                pal.ink2,
                p(14),
                Face::Field,
                Face::Note,
                0,
                DT_LEFT,
            );
            hline(dc, x, end, y + p(50), pal.rule);
        };
        let lan_live = state.host_kind == crate::ui::HOST_KIND_LISTEN;
        let lan_status = match (lan_live, port) {
            (true, Some(port)) => format!("正在监听 TCP {port}"),
            _ => state.host_status.clone(),
        };
        route(row_top, "局域网直连", &lan_status, lan_live);
        let (label, live) = match &state.relay.registration {
            Some(registration) if registration.code().is_some() => ("跨网已上线".to_string(), true),
            Some(_) => ("正在接入".to_string(), false),
            None => ("未接入".to_string(), false),
        };
        route(row_top + p(52), "跨网连接", &label, live);
        let (public_label, public_live) = match &state.public_status {
            crate::hostsvc::PublicStatus::Open => {
                let route = state.public_route.as_ref();
                let address = route.map_or(String::new(), |r| {
                    format!("{}:{}", r.address, r.external_port)
                });
                (format!("已开放 · {address}"), true)
            }
            crate::hostsvc::PublicStatus::Working => ("正在请路由器开放端口".to_string(), false),
            crate::hostsvc::PublicStatus::Unavailable(_) => {
                ("路由器不支持自动开放".to_string(), false)
            }
            crate::hostsvc::PublicStatus::Closed => ("未开启".to_string(), false),
        };
        route(row_top + p(104), "公网直连", &public_label, public_live);

        if let (Some(text), Some(fill_amount)) = (state.host_notice, motion.notice_fill()) {
            let strip = rc(
                x,
                host.bottom - p(28) - p(BUTTON_H) - p(8) - p(40),
                end,
                host.bottom - p(28) - p(BUTTON_H) - p(8),
            );
            reveal(dc, strip, fill_amount, p(18), || {
                fill(dc, strip, pal.ink);
                fill(
                    dc,
                    rc(strip.left, strip.top, strip.left + p(6), strip.bottom),
                    pal.accent,
                );
                type_line(
                    dc,
                    rc(strip.left + p(18), strip.top, strip.right - p(12), strip.bottom),
                    text,
                    on_ink(pal),
                    p(15),
                    Face::Bold,
                    DT_LEFT,
                );
            });
        }
    });
    for b in &layout.buttons {
        if b.rect.left >= host.left && b.rect.top > host.top {
            draw_button(dc, b, hover, focus, motion, layout.dpi, pal);
        }
    }

    if let crate::hostsvc::PublicStatus::Unavailable(reason) = &state.public_status {
        // The explanation takes the whole width under both panels, where it
        // cannot cover a route row or a button.
        let panel = rc(
            layout.panels[0].left,
            layout.panels[1].bottom + p(10),
            layout.panels[1].right,
            layout.panels[1].bottom + p(10 + 58),
        );
        fill(dc, panel, pal.panel);
        frame(dc, panel, pal.ink);
        fill(
            dc,
            rc(panel.left, panel.top, panel.left + p(6), panel.bottom),
            pal.accent,
        );
        type_block(
            dc,
            rc(
                panel.left + p(18),
                panel.top + p(8),
                panel.right - p(14),
                panel.bottom - p(8),
            ),
            &format!("路由器没有自动开放端口：{reason}。可在路由器里把公网 TCP 端口转发到本机监听端口，或改用中继。"),
            pal.ink,
            p(14),
            Face::Body,
        );
    }

    // A message for the whole screen: ink strip with an accent edge.
    if !state.status.is_empty() {
        let strip = layout.notice;
        reveal(dc, strip, progress(motion.status_ms, 0, 280), p(20), || {
            fill(dc, strip, pal.ink);
            fill(
                dc,
                rc(strip.left, strip.top, strip.left + p(6), strip.bottom),
                pal.accent,
            );
            type_line(
                dc,
                rc(strip.left + p(18), strip.top, strip.right - p(12), strip.bottom),
                &state.status,
                on_ink(pal),
                p(15),
                Face::Bold,
                DT_LEFT,
            );
        });
    }
}

/// Text that sits on an ink fill: the bar's light ink in both themes.
fn on_ink(pal: Palette) -> u32 {
    if pal.ink == INK {
        BAR_INK
    } else {
        pal.paper
    }
}

fn draw_status_line(dc: HDC, rect: RECT, text: &str, pal: Palette, size: i32) {
    let edge = (size / 3).max(2);
    fill(dc, rect, pal.bar);
    fill(dc, rc(rect.left, rect.top, rect.left + edge, rect.bottom), pal.accent);
    type_line(dc, rc(rect.left + edge * 3, rect.top, rect.right - edge, rect.bottom), text, pal.bar_ink, size, Face::Bold, DT_LEFT);
}

/// Settings: rows split by hairlines. Each row has a name, a control, and a
/// disclosure that reveals the explanation. Nothing is set in small grey text.
fn draw_settings(
    dc: HDC,
    layout: &Layout,
    state: &AppState,
    hover: Option<(Action, u8)>,
    focus: Option<(Action, u8)>,
    motion: MotionFrame,
    pal: Palette,
) {
    let p = |n| scale(n, layout.dpi);
    let t = motion.scene_ms;
    let rows = layout.settings_rows;

    let version = format!("软件更新 · V{}", rcremote::VERSION_STR);
    let labels: [&str; 6] = [
        "开机自启",
        "启动时检查更新",
        &version,
        "中继接入与节点",
        "外观",
        "关闭窗口时",
    ];
    let states: [String; 6] = [
        match state.startup {
            Startup::Off => "已关闭".into(),
            Startup::ThisCopy => "已开启".into(),
            Startup::OtherCopy => "由另一份 RCRemote 自启".into(),
        },
        if matches!(state.update_status, UpdateStatus::Unsupported) {
            "此版本不支持".into()
        } else if state.auto_update {
            "已开启".into()
        } else {
            "已关闭".into()
        },
        match &state.update_status {
            UpdateStatus::Idle => "尚未检查".into(),
            UpdateStatus::Checking => "正在检查".into(),
            UpdateStatus::Current => "已是最新版本".into(),
            UpdateStatus::Downloading(v) => format!("正在下载 {v}"),
            UpdateStatus::Ready(v) => format!("{v} 已就绪"),
            UpdateStatus::Failed => "检查失败".into(),
            UpdateStatus::Unsupported => "需要手动下载".into(),
        },
        match &state.relay.registration {
            Some(registration) if registration.code().is_some() => "已上线".into(),
            Some(_) => "正在接入".into(),
            None => "未接入".into(),
        },
        state.appearance.label().into(),
        state.close_behavior.label().into(),
    ];

    for (index, row) in rows.iter().enumerate() {
        let delay = 38 * index as u64;
        reveal(dc, *row, progress(t, delay, 320), p(14), || {
            // The row number is a real index into the list.
            type_tracked(
                dc,
                rc(row.left, row.top + p(22), row.left + p(44), row.top + p(44)),
                &format!("{:02}", index + 1),
                pal.ink2,
                p(14),
                Face::Field,
                p(1),
                DT_LEFT,
            );
            let text_left = row.left + p(52);
            let text_right = row.right - p(20 + 420);
            type_line(
                dc,
                rc(text_left, row.top + p(12), text_right, row.top + p(36)),
                labels[index],
                pal.ink,
                p(17),
                Face::Bold,
                DT_LEFT,
            );
            type_line(
                dc,
                rc(text_left, row.top + p(34), text_right, row.bottom - p(8)),
                &states[index],
                pal.ink,
                p(15),
                Face::Bold,
                DT_LEFT,
            );
            hline(dc, row.left, row.right, row.bottom - 1, pal.rule);
        });
    }

    for b in &layout.buttons {
        if b.rect.top > layout.header.bottom {
            draw_button(dc, b, hover, focus, motion, layout.dpi, pal);
        }
    }

    // The explanation appears as a floating panel while the pointer is on a
    // row's help button. No click is needed.
    if let Some((Action::ToggleNote, index)) = hover {
        let title = labels.get(index as usize).copied().unwrap_or("说明");
        if let Some(anchor) = layout
            .buttons
            .iter()
            .find(|b| b.kind == Kind::Help && b.group == index)
            .map(|b| b.rect)
        {
            draw_tooltip(dc, anchor, title, setting_note(index), pal, layout.dpi);
        }
    }
}

/// The explanation shown for one settings row.
/// The explanation as a floating panel beside the block it belongs to. It
/// opens to the left of the button so it covers the row's text, never the
/// controls on the right. Drawn after everything else so it sits on top.
fn draw_tooltip(dc: HDC, anchor: RECT, title: &str, text: &str, pal: Palette, dpi: u32) {
    let p = |n| scale(n, dpi);
    let surface = dc_width(dc);
    let width = p(340).min(surface - p(24));
    let height = p(34) + measure_block_height(dc, text, width - p(32), p(14)) + p(12);
    // Left of the button, vertically centred on it, kept on screen.
    let left = (anchor.left - p(10) - width).max(p(12));
    let top = (anchor.top + (anchor.bottom - anchor.top) / 2 - height / 2).max(p(8));
    let panel = rc(left, top, left + width, top + height);
    fill(dc, panel, pal.panel);
    frame(dc, panel, pal.ink);
    // The accent edge on the side that faces the button.
    fill(
        dc,
        rc(panel.right - p(5), panel.top, panel.right, panel.bottom),
        pal.accent,
    );
    // The stem that points at the button.
    fill(
        dc,
        rc(panel.right, anchor.top + (anchor.bottom - anchor.top) / 2 - p(1), anchor.left, anchor.top + (anchor.bottom - anchor.top) / 2 + p(1)),
        pal.ink,
    );
    type_line(
        dc,
        rc(panel.left + p(16), panel.top + p(8), panel.right - p(14), panel.top + p(32)),
        title,
        pal.ink,
        p(15),
        Face::Bold,
        DT_LEFT,
    );
    type_block(
        dc,
        rc(
            panel.left + p(16),
            panel.top + p(34),
            panel.right - p(14),
            panel.bottom - p(10),
        ),
        text,
        pal.ink,
        p(14),
        Face::Body,
    );
}

/// How tall a wrapped block of text will be at the given width.
fn measure_block_height(dc: HDC, text: &str, width: i32, size: i32) -> i32 {
    if width <= 0 || text.is_empty() {
        return size;
    }
    let mut rect = rc(0, 0, width, 0);
    let mut units: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        let old = SelectObject(dc, font(size, Face::Body));
        let _ = DrawTextW(
            dc,
            &mut units,
            &mut rect,
            DT_LEFT | DT_TOP | DT_WORDBREAK | DT_NOPREFIX | DT_CALCRECT,
        );
        SelectObject(dc, old);
    }
    rect.bottom - rect.top
}

/// The width of the drawing surface, used to keep a tooltip on screen.
fn dc_width(dc: HDC) -> i32 {
    let mut clip = RECT::default();
    unsafe {
        let _ = GetClipBox(dc, &mut clip);
    }
    if clip.right > clip.left {
        clip.right
    } else {
        1600
    }
}

fn setting_note(index: u8) -> &'static str {
    match index {
        0 => "开启后，登录 Windows 时自动打开 RCRemote。关闭后需要手动打开。",
        1 => "开启后，启动时从 GitHub 检查新版本并下载。关闭后只在手动点击「检查更新」时下载。",
        2 => "从 GitHub Releases 下载新版，校验后替换当前程序并重新打开。",
        3 => "首页「本机远程访问」里的「接入中继」，可以把中继节点给出的接入信息粘贴进来，生成跨网连接码。中继节点可以在本机运行，也可以在另一台有公网地址的机器上运行。",
        4 => "跟随系统时，外观随 Windows 的深浅色设置变化。也可以固定为浅色或深色。",
        5 => "点 × 时：每次询问、缩到托盘继续接受连接，或者直接退出。",
        _ => "",
    }
}

/// Relay pages: a title, one field with its label, the actions, and a
/// disclosure for the explanation.
fn draw_relay(
    dc: HDC,
    layout: &Layout,
    state: &AppState,
    hover: Option<(Action, u8)>,
    focus: Option<(Action, u8)>,
    motion: MotionFrame,
    pal: Palette,
) {
    let p = |n| scale(n, layout.dpi);
    let t = motion.scene_ms;
    let node_page = layout.page == Page::RelayNode;
    let left = layout.relay_panel.left;
    let right = layout.relay_panel.right;
    let top = layout.relay_panel.top;

    reveal(dc, rc(left, top, right, top + p(72)), progress(t, 0, 320), p(16), || {
        type_tracked(
            dc,
            rc(left, top, right, top + p(18)),
            if node_page { "// RELAY NODE" } else { "// RELAY ACCESS" },
            pal.ink2,
            p(11),
            Face::Eyebrow,
            p(2),
            DT_LEFT,
        );
        type_line(
            dc,
            rc(left, top + p(20), right, top + p(58)),
            if node_page {
                "在这台电脑上运行中继节点"
            } else {
                "让这台电脑通过中继节点跨网接入"
            },
            pal.ink,
            p(26),
            Face::Bold,
            DT_LEFT,
        );
    });

    let labels: [&str; 3] = if node_page {
        ["监听端口", "公网地址和端口", ""]
    } else {
        ["", "", "节点接入信息"]
    };
    for (input, label) in layout.relay_inputs.iter().zip(labels) {
        let Some(input) = *input else { continue };
        type_line(
            dc,
            rc(input.left, input.top - p(30), input.right, input.top - p(8)),
            label,
            pal.ink,
            p(15),
            Face::Bold,
            DT_LEFT,
        );
        draw_input(dc, input, pal, layout.dpi);
    }

    let status = if node_page {
        state.relay.node_status.clone()
    } else if !state.relay.registration_notice.is_empty() {
        state.relay.registration_notice.clone()
    } else if let Some(registration) = &state.relay.registration {
        registration.status()
    } else {
        String::new()
    };
    if !status.is_empty() {
        let y = layout
            .relay_inputs
            .iter()
            .flatten()
            .map(|r| r.bottom)
            .max()
            .unwrap_or(top + p(122))
            + p(FIELD_H + 18 + BUTTON_H + 20);
        let strip = rc(left, y, right, y + p(40));
        reveal(dc, strip, progress(motion.status_ms, 0, 280), p(16), || {
            fill(dc, strip, pal.ink);
            fill(
                dc,
                rc(strip.left, strip.top, strip.left + p(6), strip.bottom),
                pal.accent,
            );
            type_line(
                dc,
                rc(strip.left + p(18), strip.top, strip.right - p(12), strip.bottom),
                &status,
                on_ink(pal),
                p(15),
                Face::Bold,
                DT_LEFT,
            );
        });
    }
    if !node_page {
        let text = state.relay.registration.as_ref().and_then(|host| host.node_status())
            .or_else(|| state.preview.lines().into_iter().next());
        if let Some(text) = text {
            let y = layout.relay_note.top + if status.is_empty() { 0 } else { p(90) };
            draw_status_line(dc, rc(left, y, right, y + p(34)), &text, pal, p(15));
        }
    } else if state.relay.node.is_some() {
        let text = format!("本机中继 v{} / 协议 {}", rcremote::VERSION_STR, rcremote::relay::PRIVATE_VERSION);
        let y = layout.relay_note.top + p(90);
        draw_status_line(dc, rc(left, y, right, y + p(34)), &text, pal, p(15));
    }

    for b in &layout.buttons {
        if b.rect.top > layout.header.bottom {
            draw_button(dc, b, hover, focus, motion, layout.dpi, pal);
        }
    }

    if hover == Some((Action::ToggleNote, 9)) {
        let text = if node_page {
            "节点要有公网地址，主控端和被控端都连它。有公网 IP 的云服务器：在防火墙放行监听端口，公网地址填 IP 和端口。家用宽带：把公网端口转发到本机监听端口。没有公网 IP：用内网穿透把 TCP 转发到本机监听端口，公网地址填穿透分配的域名和端口。接入信息只发给信任的被控端。"
        } else {
            "把中继节点给出的整行接入信息粘贴到输入框，点「接入中继」。上线后复制生成的连接码，交给主控端。主控端只需要连接码。"
        };
        if let Some(anchor) = layout
            .buttons
            .iter()
            .find(|b| b.kind == Kind::Help && b.group == 9)
            .map(|b| b.rect)
        {
            draw_tooltip(dc, anchor, "说明", text, pal, layout.dpi);
        }
    }
}

/// A text field: panel fill inside an ink frame.
pub fn draw_input(dc: HDC, input: RECT, pal: Palette, dpi: u32) {
    let _ = dpi;
    fill(dc, grow(input, 1), pal.ink);
    fill(dc, input, pal.panel);
}

/// Pressable blocks. One function so every shape in the app agrees.
fn draw_button(
    dc: HDC,
    b: &Button,
    hover: Option<(Action, u8)>,
    focus: Option<(Action, u8)>,
    motion: MotionFrame,
    dpi: u32,
    pal: Palette,
) {
    let p = |n| scale(n, dpi);
    let cut = p(8);
    let focused = focus == Some((b.action, b.group)) && b.enabled;
    let hovered = hover == Some((b.action, b.group)) && b.enabled;
    let cx = (b.rect.left + b.rect.right) / 2;
    let cy = (b.rect.top + b.rect.bottom) / 2;
    let chevron = |color: u32, dx: i32, dy: i32| {
        let pen = unsafe { CreatePen(PS_SOLID, p(2), COLORREF(color)) };
        unsafe {
            let old = SelectObject(dc, pen);
            let _ = MoveToEx(dc, cx + dx + p(3), cy + dy - p(6), None);
            let _ = LineTo(dc, cx + dx - p(3), cy + dy);
            let _ = LineTo(dc, cx + dx + p(3), cy + dy + p(6));
            SelectObject(dc, old);
            let _ = DeleteObject(pen);
        }
    };
    let label = |color: u32| {
        type_mixed(dc, b.rect, b.label, color, p(15), Face::Ui, Face::Bold, 0, DT_CENTER);
    };
    let menu_label = |color: u32| {
        let cell = rc(b.rect.left, b.rect.top, b.rect.right - p(26), b.rect.bottom);
        type_mixed(dc, cell, b.label, color, p(15), Face::Ui, Face::Bold, 0, DT_CENTER);
        caret(dc, b.rect.right - p(24), cy - p(2), p(4), color);
    };

    match b.kind {
        Kind::Switch => {
            // Square track and knob. On: accent track, ink knob. Off: chip
            // track, panel knob. The knob position carries the state as well
            // as the colour.
            let track = b.rect;
            clipped_corner(dc, track, cut, if b.on { pal.accent } else { pal.chip });
            outline(dc, track, cut, pal.ink, 1);
            let knob = p(20);
            let inset = p(7);
            let x = if b.on {
                track.right - inset - knob
            } else {
                track.left + inset
            };
            let y = (track.top + track.bottom - knob) / 2;
            fill(dc, rc(x, y, x + knob, y + knob), if b.on { pal.ink } else { pal.panel });
            if focused {
                outline(dc, grow(track, p(4)), 0, pal.trace, p(2));
            }
            return;
        }
        Kind::Segment | Kind::SegmentOn => {
            // Segmented choice: the selected segment is ink with reversed text.
            // No accent here; the accent belongs to navigation and main actions.
            let on = b.kind == Kind::SegmentOn;
            fill(dc, b.rect, if on { pal.ink } else { pal.panel });
            // The group's frame is drawn by its last segment, so the cut corner
            // belongs to the group rather than to each cell.
            if b.group == 2 {
                outline(dc, b.rect, cut, pal.ink, 1);
            } else {
                vline(dc, b.rect.right - 1, b.rect.top, b.rect.bottom, pal.ink);
                hline(dc, b.rect.left, b.rect.right, b.rect.top, pal.ink);
                hline(dc, b.rect.left, b.rect.right, b.rect.bottom - 1, pal.ink);
                vline(dc, b.rect.left, b.rect.top, b.rect.bottom, pal.ink);
            }
            type_mixed(
                dc,
                b.rect,
                b.label,
                if on { on_ink(pal) } else { pal.ink },
                p(14),
                Face::Ui,
                Face::Bold,
                0,
                DT_CENTER,
            );
            if focused {
                outline(dc, grow(b.rect, p(4)), 0, pal.trace, p(2));
            }
            return;
        }
        Kind::Back => {
            clipped_corner(dc, b.rect, cut, if hovered { pal.accent } else { pal.chip });
            chevron(if hovered { pal.on_accent } else { pal.ink }, 0, 0);
            if focused {
                outline(dc, grow(b.rect, p(3)), cut, pal.trace, p(2));
            }
            return;
        }
        Kind::Help => {
            // A circle with a question mark. Filled with the accent while its
            // note is open, so the open state is obvious.
            let colour = if hovered { pal.accent } else { pal.panel };
            let ring = if hovered { pal.ink } else { pal.ink2 };
            let pen = unsafe { CreatePen(PS_SOLID, p(2), COLORREF(ring)) };
            let brush = unsafe { CreateSolidBrush(COLORREF(colour)) };
            unsafe {
                let old_pen = SelectObject(dc, pen);
                let old_brush = SelectObject(dc, brush);
                let _ = Ellipse(dc, b.rect.left, b.rect.top, b.rect.right, b.rect.bottom);
                SelectObject(dc, old_brush);
                SelectObject(dc, old_pen);
                let _ = DeleteObject(pen);
                let _ = DeleteObject(brush);
            }
            // The question mark is drawn as a polyline so it matches the ring's
            // weight and needs no font coverage. The hook is five segments.
            let ink = pal.ink;
            let pen = unsafe { CreatePen(PS_SOLID, p(2), COLORREF(ink)) };
            let hook = [
                (cx - p(4), cy - p(4)),
                (cx - p(4), cy - p(7)),
                (cx - p(1), cy - p(9)),
                (cx + p(2), cy - p(9)),
                (cx + p(4), cy - p(6)),
                (cx + p(3), cy - p(3)),
                (cx, cy - p(1)),
                (cx, cy + p(2)),
            ];
            unsafe {
                let old = SelectObject(dc, pen);
                let _ = MoveToEx(dc, hook[0].0, hook[0].1, None);
                for (x, y) in hook.iter().skip(1) {
                    let _ = LineTo(dc, *x, *y);
                }
                SelectObject(dc, old);
                let _ = DeleteObject(pen);
            }
            // The dot.
            fill(dc, rc(cx - p(2), cy + p(5), cx + p(2), cy + p(9)), ink);
            if focused {
                outline(dc, grow(b.rect, p(5)), 0, pal.trace, p(2));
            }
            return;
        }
        _ => {}
    }

    let (base, ink) = match b.kind {
        Kind::Primary => (pal.accent, pal.on_accent),
        Kind::Bar => (pal.bar_chip, pal.bar_ink),
        _ => (pal.chip, pal.ink),
    };
    let wiped_ink = pal.on_accent;

    clipped_corner(dc, b.rect, cut, base);
    if b.kind == Kind::Menu {
        menu_label(ink);
    } else {
        label(ink);
    }
    if !b.enabled {
        // Disabled: hatch over the shape. The text stays readable.
        hatch(dc, b.rect, base, p(7));
    }
    if hovered && b.enabled {
        reveal(dc, b.rect, motion.hover_fill(b.action, b.group), 0, || {
            clipped_corner(dc, b.rect, cut, pal.accent);
            if b.kind == Kind::Menu {
                menu_label(wiped_ink);
            } else {
                label(wiped_ink);
            }
        });
    }
    if let Some(amount) = motion.press_band(b.action) {
        // The press answers with a short sweep along the bottom edge.
        let inset = p(3);
        let band = rc(
            b.rect.left + inset,
            b.rect.bottom - inset,
            b.rect.right - inset,
            b.rect.bottom,
        );
        let x = band.left + (((band.right - band.left + p(37)) as f32) * amount) as i32;
        let right = x.min(band.right);
        let left = (x - p(37)).max(band.left);
        if left < right {
            fill(
                dc,
                rc(left, band.top, right, band.bottom),
                if hovered { pal.ink } else { pal.accent },
            );
        }
    }
    if focused {
        outline(dc, grow(b.rect, p(3)), cut, pal.trace, p(2));
    }
}

/// Where the "disconnected" toast appears: centred under the command bar.
pub fn disconnect_toast_bounds(layout: &Layout) -> RECT {
    let p = |n| scale(n, layout.dpi);
    let x = layout.window.right / 2;
    let y = layout.header.bottom + p(STRIP_H + 20);
    rc(x - p(72), y, x + p(72), y + p(38))
}

pub fn disconnect_toast(dc: HDC, layout: &Layout) {
    let pal = palette();
    let rect = disconnect_toast_bounds(layout);
    fill(dc, rect, pal.ink);
    fill(
        dc,
        rc(rect.left, rect.top, rect.left + scale(6, layout.dpi), rect.bottom),
        pal.accent,
    );
    type_line(
        dc,
        rect,
        "已断开",
        on_ink(pal),
        scale(15, layout.dpi),
        Face::Bold,
        DT_CENTER,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(page: Page) -> AppState {
        let mut state = AppState::default();
        state.page = page;
        state.host_kind = crate::ui::HOST_KIND_LISTEN;
        state.host_session = Some((
            std::net::Ipv4Addr::new(192, 168, 1, 5),
            9000,
            std::sync::Arc::new(std::sync::Mutex::new("ABCD-EFGH-JKLM".into())),
        ));
        state.host_code = "RCR-AAAA-BBBB-CCCC".into();
        state.host_status = "等待连接 · 端口 9000".into();
        state
    }

    fn overlaps(a: RECT, b: RECT) -> bool {
        a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
    }

    /// Every pressable block must sit inside the window and must not overlap
    /// another one, on every page and at every supported window size.
    #[test]
    fn blocks_never_overlap_each_other_or_leave_the_window() {
        let sizes = [(990, 650), (700, 554), (1600, 1000), (2400, 1400)];
        for (w, h) in sizes {
            let window = rc(0, 0, w, h);
            for page in [
                Page::Home,
                Page::Settings,
                Page::RelayHost,
                Page::RelayNode,
                Page::Remote,
            ] {
                let mut s = state(page);
                if page == Page::Remote {
                    s.connected = true;
                }
                if page == Page::RelayNode {
                    s.relay.node_status = "正在监听 TCP 9100".into();
                }
                let layout = Layout::new(window, 96, &s);
                for (i, a) in layout.buttons.iter().enumerate() {
                    assert!(
                        a.rect.left >= 0
                            && a.rect.top >= 0
                            && a.rect.right <= w
                            && a.rect.bottom <= h,
                        "{page:?} {w}x{h}: {:?} leaves the window: {:?}",
                        a.action,
                        a.rect
                    );
                    for b in layout.buttons.iter().skip(i + 1) {
                        // Segments of one control share edges by design.
                        let same_group = matches!(
                            (a.kind, b.kind),
                            (Kind::Segment | Kind::SegmentOn, Kind::Segment | Kind::SegmentOn)
                        );
                        assert!(
                            !overlaps(a.rect, b.rect) || same_group,
                            "{page:?} {w}x{h}: {:?} {:?} overlaps {:?} {:?}",
                            a.action,
                            a.rect,
                            b.action,
                            b.rect
                        );
                    }
                }
            }
        }
    }

    /// The text of each settings row must not run under its control.
    #[test]
    fn settings_text_stays_clear_of_the_controls() {
        let window = rc(0, 0, 990, 650);
        let s = state(Page::Settings);
        let layout = Layout::new(window, 96, &s);
        let p = |n| scale(n, 96);
        for (index, row) in layout.settings_rows.iter().enumerate() {
            let text_right = row.right - p(20 + 420);
            let text = rc(row.left + p(52), row.top + p(12), text_right, row.bottom - p(8));
            for b in &layout.buttons {
                if b.rect.top < row.top || b.rect.bottom > row.bottom {
                    continue;
                }
                assert!(
                    !overlaps(text, b.rect),
                    "row {index}: text {:?} runs under {:?} {:?}",
                    text,
                    b.action,
                    b.rect
                );
            }
        }
    }

    /// The home panels must not overlap the command bar or each other, and the
    /// message strip must sit below both.
    #[test]
    fn home_panels_are_separate_and_below_the_bar() {
        for (w, h) in [(990, 650), (700, 554), (1600, 1000)] {
            let window = rc(0, 0, w, h);
            let layout = Layout::new(window, 96, &state(Page::Home));
            let [guest, host] = layout.panels;
            assert!(!overlaps(guest, host), "{w}x{h}: panels overlap");
            assert!(guest.top >= layout.header.bottom, "{w}x{h}: panel under the bar");
            assert!(guest.right <= host.left, "{w}x{h}: left panel crosses the split");
            assert!(layout.notice.top >= guest.bottom, "{w}x{h}: strip over the panels");
            assert!(guest.bottom <= h, "{w}x{h}: panel leaves the window");
            // The input and its buttons stay inside the left panel.
            assert!(layout.input.left >= guest.left && layout.input.right <= guest.right);
            assert!(layout.input.bottom <= guest.bottom);
            for b in &layout.buttons {
                if b.rect.top > guest.top && b.rect.left < guest.right {
                    assert!(
                        b.rect.right <= guest.right && b.rect.bottom <= guest.bottom,
                        "{w}x{h}: {:?} leaves the left panel",
                        b.action
                    );
                }
            }
        }
    }

    /// The relay form's field, label and actions must not collide.
    #[test]
    fn relay_fields_leave_room_for_their_labels_and_actions() {
        let window = rc(0, 0, 990, 650);
        for page in [Page::RelayHost, Page::RelayNode] {
            let layout = Layout::new(window, 96, &state(page));
            let p = |n| scale(n, 96);
            let fields: Vec<RECT> = layout.relay_inputs.iter().flatten().copied().collect();
            assert!(!fields.is_empty(), "{page:?}: no field");
            let top = fields.iter().map(|r| r.top).min().unwrap();
            // The label band above each field is 22px tall and must be clear of
            // the title block, which ends 18 + 40 px below the panel top.
            let title_bottom = layout.relay_panel.top + p(58);
            assert!(
                top - p(30) >= title_bottom,
                "{page:?}: label band {:?} runs into the title ending at {title_bottom}",
                top - p(30)
            );
            // The actions sit below the field, the note below the actions.
            let field_bottom = fields.iter().map(|r| r.bottom).max().unwrap();
            for b in &layout.buttons {
                let in_form = b.rect.top > layout.relay_panel.top
                    && b.kind != Kind::Help
                    && b.action != Action::Back;
                if in_form {
                    assert!(
                        b.rect.top >= field_bottom,
                        "{page:?}: {:?} at {:?} sits on the field",
                        b.action,
                        b.rect
                    );
                    assert!(
                        b.rect.bottom <= layout.relay_note.top,
                        "{page:?}: {:?} runs into the note",
                        b.action
                    );
                }
            }
            assert!(layout.relay_note.bottom <= window.bottom);
        }
    }

    /// The note panel for a settings row must fit under the rows.
    #[test]
    fn settings_note_fits_under_the_rows() {
        for (w, h) in [(990, 650), (700, 554), (1600, 1000)] {
            let window = rc(0, 0, w, h);
            let layout = Layout::new(window, 96, &state(Page::Settings));
            let last = layout.settings_rows[4];
            assert!(layout.note.top >= last.bottom, "{w}x{h}: note over the rows");
            assert!(layout.note.bottom <= h, "{w}x{h}: note leaves the window");
        }
    }

    /// The back button must not sit on the title of a relay page.
    #[test]
    fn relay_back_button_clears_the_title() {
        let window = rc(0, 0, 990, 650);
        for page in [Page::RelayHost, Page::RelayNode] {
            let layout = Layout::new(window, 96, &state(page));
            let back = layout
                .buttons
                .iter()
                .find(|b| b.action == Action::Back)
                .expect("back button");
            assert!(
                back.rect.bottom <= layout.relay_panel.top,
                "{page:?}: back button {:?} overlaps the title block starting at {}",
                back.rect,
                layout.relay_panel.top
            );
        }
    }

    /// Hovering one block must not light up any other block. Blocks that share
    /// an action are told apart by their group.
    #[test]
    fn hovering_one_block_lights_only_that_block() {
        let window = rc(0, 0, 990, 650);
        let s = state(Page::Settings);
        let layout = Layout::new(window, 96, &s);
        for b in &layout.buttons {
            if !b.enabled {
                continue;
            }
            let target = (b.action, b.group);
            let lit = layout
                .buttons
                .iter()
                .filter(|other| {
                    other.enabled
                        && motion_hover_matches(target, other.action, other.group)
                })
                .count();
            assert_eq!(
                lit, 1,
                "hovering {:?} group {} lit {lit} blocks",
                b.action, b.group
            );
        }
    }

    /// The same rule as the drawing code: a block is hovered when both its
    /// action and its group match the pointer's block.
    fn motion_hover_matches(target: (Action, u8), action: Action, group: u8) -> bool {
        target == (action, group)
    }

    /// The block under a point is exactly one block, and every block can be
    /// reached by the pointer.
    #[test]
    fn the_pointer_reaches_exactly_one_block() {
        let window = rc(0, 0, 990, 650);
        for page in [Page::Home, Page::Settings, Page::RelayHost, Page::RelayNode] {
            let mut s = state(page);
                let layout = Layout::new(window, 96, &s);
            for b in &layout.buttons {
                if !b.enabled {
                    continue;
                }
                let centre = ((b.rect.left + b.rect.right) / 2, (b.rect.top + b.rect.bottom) / 2);
                let hit = layout.block_at(centre);
                assert_eq!(
                    hit,
                    Some((b.action, b.group)),
                    "{page:?}: centre of {:?} group {} resolved to {:?}",
                    b.action,
                    b.group,
                    hit
                );
            }
        }
    }

    /// With the figures moved to the overlay, the bar holds entries only. They
    /// must fit side by side without overlapping or leaving the window.
    #[test]
    fn session_entries_fit_in_the_bar() {
        for (w, h) in [(990, 650), (1600, 1000), (2400, 1400), (700, 554)] {
            let window = rc(0, 0, w, h);
            let mut s = state(Page::Remote);
            s.connected = true;
            s.session_bar = true;
            let layout = Layout::new(window, 96, &s);
            let mut previous: Option<RECT> = None;
            for b in &layout.buttons {
                assert!(
                    b.rect.right <= w && b.rect.left >= 0,
                    "{w}x{h}: {:?} at {:?} leaves the bar",
                    b.action,
                    b.rect
                );
                if let Some(last) = previous {
                    assert!(
                        b.rect.left >= last.right,
                        "{w}x{h}: {:?} at {:?} overlaps the entry before it ending at {}",
                        b.action,
                        b.rect,
                        last.right
                    );
                }
                previous = Some(b.rect);
            }
        }
    }

    /// The preset chips must carry their real limits. A limit does not fit in a
    /// byte, so the label is looked up by position; this holds that lookup.
    #[test]
    fn preset_chips_show_their_real_limits() {
        let labels: Vec<String> = (0..7).map(|i| rcremote::rate::preset_label(preset_kbps(i))).collect();
        assert_eq!(
            labels,
            vec!["2 Mbps", "5 Mbps", "10 Mbps", "20 Mbps", "50 Mbps", "100 Mbps", "不限"]
        );
        // The hundred megabit preset the request asked for is present.
        assert!(labels.iter().any(|l| l == "100 Mbps"));
    }

    /// Every control of the rate panel must sit inside the panel's frame, so
    /// none of them is clipped by it.
    #[test]
    fn rate_panel_controls_stay_inside_the_panel() {
        for (w, h) in [(990, 650), (1600, 1000), (2400, 1400)] {
            let window = rc(0, 0, w, h);
            let mut s = state(Page::Remote);
            s.connected = true;
            s.session_bar = true;
            s.rate_panel = true;
            let layout = Layout::new(window, 96, &s);
            let panel = layout.rate_panel;
            assert!(panel.right <= w && panel.bottom <= h, "{w}x{h}: panel leaves the window");
            let mut seen = 0;
            for b in &layout.buttons {
                let inside = b.rect.left >= panel.left
                    && b.rect.right <= panel.right
                    && b.rect.top >= panel.top
                    && b.rect.bottom <= panel.bottom;
                let belongs = matches!(
                    b.action,
                    Action::BandwidthSlider
                        | Action::BandwidthPreset
                        | Action::BandwidthUp
                        | Action::BandwidthDown
                );
                if belongs {
                    seen += 1;
                    assert!(
                        inside,
                        "{w}x{h}: {:?} at {:?} is outside the panel {:?}",
                        b.action, b.rect, panel
                    );
                }
            }
            // The slider, two step buttons and seven presets.
            assert_eq!(seen, 10, "{w}x{h}: expected 10 controls, found {seen}");
        }
    }

    /// The overlay sits in the bottom right corner, inside the window, and does
    /// not cover the bar.
    #[test]
    fn the_overlay_stays_in_the_corner_and_clear_of_the_bar() {
        for (w, h) in [(990, 650), (1600, 1000), (700, 554)] {
            let window = rc(0, 0, w, h);
            let mut s = state(Page::Remote);
            s.connected = true;
            let layout = Layout::new(window, 96, &s);
            let p = |n| scale(n, 96);
            let plate_w = p(76 + 200 + 24);
            let plate_h = p(20 * 8 + 24);
            let plate = rc(w - plate_w - p(16), h - plate_h - p(16), w - p(16), h - p(16));
            assert!(plate.left >= 0 && plate.top >= layout.header.bottom, "{w}x{h}: over the bar");
            assert!(plate.right <= w && plate.bottom <= h, "{w}x{h}: leaves the window");
        }
    }

    /// The explanation for a router that will not open a port must sit under
    /// both panels, clear of every route row and every button.
    #[test]
    fn public_explanation_clears_the_panels_and_the_buttons() {
        for (w, h) in [(990, 650), (700, 554), (1600, 1000)] {
            let window = rc(0, 0, w, h);
            let layout = Layout::new(window, 96, &state(Page::Home));
            let p = |n| scale(n, 96);
            let panel = rc(
                layout.panels[0].left,
                layout.panels[1].bottom + p(10),
                layout.panels[1].right,
                layout.panels[1].bottom + p(10 + 58),
            );
            assert!(panel.top >= layout.panels[1].bottom, "{w}x{h}: over the panel");
            assert!(panel.bottom <= h, "{w}x{h}: leaves the window");
            for b in &layout.buttons {
                assert!(
                    !overlaps(panel, b.rect),
                    "{w}x{h}: explanation overlaps {:?} {:?}",
                    b.action,
                    b.rect
                );
            }
        }
    }

    /// A click on any block resolves to that block.
    #[test]
    fn every_block_is_reachable_by_a_click_at_its_centre() {
        let window = rc(0, 0, 990, 650);
        for page in [Page::Home, Page::Settings, Page::RelayHost, Page::RelayNode] {
            let mut s = state(page);
                let layout = Layout::new(window, 96, &s);
            for b in &layout.buttons {
                if !b.enabled {
                    continue;
                }
                let centre = ((b.rect.left + b.rect.right) / 2, (b.rect.top + b.rect.bottom) / 2);
                let hit = layout.hit(centre);
                let expected = Some(b.action);
                assert_eq!(
                    hit, expected,
                    "{page:?}: centre of {:?} {:?} resolved to {:?}",
                    b.action, b.rect, hit
                );
            }
        }
    }
}
