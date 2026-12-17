//! Drawing for the home screen, settings, and relay pages.
//!
//! Home and the session chrome are a console: a dark command bar, then paper.
//! Settings and the relay pages are reading screens: quiet rows split by
//! hairlines.
//!
//! Rules that hold everywhere: one accent, used only as a fill under ink text;
//! a shape with one corner cut is pressable and nothing else is; hairlines
//! split sections instead of cards; every figure on screen is a real value.
//! Explanations are hidden behind a disclosure, never set in small grey text.

use super::layout::{scale, Action, Button, Kind, Layout, Page, SettingRow, BUTTON_H, FIELD_H};
use super::motion::{progress, MotionFrame};
use super::state::{Snapshot, HOST_KIND_LISTEN};
use super::theme::*;
use super::state::{PublicStatus, SettingsPlatform, UpdateStatus};
use crate::tr;

/// Draws the chrome for the current page. The remote picture itself is painted
/// by the caller before this runs.
pub fn chrome(
    dc: &Canvas,
    layout: &Layout,
    state: &Snapshot,
    hover: Option<(Action, u8)>,
    focus: Option<(Action, u8)>,
    motion: MotionFrame,
    account_left: i32,
) {
    let pal = palette();
    let w = layout.window.right;

    let h = layout.window.bottom;
    let (hover, focus) = layout.interaction.as_ref()
        .map_or((hover, focus), |feedback| (feedback.hover, feedback.focus));
    dc.fill(rc(0, 0, w, h), pal.paper);
    draw_bar(dc, layout, hover, focus, motion, pal, account_left);

    let y = layout.header.bottom;
    if layout.style == ThemeStyle::Endfield {
        for (left, right, fill) in [
            (0, w / 3, MAGENTA),
            (w / 3, 2 * w / 3, pal.accent),
            (2 * w / 3, w, MINT),
        ] {
            dc.fill(rc(left, y, right, y + STRIP_H), fill);
        }
    } else {
        dc.hline(0, w, y, pal.rule);
    }

    match layout.page {
        Page::Settings => draw_settings(dc, layout, state, hover, focus, motion, pal),
        Page::Organization | Page::Account => {}
        Page::RelayHost | Page::RelayNode => {
            draw_relay(dc, layout, state, hover, focus, motion, pal)
        }
        _ if !state.organization_home => draw_home(dc, layout, state, hover, focus, motion, pal),
        _ => {}
    }
}

/// The command bar: application icon, title, current page, version and actions.
fn draw_bar(
    dc: &Canvas,
    layout: &Layout,
    hover: Option<(Action, u8)>,
    focus: Option<(Action, u8)>,
    motion: MotionFrame,
    pal: Palette,
    account_left: i32,
) {
    let p = |n| scale(n, layout.dpi);
    let w = layout.window.right;
    let bottom = layout.header.bottom;
    dc.fill(rc(0, 0, w, bottom), pal.bar);

    if layout.style == ThemeStyle::Apple {
        let back = layout.buttons.iter().find(|b| b.action == Action::Back);
        let mut x = back.map_or(20, |b| b.rect.right + 8);
        if layout.home() {
            let side = 28;
            let top = (bottom - side) / 2;
            dc.app_icon(rc(x, top, x + side, top + side));
            x += side + 8;
        }
        let end = account_left - 12;
        let title = if layout.home() { "RCRemote" } else { layout.crumb };
        dc.type_line(rc(x, 0, end, bottom), title, pal.bar_ink, 20, Face::Bold, Align::Left);
        let version = format!("v{}", rcremote::VERSION_STR);
        let start = x + dc.text_width(title, 20, Face::Bold) + 12;
        if end - start >= dc.text_width(&version, 14, Face::Body) {
            dc.type_line(rc(start, 0, end, bottom), &version, pal.bar_ink2, 14, Face::Body, Align::Right);
        }
        if let Some(b) = back {
            draw_button(dc, b, hover, focus, motion, layout, pal);
        }
        return;
    }

    let back = layout.buttons.iter().find(|b| b.action == Action::Back);
    let start = p(32);
    let mark_start = if let Some(b) = back {
        draw_button(dc, b, hover, focus, motion, layout, pal);
        b.rect.right + p(14)
    } else {
        let side = p(32);
        let top = (bottom - side) / 2;
        dc.app_icon(rc(start, top, start + side, top + side));
        start + side + p(12)
    };
    let word = "RCREMOTE";
    let word_end = mark_start + dc.text_width(word, p(21), Face::Wordmark);
    dc.type_line(rc(mark_start, 0, word_end + p(4), bottom), word, pal.bar_ink,
        p(21), Face::Wordmark, Align::Left);
    let divider = word_end + p(18);
    dc.vline(divider, bottom / 2 - p(10), bottom / 2 + p(10), pal.bar_ink2);
    let x = divider + p(18);
    let end = account_left - p(14);
    let label_w = dc.text_width(layout.crumb, p(16), Face::Bold);
    dc.type_line(rc(x, 0, end, bottom), layout.crumb, pal.bar_ink, p(16), Face::Bold, Align::Left);
    let span = (label_w as f32 * progress(motion.scene_ms, 0, 240)) as i32;
    dc.fill(rc(x, bottom - p(4), x + span.max(1), bottom), pal.accent);
    let version = format!("v{}", rcremote::VERSION_STR);
    if end - x - label_w >= dc.text_width(&version, p(15), Face::Field) + p(24) {
        dc.type_line(rc(x + label_w + p(12), 0, end, bottom), &version,
            pal.bar_ink2, p(15), Face::Field, Align::Right);
    }
}

/// Two linked displays anchor the connection form. Only the connecting
/// stroke moves on entry. No editor or label moves with it.
fn draw_link(dc: &Canvas, right: i32, top: i32, dpi: u32, motion: MotionFrame, pal: Palette) {
    let p = |n| scale(n, dpi);
    let screen = |x: i32, y: i32, edge: u32| {
        let r = rc(x, y, x + p(47), y + p(30));
        dc.fill(r, pal.bar);
        dc.outline(r, 0, edge, p(2));
        dc.fill(rc(x + p(22), r.bottom, x + p(25), r.bottom + p(6)), edge);
        dc.fill(rc(x + p(12), r.bottom + p(5), x + p(35), r.bottom + p(7)), edge);
    };
    screen(right - p(47), top, MINT);
    screen(right - p(78), top + p(17), ICE);
    let dx = ((1.0 - progress(motion.scene_ms, 0, 240)) * p(7) as f32) as i32;
    let x = right - p(47) - dx;
    let y = top + p(26);
    dc.polyline(&[(x - p(15), y + p(13)), (x, y), (x - p(12), y)], pal.accent, p(3));
    dc.polyline(&[(x, y), (x, y + p(12))], pal.accent, p(3));
}

/// Keep the controller's action visually distinct from local access.
fn draw_home(
    dc: &Canvas,
    layout: &Layout,
    state: &Snapshot,
    hover: Option<(Action, u8)>,
    focus: Option<(Action, u8)>,
    motion: MotionFrame,
    pal: Palette,
) {
    let p = |n| scale(n, layout.dpi);
    let [guest, host] = layout.panels;
    let connecting = state.connecting;

    dc.fill(guest, pal.bar);
    dc.frame(guest, pal.bar_rule);
    dc.fill(host, pal.panel);
    dc.frame(host, pal.rule);
    if layout.style == ThemeStyle::Endfield {
        for (panel, mark) in [(guest, ICE), (host, MINT)] {
            dc.fill(rc(panel.left, panel.top + p(28), panel.left + p(6), panel.top + p(72)), mark);
        }
    }
    let x = guest.left + p(28);
    let end = guest.right - p(28);
    let title = tr!("连接远端设备", "Connect to a Device");
    let title_size = p(29);
    let room = end - x - dc.text_width(title, title_size, Face::Bold);
    if room >= p(94) {
        draw_link(dc, end, guest.top + p(24), layout.dpi, motion, pal);
    }
    dc.type_line(rc(x, guest.top + p(22), end, guest.top + p(78)),
        title, pal.bar_ink, title_size, Face::Bold, Align::Left);
    dc.type_line(rc(x, guest.top + p(86), end, guest.top + p(116)),
        tr!("对方的连接码", "Connection Code"), ICE, p(16), Face::Bold, Align::Left);
    draw_input(dc, layout.input, pal, layout.dpi);
    for b in &layout.buttons {
        if b.rect.left < guest.right && b.rect.top > guest.top {
            draw_button(dc, b, hover, focus, motion, layout, pal);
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
        dc.segment_bar(bar, phase, pal.accent, pal.chip);
    }
    let connect_bottom = layout.buttons.iter().find(|b| matches!(b.action, Action::Connect | Action::CancelConnect))
        .map_or(guest.top, |b| b.rect.bottom);
    for (index, text) in state.preview.iter().enumerate() {
        let top = connect_bottom + 4 + p(27) * index as i32;
        if top + p(24) > guest.bottom { break; }
        draw_status_line(
            dc,
            rc(guest.left + p(28), top, guest.right - p(28), top + p(24)),
            text,
            pal,
            p(14),
        );
    }
    // Right panel: this machine's remote access, one row per route.
    {
        let x = host.left + p(28);
        let end = host.right - p(28);
        if let Some(status) = &state.controller {
            draw_status_line(
                dc,
                rc(x, host.top + p(90), end, host.top + p(114)),
                &format!("{} · {status}", tr!("正在被控制", "Under remote control")),
                Palette { bar: AMBER, bar_ink: INK, accent: INK, ..pal },
                p(14),
            );
        }
        dc.type_line(
            rc(x, host.top + p(22), end, host.top + p(78)),
            tr!("本机远程访问", "Remote Access"),
            pal.ink,
            p(29),
            Face::Bold,
            Align::Left,
        );

        let port = state.host_address.map(|address| address.port());
        let row_top = host.top + p(116);
        let route = |y: i32, name: &str, status: &str, live: bool, status_line: Option<RECT>| {
            let text_right = layout.buttons.iter().filter(|b| b.rect.top == y && b.rect.left >= host.left)
                .map(|b| b.rect.left - 4).min().unwrap_or(end);
            // State mark: filled when in effect, outlined when not. The fill
            // carries the state, so it does not rely on colour alone.
            let mark = rc(x, y + p(9), x + p(11), y + p(21));
            if live {
                dc.fill(mark, pal.online());
                dc.fill(grow(mark, -p(2)), MINT);
            } else {
                dc.frame(mark, pal.ink2);
            }
            let text_left = x + p(22);
            dc.type_line(
                rc(text_left, y, text_right, y + p(26)),
                name,
                pal.ink,
                p(17),
                Face::Bold,
                Align::Left,
            );
            dc.type_mixed(
                status_line.unwrap_or_else(|| rc(text_left, y + p(24), text_right, y + p(46))),
                status,
                if live { pal.online() } else { pal.ink2 },
                p(15),
                tr!(Face::Field, Face::Note),
                Face::Note,
                0,
                Align::Left,
            );
            dc.hline(x, end, status_line.map_or(y + p(50), |line| line.bottom + p(2)), pal.rule);
        };
        let lan_live = state.host_kind == HOST_KIND_LISTEN;
        let lan_status = match (lan_live, port) {
            #[cfg(target_os = "macos")]
            (false, _) if state.macos_host && state.relay_registration.is_some() => tr!("未开启", "Off").to_owned(),
            #[cfg(target_os = "macos")]
            (true, _) if state.macos_host => state.host_status.clone(),
            (true, Some(port)) => tr!(format!("正在监听 UDP {port}"), format!("Listening on UDP {port}")),
            _ => state.host_status.clone(),
        };
        route(row_top, tr!("局域网直连", "LAN Direct"), &lan_status, lan_live, None);
        let row_step = super::layout::home_row_step(layout.dpi);
        let (public_label, public_live) = match (state.settings_platform, &state.public_status) {
            #[cfg(target_os = "macos")]
            (SettingsPlatform::MacOS, _) if state.macos_host => (tr!("可使用自建中继跨网连接", "Use a relay across networks").to_owned(), false),
            (SettingsPlatform::Linux | SettingsPlatform::MacOS, _) => {
                (tr!("此版本仅支持主控，无法接受公网直连", "Controller only · cannot host").to_owned(), false)
            }
            (_, PublicStatus::Open) => {
                let address = state.public_address.map_or_else(
                    || tr!("已开放", "Open").to_owned(),
                    |address| tr!(format!("已开放 · {address}"), address.to_string()),
                );
                (address, true)
            }
            (_, PublicStatus::Working) => (tr!("正在请路由器开放端口", "Opening port…").to_owned(), false),
            (_, PublicStatus::Unavailable(_)) => {
                (tr!("路由器不支持自动开放", "Auto-forwarding failed").to_owned(), false)
            }
            (_, PublicStatus::Closed) => (tr!("未开启", "Off").to_owned(), false),
        };
        route(
            row_top + 2 * row_step,
            tr!("公网直连", "Public Direct"),
            &public_label,
            public_live,
            layout.public_address_line,
        );
    }
    for b in &layout.buttons {
        if b.rect.left >= host.left && b.rect.top > host.top {
            draw_button(dc, b, hover, focus, motion, layout, pal);
        }
    }

    if let PublicStatus::Unavailable(reason) = &state.public_status {
        // The explanation takes the whole width under both panels, where it
        // cannot cover a route row or a button.
        let panel = rc(
            layout.panels[0].left,
            layout.panels[1].bottom + p(10),
            layout.panels[1].right,
            layout.panels[1].bottom + p(10 + 58),
        );
        dc.fill(panel, pal.panel);
        dc.frame(panel, pal.ink);
        dc.fill(
            rc(panel.left, panel.top, panel.left + p(6), panel.bottom),
            pal.accent,
        );
        dc.type_block(
            rc(
                panel.left + p(18),
                panel.top + p(8),
                panel.right - p(14),
                panel.bottom - p(8),
            ),
            &tr!(
                format!("路由器没有自动开放端口：{reason}。可在路由器里把公网 UDP 端口转发到本机监听端口，或改用中继。"),
                format!("Could not open a port automatically: {reason}. Forward a public UDP port to this device's listening port or use a relay."),
            ),
            pal.ink,
            p(14),
            Face::Body,
        );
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

fn draw_status_line(dc: &Canvas, rect: RECT, text: &str, pal: Palette, size: i32) {
    let edge = (size / 3).max(2);
    dc.fill(rect, pal.bar);
    dc.fill(rc(rect.left, rect.top, rect.left + edge, rect.bottom), pal.accent);
    dc.type_line(
        rc(rect.left + edge * 3, rect.top, rect.right - edge, rect.bottom),
        text,
        pal.bar_ink,
        size,
        Face::Bold,
        Align::Left,
    );
}

/// Settings: rows split by hairlines. Each row has a name, a control, and a
/// disclosure that reveals the explanation. Nothing is set in small grey text.
fn draw_settings(
    dc: &Canvas,
    layout: &Layout,
    state: &Snapshot,
    hover: Option<(Action, u8)>,
    focus: Option<(Action, u8)>,
    motion: MotionFrame,
    pal: Palette,
) {
    let p = |n| scale(n, layout.dpi);
    let version = tr!(
        format!("软件更新 · V{}", rcremote::VERSION_STR),
        format!("App Update · v{}", rcremote::VERSION_STR),
    );
    let labels = [
        tr!("开机自启", "Start at Login"),
        tr!("自动检查更新", "Auto-check Updates"),
        &version,
        tr!("中继", "Relay"),
        tr!("外观", "Appearance"),
        tr!("关闭窗口时", "On Window Close"),
        tr!("语言", "Language"),
        super::diagnostic_settings::label(),
        tr!("UAC 安全桌面", "UAC Secure Desktop"),
    ];
    let windows = state.settings_platform == SettingsPlatform::Windows;
    let update_status = state.update_status.label();

    for (setting, row) in layout.settings_entries() {
        let title = labels[setting as usize];
        let value = match setting {
            SettingRow::Diagnostics => super::diagnostic_settings::status(),
            SettingRow::Startup if windows => state.startup.label(),
            SettingRow::Startup => tr!("此版本不支持", "Unavailable in this build"),
            SettingRow::AutoUpdate if state.update_status == UpdateStatus::Unsupported => {
                tr!("此版本不支持", "Unavailable in this build")
            }
            SettingRow::AutoUpdate if state.auto_update => tr!("已开启", "On"),
            SettingRow::AutoUpdate => tr!("已关闭", "Off"),
            SettingRow::Update => &update_status,
            SettingRow::Relay => match &state.relay_registration {
                Some(registration) if registration.code.is_some() => tr!("已上线", "Online"),
                Some(_) => tr!("正在接入", "Connecting…"),
                None => tr!("未接入", "Offline"),
            },
            SettingRow::Close if !windows => tr!("直接退出 · 不可更改", "Always Quit"),
            SettingRow::Close | SettingRow::Appearance | SettingRow::Language => "",
            SettingRow::SecureDesktop => {
                #[cfg(windows)]
                { super::secure_desktop_settings::status() }
                #[cfg(not(windows))]
                { "" }
            }
        };
        {
            let active = hover.or(focus).is_some_and(|key| layout.buttons.iter().any(|b|
                key == (b.action, b.group) && b.rect.top >= row.top && b.rect.bottom <= row.bottom));
            if active && layout.style == ThemeStyle::Endfield {
                dc.fill(row, pal.link_surface());
                dc.fill(rc(row.left, row.top + p(6), row.left + p(4), row.bottom - p(6)), pal.trace);
            }
            let help = layout.buttons.iter().find(|b| b.kind == Kind::Help && b.group == setting as u8);
            if layout.style == ThemeStyle::Apple {
                let end = help.map_or(row.right, |b| b.rect.left - 4);
                let x = row.left + 8;
                if !value.is_empty() {
                    let mid = row.top + row.height() / 2;
                    dc.type_line(rc(x, mid - 21, end, mid + 1), title, pal.ink, 16, Face::Bold, Align::Left);
                    dc.type_line(rc(x, mid + 1, end, mid + 21), value, pal.ink2, 14, Face::Body, Align::Left);
                } else {
                    dc.type_line(rc(x, row.top, end, row.bottom), title, pal.ink, 16, Face::Bold, Align::Left);
                }
                if setting != SettingRow::Close {
                    dc.hline(x, row.right - 8, row.bottom - 1, pal.rule);
                }
                continue;
            }
            let text_left = row.left + p(18);
            let text_right = help.map_or(row.right - p(20), |button| button.rect.left - p(12));
            let title_bottom = if value.is_empty() {
                row.bottom
            } else {
                row.top + row.height() / 2 + p(2)
            };
            dc.type_line(
                rc(text_left, row.top + p(2), text_right, title_bottom),
                title,
                pal.ink,
                p(17),
                Face::Bold,
                Align::Left,
            );
            dc.type_line(
                rc(text_left, title_bottom, text_right, row.bottom - p(3)),
                value,
                if setting == SettingRow::Relay && state.relay_registration.as_ref().is_some_and(|r| r.code.is_some()) {
                    pal.online()
                } else {
                    pal.link()
                },
                p(15),
                Face::Bold,
                Align::Left,
            );
            dc.hline(row.left, row.right, row.bottom - 1, pal.rule);
        }
    }

    for b in &layout.buttons {
        if b.rect.top > layout.header.bottom {
            draw_button(dc, b, hover, focus, motion, layout, pal);
        }
    }

    let note = match hover.or(focus) {
        Some((Action::ToggleDiagnosticOptOut, _)) => Some(SettingRow::Diagnostics as u8),
        Some((Action::ToggleNote, index)) => Some(index),
        _ => None,
    };
    if let Some((setting, anchor)) = note.and_then(|group| {
        let (setting, _) = layout.settings_entries().find(|(setting, _)| *setting as u8 == group)?;
        let help = layout.buttons.iter().find(|b| b.kind == Kind::Help && b.group == group)?;
        // Both hover targets share the help button's anchor so the panel stays
        // clear of the switch when the pointer moves between the two controls.
        Some((setting, help.rect))
    }) {
        let help = setting_note(setting, state);
        #[cfg(windows)]
        if windows && setting == SettingRow::Update {
            use super::hardware_encoder_settings;
            let details = format!(
                "{help}\n\n{}\n{}\n\n{}",
                hardware_encoder_settings::title(),
                hardware_encoder_settings::details(),
                tr!("点击此问号可打开硬件验证。", "Click this help icon to open hardware verification."),
            );
            draw_tooltip(dc, anchor, labels[setting as usize], &details, pal, layout);
            return;
        }
        draw_tooltip(dc, anchor, labels[setting as usize], help, pal, layout);
    }
}

/// The explanation as a floating panel beside the block it belongs to. It
/// opens to the left of the button so it covers the row's text, never the
/// controls on the right. Drawn after everything else so it sits on top.
fn draw_tooltip(dc: &Canvas, anchor: RECT, title: &str, text: &str, pal: Palette, layout: &Layout) {
    let surface = dc.width();
    let apple = layout.style == ThemeStyle::Apple;
    let p = |n| if apple { n } else { scale(n, layout.dpi) };
    let width = p(340).min(surface - p(24));
    let height = p(34) + dc.block_height(text, width - p(32), p(14), Face::Body) + p(12);
    let gap = p(12);
    let fits_left = anchor.left >= width + gap * 2;
    let fits_right = anchor.right + width + gap * 2 <= surface;
    let left = if fits_left { anchor.left - gap - width } else if fits_right { anchor.right + gap }
        else { ((anchor.left + anchor.right - width) / 2).clamp(gap, (surface - width - gap).max(gap)) };
    let top = if fits_left || fits_right { (anchor.top + anchor.bottom - height) / 2 }
        else if anchor.top >= height + gap * 2 { anchor.top - gap - height } else { anchor.bottom + gap };
    let top = top.clamp(gap, (layout.window.bottom - gap - height).max(gap));
    let panel = rc(left, top, left + width, top + height);
    dc.popover(panel, pal);
    dc.type_line(
        rc(
            panel.left + p(16),
            panel.top + p(8),
            panel.right - p(14),
            panel.top + p(32),
        ),
        title,
        pal.ink,
        p(15),
        Face::Bold,
        Align::Left,
    );
    dc.type_block(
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

/// The explanation shown for one settings row.
fn setting_note(setting: SettingRow, state: &Snapshot) -> &'static str {
    use SettingRow::*;
    if state.settings_platform != SettingsPlatform::Windows {
        match setting {
            Startup => return tr!(
                "此平台的 RCRemote 不支持设置开机自启。请手动打开应用。",
                "Open RCRemote manually on this platform.",
            ),
            AutoUpdate | Update if state.update_status == UpdateStatus::Unsupported => {
                return tr!(
                    "此版本不支持在应用内检查或安装更新。请到 RCRemote 的 GitHub Releases 页面下载新版。",
                    "Download updates for this build from the RCRemote GitHub Releases page.",
                );
            }
            Appearance if state.settings_platform == SettingsPlatform::MacOS => {
                return tr!(
                    "跟随系统时，外观随 macOS 的深浅色设置变化。也可以固定为浅色或深色。",
                    "System follows the macOS appearance. Choose Light or Dark to set it manually.",
                );
            }
            Appearance => return tr!(
                "跟随系统时，使用 Linux 桌面环境提供的深浅色设置。也可以固定为浅色或深色。",
                "System follows the Linux desktop appearance. Choose Light or Dark to set it manually.",
            ),
            Close => return tr!(
                "此平台关闭主窗口时会直接退出。此版本不支持更改关闭行为或最小化到托盘。",
                "Closing the main window quits RCRemote on this platform.",
            ),
            _ => {}
        }
    }
    match setting {
        Startup => tr!(
            "开启后，登录 Windows 时自动打开 RCRemote。关闭后需要手动打开。",
            "Open RCRemote automatically when you sign in to Windows.",
        ),
        AutoUpdate => tr!(
            "开启后，启动时及运行期间每隔 4 小时从 GitHub 检查更新。关闭后仍可手动检查。确认更新后将自动安装并重启客户端。",
            "Check GitHub for updates at startup and every 4 hours. You can also check manually. Confirm the update to download, install and restart RCRemote.",
        ),
        Update => tr!(
            "发现新版本后可查看更新并确认下载。下载完成后自动安装并重启。若更新失败，可选择「下载安装包」手动安装。",
            "Review the new release and confirm the download. Setup starts automatically. If the update fails, use Get Setup to download the installer.",
        ),
        Relay => tr!(
            "在「中继接入」中粘贴节点提供的接入信息以获取跨网连接码，或选择「运行中继」在本机启动节点。",
            "Choose Relay Access to paste an invitation and get a connection code, or choose Run Relay to start a node on this device.",
        ),
        Appearance => tr!(
            "跟随系统时，外观随 Windows 的深浅色设置变化。也可以固定为浅色或深色。",
            "System follows the Windows appearance. Choose Light or Dark to set it manually.",
        ),
        Close => tr!(
            "点 × 时：每次询问、缩到托盘继续接受连接，或者直接退出。",
            "When you close the window, ask what to do, keep accepting connections in the system tray, or quit.",
        ),
        Diagnostics => super::diagnostic_settings::help(),
        SecureDesktop => tr!("安装时自动配置，无需手动连接。未连接时，请在被控设备上处理 UAC 提示。", "Configured by Setup. No manual connection is needed. While disconnected, respond to UAC prompts on the host."),
        Language => tr!(
            "选择后立即切换界面语言。",
            "Choose a language to apply it immediately.",
        ),
    }
}

/// Disabled canvas controls still explain themselves, without accepting clicks or focus.
pub(super) fn unsupported_setting_hints(ui: &eframe::egui::Ui, layout: &Layout, state: &Snapshot) {
    if state.settings_platform == SettingsPlatform::Windows {
        return;
    }
    for b in layout.buttons.iter().filter(|b| !b.enabled) {
        let row = match b.action {
            Action::ToggleStartup => SettingRow::Startup,
            Action::ToggleAutoUpdate => SettingRow::AutoUpdate,
            Action::CheckUpdate if state.update_status == UpdateStatus::Unsupported => SettingRow::Update,
            Action::CloseBehavior => SettingRow::Close,
            _ => continue,
        };
        ui.interact(b.rect.rect(), ui.id().with(("unsupported-setting", row as u8, b.group)), eframe::egui::Sense::hover())
            .on_hover_text(setting_note(row, state));
    }
}

/// Relay pages: a title, one field with its label, the actions, and a
/// disclosure for the explanation.
fn draw_relay(
    dc: &Canvas,
    layout: &Layout,
    state: &Snapshot,
    hover: Option<(Action, u8)>,
    focus: Option<(Action, u8)>,
    motion: MotionFrame,
    pal: Palette,
) {
    let p = |n| scale(n, layout.dpi);
    let node_page = layout.page == Page::RelayNode;
    let left = layout.relay_panel.left;
    let right = layout.relay_panel.right;
    let top = layout.relay_panel.top;

    let title_right = if layout.style == ThemeStyle::Apple { right - super::layout::TOUCH - 8 } else { right };
    {
        let span = (p(64) as f32 * progress(motion.scene_ms, 0, 240)).round() as i32;
        dc.fill(rc(left, top, left + span.max(1), top + p(5)), pal.link());
        dc.type_line(
            rc(left, top + p(20), title_right, top + p(58)),
            if node_page {
                tr!("在这台电脑上运行中继节点", "Run a Relay Node on This Device")
            } else {
                tr!("让这台电脑通过中继节点跨网接入", "Use a Relay for Remote Access")
            },
            pal.ink,
            p(26),
            Face::Bold,
            Align::Left,
        );
    }

    let labels: [&str; 3] = if node_page {
        [tr!("监听端口", "Listen Port"), tr!("公网地址和端口", "Public Address and Port"), ""]
    } else {
        ["", "", tr!("节点接入信息", "Relay Invitation")]
    };
    for (input, label) in layout.relay_inputs.iter().zip(labels) {
        let Some(input) = *input else { continue };
        dc.type_line(
            rc(input.left, input.top - p(30), input.right, input.top - p(8)),
            label,
            pal.ink,
            p(15),
            Face::Bold,
            Align::Left,
        );
        draw_input(dc, input, pal, layout.dpi);
    }

    let status = if node_page {
        state.relay_node_status.clone()
    } else if state.relay_registration.is_some() {
        state.relay_registration_status.clone()
    } else {
        String::new()
    };
    if !status.is_empty() {
        let y = if layout.style == ThemeStyle::Apple {
            layout.relay_note.top
        } else { layout
            .relay_inputs
            .iter()
            .flatten()
            .map(|r| r.bottom)
            .max()
            .unwrap_or(top + p(122))
            + p(FIELD_H + 18 + BUTTON_H + 20) };
        let strip = rc(left, y, right, y + p(40));
        {
            dc.fill(strip, pal.ink);
            dc.fill(
                rc(strip.left, strip.top, strip.left + p(6), strip.bottom),
                pal.accent,
            );
            dc.type_line(
                rc(strip.left + p(18), strip.top, strip.right - p(12), strip.bottom),
                &status,
                on_ink(pal),
                p(15),
                Face::Bold,
                Align::Left,
            );
        }
    }
    if !node_page {
        if let Some(text) = &state.relay_node_line {
            let y = layout.relay_note.top + if status.is_empty() { 0 } else if layout.style == ThemeStyle::Apple { p(48) } else { p(90) };
            draw_status_line(dc, rc(left, y, right, y + p(34)), text, pal, p(15));
        }
    } else if state.relay_node_running {
        let version = rcremote::VERSION_STR;
        let protocol = rcremote::quic::relay::VERSION;
        let text = tr!(
            format!("本机中继 v{version} / 协议 {protocol}"),
            format!("Local relay v{version} / protocol {protocol}"),
        );
        let y = layout.relay_note.top + if layout.style == ThemeStyle::Apple { p(48) } else { p(90) };
        draw_status_line(dc, rc(left, y, right, y + p(34)), &text, pal, p(15));
    }

    for b in &layout.buttons {
        if b.rect.top > layout.header.bottom {
            draw_button(dc, b, hover, focus, motion, layout, pal);
        }
    }

    if hover.or(focus) == Some((Action::ToggleNote, 9)) {
        let text = if node_page {
            tr!(
                "在云服务器上放行中继的 UDP 端口。家用宽带可用路由器端口转发，也可选支持 UDP 的内网穿透服务。公网地址填实际可达的 IP 或域名和端口。",
                "Allow the relay's UDP port on your cloud server. At home, forward the port on your router or use a service that tunnels UDP. Enter a reachable public IP address or hostname and port.",
            )
        } else {
            tr!(
                "把中继节点给出的整行接入信息粘贴到输入框，点「接入中继」。上线后复制生成的连接码，交给主控端。主控端只需要连接码。",
                "Paste the full invitation from the relay node and choose Join Relay. Once online, copy the connection code for use on the controlling device.",
            )
        };
        if let Some(anchor) = layout
            .buttons
            .iter()
            .find(|b| b.kind == Kind::Help && b.group == 9)
            .map(|b| b.rect)
        {
            draw_tooltip(dc, anchor, tr!("说明", "Help"), text, pal, layout);
        }
    }
}

/// A text field: panel fill inside an ink frame.
pub fn draw_input(dc: &Canvas, input: RECT, pal: Palette, dpi: u32) {
    dc.surface(grow(input, 1), pal.paper, pal.ink2, scale(3, dpi) as u8);
}

/// Pressable blocks. One function so every shape in the app agrees.
fn draw_button(
    dc: &Canvas,
    b: &Button,
    hover: Option<(Action, u8)>,
    focus: Option<(Action, u8)>,
    motion: MotionFrame,
    layout: &Layout,
    pal: Palette,
) {
    let p = |n| scale(n, layout.dpi);
    let cut = p(8);
    let focused = focus == Some((b.action, b.group)) && b.enabled;
    let hovered = hover == Some((b.action, b.group)) && b.enabled;
    if layout.style == ThemeStyle::Apple {
        let pressed = layout.interaction.as_ref().map_or_else(
            || hovered && motion.press_band(b.action, b.group).is_some()
                && (!matches!(b.kind, Kind::Segment | Kind::SegmentOn | Kind::Help) || b.on),
            |feedback| feedback.pressed == Some((b.action, b.group)),
        );
        draw_apple_button(dc, b, hovered, focused, pressed, pal);
        return;
    }
    let key = (b.action, b.group);
    let held = layout.interaction.as_ref().is_some_and(|f| f.pressed == Some(key));
    let inset = if held { p(2) } else {
        motion.press_band(b.action, b.group).map_or(0, |t| (2.0 * (1.0 - t)).round() as i32)
    };
    let face = grow(b.rect, -inset);
    let cx = (b.rect.left + b.rect.right) / 2;
    let cy = (b.rect.top + b.rect.bottom) / 2;
    let chevron = |color: u32, dx: i32, dy: i32| {
        dc.polyline(
            &[
                (cx + dx + p(3), cy + dy - p(6)),
                (cx + dx - p(3), cy + dy),
                (cx + dx + p(3), cy + dy + p(6)),
            ],
            color,
            p(2),
        );
    };
    match b.kind {
        Kind::Switch => {
            // Square track and knob. On: accent track, ink knob. Off: chip
            // track, panel knob. The knob position carries the state as well
            // as the colour.
            let track = face;
            dc.clipped_corner(track, cut, if b.on { pal.accent } else { pal.chip });
            dc.outline(track, cut, if b.enabled { pal.ink } else { pal.rule }, 1);
            let knob = p(20);
            let inset = p(7);
            let progress = dc.switch_position(b.action, b.on, motion.animated);
            let travel = track.width() - 2 * inset - knob;
            let x = track.left + inset + (travel as f32 * progress).round() as i32;
            let y = (track.top + track.bottom - knob) / 2;
            dc.fill(rc(x, y, x + knob, y + knob), if b.on { pal.on_accent } else { pal.ink2 });
            if focused {
                dc.outline(grow(track, p(4)), 0, pal.trace, p(2));
            }
            return;
        }
        Kind::Segment | Kind::SegmentOn => {
            // Separate a persistent selection from the yellow primary action.
            let on = b.kind == Kind::SegmentOn;
            let border = if b.enabled { pal.ink } else { pal.rule };
            let background = if on { ICE } else if hovered || held { pal.link_surface() } else { pal.panel };
            // The group's frame is drawn by its last segment, so the cut corner
            // belongs to the group rather than to each cell.
            let last_group = if b.action == Action::Language { 1 } else { 2 };
            if b.group == last_group {
                dc.clipped_corner(face, cut, background);
                dc.outline(b.rect, cut, border, 1);
            } else {
                dc.fill(face, background);
                dc.vline(b.rect.right - 1, b.rect.top, b.rect.bottom, border);
                dc.hline(b.rect.left, b.rect.right, b.rect.top, border);
                dc.hline(b.rect.left, b.rect.right, b.rect.bottom - 1, border);
                dc.vline(b.rect.left, b.rect.top, b.rect.bottom, border);
            }
            if on {
                let x = (face.left + face.right) / 2;
                dc.fill(rc(x - p(12), face.bottom - p(4), x + p(12), face.bottom - p(1)), INK);
            }
            dc.type_mixed(
                b.rect,
                b.label,
                if on { INK } else if b.enabled { pal.ink } else { pal.ink2 },
                p(14),
                Face::Ui,
                Face::Bold,
                0,
                Align::Center,
            );
            if focused {
                dc.outline(grow(b.rect, p(4)), 0, pal.trace, p(2));
            }
            return;
        }
        Kind::Back => {
            dc.clipped_corner(face, cut, if hovered { pal.accent } else { pal.bar_chip });
            chevron(if hovered { pal.on_accent } else { pal.bar_ink }, 0, 0);
            if focused {
                dc.outline(grow(b.rect, p(3)), cut, pal.bar_ink, p(2));
            }
            return;
        }
        Kind::Help => {
            dc.info(face, hovered || focused, pal);
            return;
        }
        _ => {}
    }

    let primary = b.kind == Kind::Primary;
    let (base, ink, border) = if !b.enabled {
        (pal.chip, pal.ink2, pal.rule)
    } else if primary {
        (pal.accent, pal.on_accent, pal.on_accent)
    } else if b.action == Action::PasteCode {
        (pal.bar_chip, ICE, ICE)
    } else if matches!(b.action,
        Action::Copy | Action::LocalOptions | Action::RelayHostPage |
        Action::RelayNodePage | Action::CopyInvitation | Action::CopyRelayCode
    ) {
        (pal.link_surface(), pal.link(), pal.link())
    } else {
        (pal.chip, pal.ink, pal.rule)
    };
    dc.clipped_corner(face, cut, base);
    let hot = b.enabled && (hovered || held);
    let draw_label = |canvas: &Canvas, color| {
        if b.kind == Kind::Menu {
            let cell = rc(b.rect.left, b.rect.top, b.rect.right - p(26), b.rect.bottom);
            canvas.type_mixed(cell, b.label, color, p(15), Face::Ui, Face::Bold, 0, Align::Center);
            canvas.caret(b.rect.right - p(24), cy - p(2), p(4), color);
        } else {
            canvas.type_mixed(b.rect, b.label, color, p(15), Face::Ui, Face::Bold, 0, Align::Center);
        }
    };
    draw_label(dc, ink);
    if hot && !primary {
        let amount = if held || !motion.animated { 1.0 } else { motion.hover_fill(b.action, b.group) };
        dc.reveal(face, amount, 0, |dc| {
            dc.clipped_corner(face, cut, pal.accent);
            draw_label(dc, pal.on_accent);
        });
    }
    let edge = if hot { pal.on_accent } else { border };
    dc.outline(face, cut, edge, 1);
    if b.action == Action::Connect {
        let advance = if hot { (motion.hover_fill(b.action, b.group) * p(5) as f32) as i32 } else { 0 };
        let x = face.right - p(26) + advance;
        dc.polyline(&[(x - p(18), cy), (x, cy)], ink, p(2));
        dc.polyline(&[(x - p(7), cy - p(7)), (x, cy), (x - p(7), cy + p(7))], ink, p(2));
    }
    if focused {
        let ring = if layout.home() && b.rect.left < layout.panels[0].right { pal.bar_ink } else { pal.trace };
        dc.outline(grow(b.rect, p(3)), cut, ring, p(2));
    }
}

/// Paint a compact visual face inside the full interaction rectangle.
fn draw_apple_button(dc: &Canvas, b: &Button, hover: bool, focus: bool, pressed: bool, pal: Palette) {
    let hit = b.rect;
    let (cx, cy) = ((hit.left + hit.right) / 2, (hit.top + hit.bottom) / 2);
    let ink = if b.enabled { pal.ink } else { pal.ink2 };
    let outline = if hover || focus { pal.trace } else { pal.rule };
    let weight = if focus { 2 } else { 1 };
    let face = match b.kind {
        Kind::Switch => {
            let track = rc(cx - 24, cy - 14, cx + 24, cy + 14);
            let fill = if b.on { pal.accent } else { pal.chip };
            dc.clipped_corner(track, 16, fill);
            dc.outline(
                track,
                16,
                if hover || focus {
                    pal.trace
                } else if b.on {
                    fill
                } else {
                    pal.ink2
                },
                weight,
            );
            let knob_x = if b.on { track.right - 14 } else { track.left + 14 };
            let knob = if pressed { 10 } else { 11 };
            dc.disc(
                rc(knob_x - knob, cy - knob, knob_x + knob, cy + knob),
                0xffffff,
                pal.rule,
                1,
            );
            track
        }
        Kind::Segment | Kind::SegmentOn => {
            // The first cell paints one continuous track under all three options.
            if b.group == 0 {
                dc.clipped_corner(
                    rc(hit.left, cy - 18, hit.left + hit.width() * 3, cy + 18),
                    6,
                    pal.chip,
                );
            }
            let inset = if pressed { 4 } else { 2 };
            let cell = rc(
                hit.left + inset,
                cy - 18 + inset,
                hit.right - inset,
                cy + 18 - inset,
            );
            if b.on || hover || pressed || focus {
                dc.clipped_corner(cell, 5, if pressed { pal.chip } else { pal.panel });
                dc.outline(cell, 5, outline, weight);
            }
            dc.type_line(
                cell,
                b.label,
                if b.on { pal.trace } else { ink },
                14,
                if b.on { Face::Bold } else { Face::Body },
                Align::Center,
            );
            cell
        }
        Kind::Help => {
            let radius = if pressed { 10 } else { 12 };
            let circle = rc(cx - radius, cy - radius, cx + radius, cy + radius);
            let active = hover || focus || pressed;
            dc.info(circle, active, pal);
            circle
        }
        _ => {
            let face = grow(hit, if pressed { -3 } else { -1 });
            let primary = b.enabled && b.kind == Kind::Primary;
            dc.clipped_corner(face, 8, if primary { pal.accent } else { pal.chip });
            dc.outline(
                face,
                8,
                if primary && !hover { pal.accent } else { outline },
                weight,
            );
            let fg = if primary { pal.on_accent } else { ink };
            if b.kind == Kind::Back {
                dc.polyline(&[(cx + 3, cy - 7), (cx - 4, cy), (cx + 3, cy + 7)], fg, 2);
            } else {
                let end = if b.kind == Kind::Menu {
                    face.right - 15
                } else {
                    face.right
                };
                dc.type_line(
                    rc(face.left + 2, face.top, end - 2, face.bottom),
                    b.label,
                    fg,
                    14,
                    Face::Bold,
                    Align::Center,
                );
                if b.kind == Kind::Menu {
                    dc.caret(end, cy - 1, 3, fg);
                }
            }
            face
        }
    };
    if focus {
        dc.outline(grow(face, 2), 8, pal.trace, 2);
    } else if hover && (b.kind == Kind::Switch && b.on || b.kind == Kind::Primary) {
        // The light palette uses the same blue for accent and focus. Place
        // the hover ring outside the filled face so it remains discernible.
        dc.outline(grow(face, 2), if b.kind == Kind::Switch { 16 } else { 8 }, pal.trace, 1);
    }
}

#[cfg(test)]
mod tests {
    use super::super::state::Startup;
    use super::*;
    use crate::locale::{with_language, Language};
    use eframe::egui;

    #[test]
    fn secure_desktop_is_read_only_in_windows_settings() {
        let state = Snapshot { page: Page::Settings, settings_platform: SettingsPlatform::Windows, ..Default::default() };
        for (width, height) in [(560, 400), (880, 600), (1200, 800)] {
            let layout = Layout::for_style(rc(0, 0, width, height), 96, &state, ThemeStyle::Endfield);
            let rows = layout.settings_entries().collect::<Vec<_>>();
            assert_eq!(rows.len(), 9);
            assert!(rows.windows(2).all(|pair| pair[0].1.bottom <= pair[1].1.top));
            assert!(rows.last().unwrap().1.bottom < height);
            let (_, row) = rows.iter().find(|(setting, _)| *setting == SettingRow::SecureDesktop).unwrap();
            let button = layout.buttons.iter().find(|b| b.kind == Kind::Help && b.group == SettingRow::SecureDesktop as u8).unwrap();
            assert!(button.rect.top >= row.top && button.rect.bottom <= row.bottom);
            assert!(button.rect.left > row.left && button.rect.right < row.right);
            assert_eq!(button.action, Action::ToggleNote);
        }
    }

    #[test]
    fn language_segments_track_the_locale_and_keep_settings_in_order() {
        let screen = rc(0, 0, 560, 400);
        let state = Snapshot { page: Page::Settings, settings_platform: SettingsPlatform::Linux, ..Default::default() };
        for (selected, language) in [Language::Chinese, Language::English].into_iter().enumerate() {
            with_language(language, || {
                let layout = Layout::for_style(screen, 96, &state, ThemeStyle::Endfield);
                assert!(layout.settings_entries().map(|(setting, _)| setting).eq([
                    SettingRow::Startup,
                    SettingRow::Close,
                    SettingRow::AutoUpdate,
                    SettingRow::Update,
                    SettingRow::Relay,
                    SettingRow::Diagnostics,
                    SettingRow::Language,
                    SettingRow::Appearance,
                ]));
                for (index, label) in ["简体中文", "English"].into_iter().enumerate() {
                    let group = index as u8;
                    let point = layout.centre_of(Action::Language, group).expect("language segment");
                    assert_eq!(layout.block_at(point), Some((Action::Language, group)));
                    assert_eq!(layout.segment_of(Action::Language, point), group);
                    let button = layout.buttons.iter().find(|b| b.action == Action::Language && b.group == group).unwrap();
                    assert_eq!(button.label, label);
                    assert_eq!(button.on, selected == index);
                }
            });
        }
    }

    #[test]
    fn relay_settings_controls_fit_and_route_at_minimum_width() {
        let screen = rc(0, 0, 560, 400);
        let state = Snapshot { page: Page::Settings, ..Default::default() };
        for (language, labels) in [
            (Language::Chinese, ["中继接入", "运行中继"]),
            (Language::English, ["Relay Access", "Run Relay"]),
        ] {
            with_language(language, || {
                for style in [ThemeStyle::Endfield, ThemeStyle::Apple] {
                    let layout = Layout::for_style(screen, 96, &state, style);
                    let (_, row) = layout.settings_entries().find(|(setting, _)| *setting == SettingRow::Relay).unwrap();
                    let help = layout.buttons.iter().find(|b| b.kind == Kind::Help && b.group == SettingRow::Relay as u8).unwrap();
                    let mut previous_right = help.rect.right;
                    for (action, label) in [Action::RelayHostPage, Action::RelayNodePage].into_iter().zip(labels) {
                        let button = layout.buttons.iter().find(|b| b.action == action).unwrap();
                        assert_eq!(button.label, label);
                        assert!(row.rect().contains_rect(button.rect.rect()));
                        assert!(button.rect.left > previous_right);
                        let point = layout.centre_of(action, 0).expect("enabled relay control");
                        assert_eq!(layout.hit(point), Some(action));
                        previous_right = button.rect.right;
                    }
                }
            });
        }
    }

    #[test]
    fn english_endfield_canvas_fits_minimum_window() {
        with_language(Language::English, || {
            let ctx = egui::Context::default();
            load_fonts(&ctx);
            let screen = rc(0, 0, 560, 400);
            let state = Snapshot {
                settings_platform: SettingsPlatform::Windows,
                startup: Startup::OtherCopy,
                update_status: UpdateStatus::Ready("1.10.0".into()),
                public_status: PublicStatus::Open,
                public_address: Some("255.255.255.255:65535".parse().unwrap()),
                relay_node_running: true,
                relay_registration: Some(Default::default()),
                ..Default::default()
            };
            for (page, label) in [
                (Page::Home, "Connect to a Device"),
                (Page::Settings, "On Window Close"),
                (Page::RelayHost, "Use a Relay for Remote Access"),
                (Page::RelayNode, "Run a Relay Node on This Device"),
            ] {
                let state = Snapshot { page, ..state.clone() };
                let layout = Layout::for_style(screen, 96, &state, ThemeStyle::Endfield);
                if page == Page::Home {
                    let address = layout.public_address_line.unwrap().rect();
                    for button in layout.buttons.iter().filter(|b| {
                        matches!(b.action, Action::CopyPublicCode | Action::PublicRoute)
                    }) {
                        assert!(!address.intersect(button.rect.rect()).is_positive());
                        assert!(button.rect.width() >= super::super::layout::TOUCH);
                    }
                }
                let hover = (page == Page::Settings).then_some((Action::ToggleDiagnosticOptOut, 0));
                let raw = egui::RawInput { screen_rect: Some(screen.rect()), ..Default::default() };
                let output = ctx.run(raw, |ctx| {
                    egui::CentralPanel::default().frame(egui::Frame::NONE).show(ctx, |ui| {
                        let canvas = Canvas::for_page(ui.painter().clone(), ctx, &layout, false);
                        let motion = super::super::motion::Motion::new(false).sample();
                        chrome(&canvas, &layout, &state, hover, None, motion, 420);
                    });
                });
                let mut saw_title = false;
                let mut saw_diagnostics_help = false;
                let mut relay_labels = [false; 2];
                let mut saw_full_public_address = false;
                for shape in &output.shapes {
                    if let egui::Shape::Text(text) = &shape.shape {
                        let label_text = text.galley.text();
                        if label_text.trim().is_empty() {
                            continue;
                        }
                        assert!(!matches!(label_text, "Interface Style" | "Endfield" | "Apple"));
                        saw_title |= label_text == label;
                        relay_labels[0] |= label_text == "Relay Access";
                        relay_labels[1] |= label_text == "Run Relay";
                        saw_diagnostics_help |= label_text.contains("retains them for 7 days");
                        saw_full_public_address |= label_text == "255.255.255.255:65535";
                        let bounds = text.visual_bounding_rect();
                        let visible = shape.clip_rect.intersect(screen.rect()).expand(1.5);
                        assert!(visible.contains_rect(bounds),
                            "{page:?}: {label_text:?} at {bounds:?} exceeds {visible:?}");
                    }
                }
                assert!(saw_title, "{page:?} must render {label}");
                if page == Page::Home {
                    assert!(saw_full_public_address);
                }
                if page == Page::Settings {
                    assert!(saw_diagnostics_help);
                    assert_eq!(relay_labels, [true; 2]);
                }
            }
        });
    }

    #[test]
    fn controller_only_home_explains_public_access_and_has_no_host_action() {
        let ctx = egui::Context::default();
        load_fonts(&ctx);
        let screen = rc(0, 0, 560, 400);
        for platform in [SettingsPlatform::Linux, SettingsPlatform::MacOS] {
            let state = Snapshot { settings_platform: platform, ..Default::default() };
            let layout = Layout::for_style(screen, 96, &state, ThemeStyle::Endfield);
            assert!(layout.buttons.iter().all(|b| !matches!(b.action, Action::PublicRoute | Action::CopyPublicCode)));
            let raw = egui::RawInput { screen_rect: Some(screen.rect()), ..Default::default() };
            let out = ctx.run(raw, |ctx| {
                let canvas = Canvas::new(ctx.layer_painter(egui::LayerId::background()), ctx, screen.width());
                draw_home(&canvas, &layout, &state, None, None, super::super::motion::Motion::new(false).sample(), LIGHT);
            });
            assert!(out.shapes.iter().any(|s| matches!(&s.shape,
                egui::Shape::Text(t) if t.galley.text() == "此版本仅支持主控，无法接受公网直连"
                    && s.clip_rect.expand(1.0).contains_rect(t.visual_bounding_rect()))));
        }
    }

    #[test]
    fn home_header_draws_a_pixel_sized_untinted_app_icon_for_both_styles() {
        let ctx = egui::Context::default();
        load_fonts(&ctx);
        let screen = rc(0, 0, 980, 610);
        for style in [ThemeStyle::Apple, ThemeStyle::Endfield] {
            let layout = Layout::for_style(screen, 96, &Snapshot::default(), style);
            for dpi in [1.0, 1.5, 2.0] {
                ctx.set_pixels_per_point(dpi);
                let mut previous = None;
                for pal in [LIGHT, DARK] {
                    let raw = egui::RawInput { screen_rect: Some(screen.rect()), ..Default::default() };
                    let output = ctx.run(raw, |ctx| {
                        let painter = ctx.layer_painter(egui::LayerId::background());
                        let canvas = Canvas::new(painter, ctx, screen.width());
                        draw_bar(&canvas, &layout, None, None, super::super::motion::Motion::new(false).sample(), pal, 800);
                    });
                    let mut meshes = output.shapes.iter().filter_map(|s| match &s.shape {
                        egui::Shape::Mesh(mesh) => Some(mesh),
                        _ => None,
                    });
                    let mesh = meshes.next().expect("header must contain the app icon");
                    assert!(meshes.next().is_none());
                    let bounds = mesh.calc_bounds();
                    assert!(layout.header.rect().contains_rect(bounds) && bounds.right() < 66.0);
                    assert_eq!(bounds.width(), bounds.height());
                    assert!(mesh.vertices.iter().all(|v| v.color == egui::Color32::WHITE));
                    let pixels = (bounds.width() * output.pixels_per_point).round() as usize;
                    let manager = ctx.tex_manager();
                    let manager = manager.read();
                    let texture = manager.meta(mesh.texture_id).unwrap();
                    assert_eq!(texture.name, "RCRemote app icon");
                    assert_eq!(texture.size, [pixels, pixels]);
                    if let Some(id) = previous.replace(mesh.texture_id) {
                        assert_eq!(id, mesh.texture_id, "appearance switch reallocated the icon");
                    }
                }
            }
        }
    }

    #[test]
    fn settings_help_describes_the_platform() {
        use SettingRow::*;
        for (platform, appearance) in [
            (SettingsPlatform::Windows, "随 Windows 的深浅色设置变化"),
            (SettingsPlatform::Linux, "Linux 桌面环境"),
            (SettingsPlatform::MacOS, "随 macOS 的深浅色设置变化"),
        ] {
            let windows = platform == SettingsPlatform::Windows;
            let mut state = Snapshot { settings_platform: platform, ..Default::default() };
            if !windows {
                state.update_status = UpdateStatus::Unsupported;
            }
            assert!(setting_note(Appearance, &state).contains(appearance));
            if windows {
                assert!(setting_note(Startup, &state).contains("登录 Windows 时自动打开"));
                assert!(setting_note(AutoUpdate, &state).contains("每隔 4 小时"));
                assert!(setting_note(AutoUpdate, &state).contains("仍可手动检查"));
                assert!(setting_note(Update, &state).contains("安装并重启"));
                assert!(setting_note(Close, &state).contains("每次询问"));
            } else {
                assert!(setting_note(Startup, &state).contains("不支持设置开机自启"));
                assert!(setting_note(Close, &state).contains("关闭主窗口时会直接退出"));
                for row in [AutoUpdate, Update] {
                    let note = setting_note(row, &state);
                    assert!(note.contains("不支持在应用内检查或安装更新"));
                    assert!(note.contains("GitHub Releases"));
                    assert!(!note.contains("4 小时") && !note.contains("手动检查"));
                }
            }
        }
    }

    #[test]
    fn disabled_settings_show_help_on_the_controls_without_accepting_input() {
        for style in [ThemeStyle::Endfield, ThemeStyle::Apple] {
            for platform in [SettingsPlatform::Windows, SettingsPlatform::Linux, SettingsPlatform::MacOS] {
                let windows = platform == SettingsPlatform::Windows;
                let state = Snapshot {
                    page: Page::Settings,
                    settings_platform: platform,
                    startup: Startup::ThisCopy,
                    update_status: if windows { UpdateStatus::Idle } else { UpdateStatus::Unsupported },
                    ..Default::default()
                };
                let screen = rc(0, 0, 980, 610);
                let layout = Layout::for_style(screen, 96, &state, style);
                let ctx = egui::Context::default();
                ctx.style_mut(|s| s.interaction.tooltip_delay = 0.0);
                for (action, group, row) in [
                    (Action::ToggleStartup, 0, SettingRow::Startup),
                    (Action::ToggleAutoUpdate, 0, SettingRow::AutoUpdate),
                    (Action::CheckUpdate, 0, SettingRow::Update),
                    (Action::CloseBehavior, 0, SettingRow::Close),
                    (Action::CloseBehavior, 1, SettingRow::Close),
                    (Action::CloseBehavior, 2, SettingRow::Close),
                ] {
                    let b = layout.buttons.iter().find(|b| b.action == action && b.group == group).unwrap();
                    let pos = b.rect.rect().center();
                    assert_eq!(b.enabled, windows);
                    assert_eq!(layout.hit((pos.x as i32, pos.y as i32)), windows.then_some(action));
                    assert_eq!(layout.centre_of(action, group).is_some(), windows);
                    if windows {
                        continue;
                    }
                    assert!(!b.on);
                    let mut saw_note = false;
                    for frame in 0..4 {
                        let raw = egui::RawInput {
                            screen_rect: Some(screen.rect()),
                            events: if frame == 0 { vec![egui::Event::PointerMoved(pos)] } else { vec![] },
                            ..Default::default()
                        };
                        let output = ctx.run(raw, |ctx| {
                            egui::CentralPanel::default().show(ctx, |ui| unsupported_setting_hints(ui, &layout, &state));
                        });
                        saw_note |= output.shapes.iter().any(|s| matches!(&s.shape,
                            egui::Shape::Text(t) if t.galley.text() == setting_note(row, &state)));
                    }
                    assert!(saw_note, "{style:?} {action:?} segment {group}: missing hover help");
                }
            }
        }
    }

    #[test]
    fn compact_apple_action_labels_fit_even_while_pressed() {
        let ctx = egui::Context::default();
        load_fonts(&ctx);
        let screen = rc(0, 0, 560, 400);
        for page in [Page::Settings, Page::Home, Page::RelayHost, Page::RelayNode] {
            let state = Snapshot {
                page, public_status: PublicStatus::Open, relay_node_running: true,
                relay_registration: Some(Default::default()), ..Default::default()
            };
            let layout = Layout::for_style(screen, 96, &state, ThemeStyle::Apple);
            let output = ctx.run(egui::RawInput { screen_rect: Some(screen.rect()), ..Default::default() }, |ctx| {
                egui::CentralPanel::default().frame(egui::Frame::NONE).show(ctx, |ui| {
                    let canvas = Canvas::new(ui.painter().clone(), ctx, 560);
                    for b in &layout.buttons {
                        draw_apple_button(&canvas, b, true, false, true, palette());
                    }
                });
            });
            for s in &output.shapes {
                if let egui::Shape::Text(t) = &s.shape {
                    assert!(s.clip_rect.width() >= t.galley.size().x, "{page:?} {} needs {} pt in {:?}",
                        t.galley.text(), t.galley.size().x, s.clip_rect);
                }
            }
        }
    }

    #[test]
    fn settings_render_the_selected_style_and_keep_labels_inside_their_rows() {
        let ctx = egui::Context::default();
        load_fonts(&ctx);
        let screen = rc(0, 0, 560, 400);
        let state = Snapshot {
            page: Page::Settings,
            settings_platform: SettingsPlatform::Windows,
            startup: Startup::ThisCopy,
            ..Default::default()
        };
        let layout = Layout::new(screen, 96, &state);
        let pal = palette();
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen.rect()),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| {
                        let canvas = Canvas::for_page(ui.painter().clone(), ctx, &layout, false);
                        chrome(
                            &canvas,
                            &layout,
                            &state,
                            None,
                            None,
                            super::super::motion::Motion::new(false).sample(),
                            420,
                        );
                    });
            },
        );
        let start = layout
            .buttons
            .iter()
            .find(|b| b.action == Action::ToggleStartup)
            .unwrap()
            .rect
            .rect();
        let group = layout
            .buttons
            .iter()
            .find(|b| b.action == Action::CloseBehavior && b.group == 0)
            .unwrap()
            .rect
            .rect();
        let mut circular_thumb = false;
        let mut capsule = false;
        let mut segmented_track = false;
        let mut selected_face = false;
        let mut cut_switch = false;
        for shape in &output.shapes {
            match &shape.shape {
                egui::Shape::Circle(c) if start.contains(c.center) && c.fill == egui::Color32::WHITE => {
                    assert!(c.center.x > start.center().x && c.radius >= 10.0);
                    circular_thumb = true;
                }
                egui::Shape::Path(p)
                    if p.fill == color(pal.accent) && p.points.iter().all(|&pt| start.contains(pt)) =>
                {
                    cut_switch = true;
                }
                egui::Shape::Rect(r) if start.contains_rect(r.rect) && r.fill == color(pal.accent) => {
                    capsule |= f32::from(r.corner_radius.nw) >= r.rect.height() / 2.0;
                }
                egui::Shape::Rect(r) if r.rect.top() >= group.top() && r.rect.bottom() <= group.bottom() => {
                    segmented_track |= r.rect.width() == 3.0 * group.width() && r.corner_radius.nw > 0;
                    selected_face |=
                        group.contains_rect(r.rect) && r.fill == color(pal.panel) && r.corner_radius.nw > 0;
                }
                egui::Shape::Text(t)
                    if layout.style == ThemeStyle::Apple && t.galley.text() == "最小化到托盘" =>
                {
                    assert!(shape.clip_rect.width() >= t.galley.size().x,
                        "label needs {} points in {:?}", t.galley.size().x, shape.clip_rect);
                }
                _ => {}
            }
        }
        if layout.style == ThemeStyle::Apple {
            assert!(circular_thumb && capsule && segmented_track && selected_face);
        } else {
            assert!(cut_switch && !circular_thumb && !capsule && !segmented_track);
            let y = layout.header.bottom as f32;
            let strip: Vec<_> = output.shapes.iter().filter_map(|s| match &s.shape {
                egui::Shape::Rect(r) if r.rect.top() == y && r.rect.height() == STRIP_H as f32 => {
                    Some((r.rect, r.fill))
                }
                _ => None,
            }).collect();
            assert_eq!(strip.len(), 3);
            let mut edge = 0.0;
            for ((rect, fill), expected) in strip.iter().zip([MAGENTA, pal.accent, MINT]) {
                assert_eq!(rect.left(), edge);
                assert_eq!(*fill, color(expected));
                edge = rect.right();
            }
            assert_eq!(edge, screen.right as f32);
        }
    }
}





