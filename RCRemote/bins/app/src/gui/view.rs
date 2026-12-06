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

use super::layout::{scale, Action, Button, Kind, Layout, Page, BUTTON_H, FIELD_H};
use super::motion::{progress, MotionFrame};
use super::state::{Snapshot, HOST_KIND_LISTEN};
use super::theme::*;
use super::state::{PublicStatus, SettingsPlatform, Startup, UpdateStatus};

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
    let p = |n| scale(n, layout.dpi);
    let w = layout.window.right;

    let h = layout.window.bottom;
    let (hover, focus) = layout.interaction.as_ref()
        .map_or((hover, focus), |feedback| (feedback.hover, feedback.focus));
    dc.fill(rc(0, 0, w, h), pal.paper);
    draw_bar(dc, layout, hover, focus, motion, pal, account_left);

    // The tri-colour strip closes the command bar and sweeps in once per page.
    // It is drawn before the page so a floating explanation is never covered
    // by it.
    let y = layout.header.bottom;
    dc.reveal(
        rc(0, y, w, y + p(STRIP_H)),
        progress(motion.scene_ms, 0, 600),
        0,
        |dc| dc.strip(0, w, y, p(STRIP_H)),
    );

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

    let side = p(24);
    let top = (bottom - side) / 2;
    dc.app_icon(rc(p(32), top, p(32) + side, top + side));

    let mark = rc(p(66), p(18), p(66 + 160), p(46));
    dc.reveal(mark, progress(motion.scene_ms, 0, 320), p(18), |dc| {
        dc.type_tracked(
            mark,
            "RCREMOTE",
            pal.bar_ink,
            p(18),
            Face::Wordmark,
            p(1),
            Align::Left,
        );
    });

    // Current page: the only accent on the bar, and it reads the same in both
    // themes because the bar is dark in both.
    let crumb = rc(p(232), p(20), p(232) + layout.crumb_width, p(20 + 24));
    dc.fill(crumb, pal.accent);
    dc.type_line(crumb, layout.crumb, pal.on_accent, p(14), Face::Bold, Align::Center);

    // The version is a fact about the app, so it lives with the other facts in
    // the bar rather than in a bottom bar.
    let version = format!("V{}", rcremote::VERSION_STR);
    let right = account_left - p(12);
    let left = (right - p(100)).max(crumb.right + p(12));
    if right - left >= p(56) {
        dc.type_tracked(
            rc(left, p(22), right, p(44)),
            &version,
            pal.bar_ink2,
            p(13),
            Face::Field,
            p(1),
            Align::Right,
        );
    }

    for b in &layout.buttons {
        if b.rect.bottom <= bottom {
            draw_button(dc, b, hover, focus, motion, layout, pal);
        }
    }
}

/// Home: two panels of equal height, then a message strip when there is
/// something to say.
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
    let t = motion.scene_ms;
    let [guest, host] = layout.panels;
    let connecting = state.connecting;

    // The two panels are split by one hairline, not by card borders.
    dc.vline(
        (guest.right + host.left) / 2,
        guest.top,
        guest.bottom,
        pal.rule,
    );

    // Left panel: connect to a remote device.
    dc.reveal(guest, progress(t, 0, 360), p(24), |dc| {
        let x = guest.left + p(28);
        let end = guest.right - p(28);
        dc.type_tracked(
            rc(x, guest.top + p(26), end, guest.top + p(44)),
            "// CONNECT",
            pal.ink2,
            p(11),
            Face::Eyebrow,
            p(2),
            Align::Left,
        );
        dc.type_line(
            rc(x, guest.top + p(46), end, guest.top + p(88)),
            "连接远端设备",
            pal.ink,
            p(30),
            Face::Bold,
            Align::Left,
        );
        // The field's own label, above the field.
        dc.type_line(
            rc(x, guest.top + p(98), end, guest.top + p(120)),
            "对方的连接码",
            pal.ink,
            p(15),
            Face::Bold,
            Align::Left,
        );
    });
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
    dc.reveal(host, progress(t, 100, 360), p(24), |dc| {
        let x = host.left + p(28);
        let end = host.right - p(28);
        dc.type_tracked(
            rc(x, host.top + p(26), end, host.top + p(44)),
            "// THIS DEVICE",
            pal.ink2,
            p(11),
            Face::Eyebrow,
            p(2),
            Align::Left,
        );

        if let Some(status) = &state.controller {
            draw_status_line(
                dc,
                rc(x, host.top + p(90), end, host.top + p(114)),
                status,
                pal,
                p(14),
            );
        }
        dc.type_line(
            rc(x, host.top + p(46), end, host.top + p(88)),
            "本机远程访问",
            pal.ink,
            p(30),
            Face::Bold,
            Align::Left,
        );

        let port = state.host_address.map(|address| address.port());
        let row_top = host.top + p(116);
        let route = |y: i32, name: &str, status: &str, live: bool| {
            let text_right = layout.buttons.iter().filter(|b| b.rect.top == y && b.rect.left >= host.left)
                .map(|b| b.rect.left - 4).min().unwrap_or(end);
            // State mark: filled when in effect, outlined when not. The fill
            // carries the state, so it does not rely on colour alone.
            let mark = rc(x, y + p(9), x + p(11), y + p(21));
            if live {
                dc.fill(mark, pal.ink);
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
                rc(text_left, y + p(24), text_right, y + p(46)),
                status,
                pal.ink2,
                p(14),
                Face::Field,
                Face::Note,
                0,
                Align::Left,
            );
            dc.hline(x, end, y + p(50), pal.rule);
        };
        let lan_live = state.host_kind == HOST_KIND_LISTEN;
        let lan_status = match (lan_live, port) {
            (true, Some(port)) => format!("正在监听 UDP {port}"),
            _ => state.host_status.clone(),
        };
        route(row_top, "局域网直连", &lan_status, lan_live);
        let (label, live) = match &state.relay_registration {
            Some(registration) if registration.code.is_some() => ("跨网已上线".to_string(), true),
            Some(_) => ("正在接入".to_string(), false),
            None => ("未接入".to_string(), false),
        };
        let row_step = super::layout::home_row_step(layout.dpi);
        route(row_top + row_step, "跨网连接", &label, live);
        let (public_label, public_live) = match (state.settings_platform, &state.public_status) {
            (SettingsPlatform::Linux | SettingsPlatform::MacOS, _) => {
                ("此版本仅支持主控，无法接受公网直连".to_owned(), false)
            }
            (_, PublicStatus::Open) => {
                let address = state.public_address.map_or(String::new(), |address| address.to_string());
                (format!("已开放 · {address}"), true)
            }
            (_, PublicStatus::Working) => ("正在请路由器开放端口".to_string(), false),
            (_, PublicStatus::Unavailable(_)) => {
                ("路由器不支持自动开放".to_string(), false)
            }
            (_, PublicStatus::Closed) => ("未开启".to_string(), false),
        };
        route(row_top + 2 * row_step, "公网直连", &public_label, public_live);

        if let (Some(text), Some(fill_amount)) = (state.host_notice, motion.notice_fill()) {
            let menu = layout.buttons.iter().find(|b| b.action == Action::LocalOptions).unwrap().rect;
            let strip = rc(x, menu.top, menu.left - 6, menu.bottom);
            dc.reveal(strip, fill_amount, p(18), |dc| {
                dc.fill(strip, pal.ink);
                dc.fill(
                    rc(strip.left, strip.top, strip.left + p(6), strip.bottom),
                    pal.accent,
                );
                dc.type_line(
                    rc(strip.left + p(18), strip.top, strip.right - p(12), strip.bottom),
                    text,
                    on_ink(pal),
                    p(15),
                    Face::Bold,
                    Align::Left,
                );
            });
        }
    });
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
            &format!("路由器没有自动开放端口：{reason}。可在路由器里把公网 UDP 端口转发到本机监听端口，或改用中继。"),
            pal.ink,
            p(14),
            Face::Body,
        );
    }

    // A message for the whole screen: ink strip with an accent edge.
    if !state.status.is_empty() {
        let strip = layout.notice;
        dc.reveal(strip, progress(motion.status_ms, 0, 280), p(20), |dc| {
            dc.fill(strip, pal.ink);
            dc.fill(
                rc(strip.left, strip.top, strip.left + p(6), strip.bottom),
                pal.accent,
            );
            dc.type_line(
                rc(strip.left + p(18), strip.top, strip.right - p(12), strip.bottom),
                &state.status,
                on_ink(pal),
                p(15),
                Face::Bold,
                Align::Left,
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
    let t = motion.scene_ms;
    let rows = layout.settings_rows;

    let version = format!("软件更新 · V{}", rcremote::VERSION_STR);
    let labels: [&str; 6] = [
        "开机自启",
        "自动检查更新",
        &version,
        "中继接入与节点",
        "外观",
        "关闭窗口时",
    ];
    let states: [String; 6] = [
        match (state.settings_platform, state.startup) {
            (SettingsPlatform::Windows, Startup::Off) => "已关闭".into(),
            (SettingsPlatform::Windows, Startup::ThisCopy) => "已开启".into(),
            (SettingsPlatform::Windows, Startup::OtherCopy) => "由另一份 RCRemote 自启".into(),
            _ => "此版本不支持".into(),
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
            UpdateStatus::Available(v) => format!("发现新版本 {v}"),
            UpdateStatus::Downloading(v) => format!("正在下载 {v}"),
            UpdateStatus::Ready(v) => format!("{v} 已就绪"),
            UpdateStatus::Failed => "更新失败".into(),
            UpdateStatus::Unsupported => "需要手动下载".into(),
        },
        match &state.relay_registration {
            Some(registration) if registration.code.is_some() => "已上线".into(),
            Some(_) => "正在接入".into(),
            None => "未接入".into(),
        },
        state.appearance.label().into(),
        if state.settings_platform == SettingsPlatform::Windows {
            state.close_behavior.label().into()
        } else {
            "直接退出 · 不可更改".into()
        },
    ];

    for (index, row) in rows.iter().enumerate() {
        let delay = 38 * index as u64;
        dc.reveal(*row, progress(t, delay, 320), p(14), |dc| {
            if layout.style == ThemeStyle::Apple {
                let end = layout.buttons.iter().find(|b| b.kind == Kind::Help && b.group as usize == index)
                    .map_or(row.right, |b| b.rect.left - 4);
                let x = row.left + 8;
                if index < 4 || (index == 5 && state.settings_platform != SettingsPlatform::Windows) {
                    let mid = row.top + row.height() / 2;
                    dc.type_line(rc(x, mid - 21, end, mid + 1), labels[index], pal.ink, 16, Face::Bold, Align::Left);
                    dc.type_line(rc(x, mid + 1, end, mid + 21), &states[index], pal.ink2, 14, Face::Body, Align::Left);
                } else {
                    dc.type_line(rc(x, row.top, end, row.bottom), labels[index], pal.ink, 16, Face::Bold, Align::Left);
                }
                if index + 1 < rows.len() { dc.hline(x, row.right - 8, row.bottom - 1, pal.rule); }
                return;
            }
            // The row number is a real index into the list.
            dc.type_tracked(
                rc(row.left, row.top + p(22), row.left + p(44), row.top + p(44)),
                &format!("{:02}", index + 1),
                pal.ink2,
                p(14),
                Face::Field,
                p(1),
                Align::Left,
            );
            let text_left = row.left + p(52);
            let text_right = layout
                .buttons
                .iter()
                .find(|button| button.kind == Kind::Help && usize::from(button.group) == index)
                .map_or(row.right - p(20), |button| button.rect.left - p(12));
            dc.type_line(
                rc(text_left, row.top + p(12), text_right, row.top + p(36)),
                labels[index],
                pal.ink,
                p(17),
                Face::Bold,
                Align::Left,
            );
            dc.type_line(
                rc(text_left, row.top + p(34), text_right, row.bottom - p(8)),
                &states[index],
                pal.ink,
                p(15),
                Face::Bold,
                Align::Left,
            );
            dc.hline(row.left, row.right, row.bottom - 1, pal.rule);
        });
    }

    for b in &layout.buttons {
        if b.rect.top > layout.header.bottom {
            draw_button(dc, b, hover, focus, motion, layout, pal);
        }
    }

    if !state.status.is_empty() {
        let row = rows[5];
        let top = row.bottom + p(12);
        draw_status_line(dc, rc(row.left, top, row.right, top + p(36)), &state.status, pal, p(14));
    }

    // The explanation appears as a floating panel while the pointer is on a
    // row's help button. No click is needed.
    if let Some((Action::ToggleNote, index)) = hover.or(focus) {
        let title = labels.get(index as usize).copied().unwrap_or("说明");
        if let Some(anchor) = layout
            .buttons
            .iter()
            .find(|b| b.kind == Kind::Help && b.group == index)
            .map(|b| b.rect)
        {
            draw_tooltip(dc, anchor, title, setting_note(index, state), pal, layout);
        }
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
    // Left of the button, vertically centred on it, kept on screen.
    let left = (anchor.left - p(10) - width).max(p(12));
    let top = (anchor.top + (anchor.bottom - anchor.top) / 2 - height / 2).max(p(8));
    let top = if apple && left + width > anchor.left && anchor.top >= height + p(12) {
        anchor.top - height - p(4)
    } else {
        top
    };
    let top = if apple {
        top.min((layout.window.bottom - p(8) - height).max(p(8)))
    } else {
        top
    };
    let panel = rc(left, top, left + width, top + height);
    if layout.style == ThemeStyle::Apple {
        dc.clipped_corner(panel, 8, pal.panel);
        dc.outline(panel, 8, pal.rule, 1);
    } else {
        dc.fill(panel, pal.panel);
        dc.frame(panel, pal.ink);
        // The accent edge on the side that faces the button.
        dc.fill(
            rc(panel.right - p(5), panel.top, panel.right, panel.bottom),
            pal.accent,
        );
        // The stem that points at the button.
        dc.fill(
            rc(
                panel.right,
                anchor.top + (anchor.bottom - anchor.top) / 2 - p(1),
                anchor.left,
                anchor.top + (anchor.bottom - anchor.top) / 2 + p(1),
            ),
            pal.ink,
        );
    }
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
fn setting_note(index: u8, state: &Snapshot) -> &'static str {
    if state.settings_platform != SettingsPlatform::Windows {
        match index {
            0 => return "此平台的 RCRemote 不支持设置开机自启。请手动打开应用。",
            1 | 2 if state.update_status == UpdateStatus::Unsupported => {
                return "此版本不支持在应用内检查或安装更新。请到 RCRemote 的 GitHub Releases 页面下载新版。";
            }
            4 if state.settings_platform == SettingsPlatform::MacOS => {
                return "跟随系统时，外观随 macOS 的深浅色设置变化。也可以固定为浅色或深色。";
            }
            4 => return "跟随系统时，使用 Linux 桌面环境提供的深浅色设置。也可以固定为浅色或深色。",
            5 => return "此平台关闭主窗口时会直接退出。此版本不支持更改关闭行为或最小化到托盘。",
            _ => {}
        }
    }
    match index {
        0 => "开启后，登录 Windows 时自动打开 RCRemote。关闭后需要手动打开。",
        1 => "开启后，启动时及运行期间每隔 4 小时从 GitHub 检查更新。关闭后仍可手动检查。下载和安装重启前都需要你确认。",
        2 => "发现新版本后可查看更新并确认下载。下载完成后，点击「安装并重启」应用新版。",
        3 => "首页「本机远程访问」里的「接入中继」，可以把中继节点给出的接入信息粘贴进来，生成跨网连接码。中继节点可以在本机运行，也可以在另一台有公网地址的机器上运行。",
        4 => "跟随系统时，外观随 Windows 的深浅色设置变化。也可以固定为浅色或深色。",
        5 => "点 × 时：每次询问、缩到托盘继续接受连接，或者直接退出。",
        _ => "",
    }
}

/// Disabled canvas controls still explain themselves, without accepting clicks or focus.
pub(super) fn unsupported_setting_hints(ui: &eframe::egui::Ui, layout: &Layout, state: &Snapshot) {
    if state.settings_platform == SettingsPlatform::Windows {
        return;
    }
    for b in layout.buttons.iter().filter(|b| !b.enabled) {
        let row = match b.action {
            Action::ToggleStartup => 0,
            Action::ToggleAutoUpdate => 1,
            Action::CheckUpdate if state.update_status == UpdateStatus::Unsupported => 2,
            Action::CloseBehavior => 5,
            _ => continue,
        };
        ui.interact(b.rect.rect(), ui.id().with(("unsupported-setting", row, b.group)), eframe::egui::Sense::hover())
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
    let t = motion.scene_ms;
    let node_page = layout.page == Page::RelayNode;
    let left = layout.relay_panel.left;
    let right = layout.relay_panel.right;
    let top = layout.relay_panel.top;

    let title_right = if layout.style == ThemeStyle::Apple { right - super::layout::TOUCH - 8 } else { right };
    dc.reveal(rc(left, top, title_right, top + p(72)), progress(t, 0, 320), p(16), |dc| {
        dc.type_tracked(
            rc(left, top, title_right, top + p(18)),
            if node_page { "// RELAY NODE" } else { "// RELAY ACCESS" },
            pal.ink2,
            p(11),
            Face::Eyebrow,
            p(2),
            Align::Left,
        );
        dc.type_line(
            rc(left, top + p(20), title_right, top + p(58)),
            if node_page {
                "在这台电脑上运行中继节点"
            } else {
                "让这台电脑通过中继节点跨网接入"
            },
            pal.ink,
            p(26),
            Face::Bold,
            Align::Left,
        );
    });

    let labels: [&str; 3] = if node_page {
        ["监听端口", "公网地址和端口", ""]
    } else {
        ["", "", "节点接入信息"]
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
    } else if !state.relay_registration_notice.is_empty() {
        state.relay_registration_notice.clone()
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
        dc.reveal(strip, progress(motion.status_ms, 0, 280), p(16), |dc| {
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
        });
    }
    if !node_page {
        if let Some(text) = &state.relay_node_line {
            let y = layout.relay_note.top + if status.is_empty() { 0 } else if layout.style == ThemeStyle::Apple { p(48) } else { p(90) };
            draw_status_line(dc, rc(left, y, right, y + p(34)), text, pal, p(15));
        }
    } else if state.relay_node_running {
        let text = format!(
            "本机中继 v{} / 协议 {}",
            rcremote::VERSION_STR,
            rcremote::quic::relay::VERSION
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
            "在云服务器上放行中继的 UDP 端口。家用宽带可用路由器端口转发，也可选支持 UDP 的内网穿透服务。公网地址填实际可达的 IP 或域名和端口。"
        } else {
            "把中继节点给出的整行接入信息粘贴到输入框，点「接入中继」。上线后复制生成的连接码，交给主控端。主控端只需要连接码。"
        };
        if let Some(anchor) = layout
            .buttons
            .iter()
            .find(|b| b.kind == Kind::Help && b.group == 9)
            .map(|b| b.rect)
        {
            draw_tooltip(dc, anchor, "说明", text, pal, layout);
        }
    }
}

/// A text field: panel fill inside an ink frame.
pub fn draw_input(dc: &Canvas, input: RECT, pal: Palette, dpi: u32) {
    let _ = dpi;
    dc.fill(grow(input, 1), pal.ink);
    dc.fill(input, pal.panel);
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
            || hovered && motion.press_band(b.action).is_some()
                && (!matches!(b.kind, Kind::Segment | Kind::SegmentOn | Kind::Help) || b.on),
            |feedback| feedback.pressed == Some((b.action, b.group)),
        );
        draw_apple_button(dc, b, hovered, focused, pressed, pal);
        return;
    }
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
    let label = |color: u32| {
        dc.type_mixed(b.rect, b.label, color, p(15), Face::Ui, Face::Bold, 0, Align::Center);
    };
    let menu_label = |color: u32| {
        let cell = rc(b.rect.left, b.rect.top, b.rect.right - p(26), b.rect.bottom);
        dc.type_mixed(cell, b.label, color, p(15), Face::Ui, Face::Bold, 0, Align::Center);
        dc.caret(b.rect.right - p(24), cy - p(2), p(4), color);
    };

    match b.kind {
        Kind::Switch => {
            // Square track and knob. On: accent track, ink knob. Off: chip
            // track, panel knob. The knob position carries the state as well
            // as the colour.
            let track = b.rect;
            dc.clipped_corner(track, cut, if b.on { pal.accent } else { pal.chip });
            dc.outline(track, cut, if b.enabled { pal.ink } else { pal.rule }, 1);
            let knob = p(20);
            let inset = p(7);
            let x = if b.on {
                track.right - inset - knob
            } else {
                track.left + inset
            };
            let y = (track.top + track.bottom - knob) / 2;
            dc.fill(rc(x, y, x + knob, y + knob), if b.on { pal.ink } else { pal.panel });
            if focused {
                dc.outline(grow(track, p(4)), 0, pal.trace, p(2));
            }
            return;
        }
        Kind::Segment | Kind::SegmentOn => {
            // Segmented choice: the selected segment is ink with reversed text.
            // No accent here; the accent belongs to navigation and main actions.
            let on = b.kind == Kind::SegmentOn;
            let border = if b.enabled { pal.ink } else { pal.rule };
            dc.fill(b.rect, if on { pal.ink } else if b.enabled { pal.panel } else { pal.chip });
            // The group's frame is drawn by its last segment, so the cut corner
            // belongs to the group rather than to each cell.
            if b.group == 2 {
                dc.outline(b.rect, cut, border, 1);
            } else {
                dc.vline(b.rect.right - 1, b.rect.top, b.rect.bottom, border);
                dc.hline(b.rect.left, b.rect.right, b.rect.top, border);
                dc.hline(b.rect.left, b.rect.right, b.rect.bottom - 1, border);
                dc.vline(b.rect.left, b.rect.top, b.rect.bottom, border);
            }
            dc.type_mixed(
                b.rect,
                b.label,
                if on { on_ink(pal) } else if b.enabled { pal.ink } else { pal.ink2 },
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
            dc.clipped_corner(b.rect, cut, if hovered { pal.accent } else { pal.chip });
            chevron(if hovered { pal.on_accent } else { pal.ink }, 0, 0);
            if focused {
                dc.outline(grow(b.rect, p(3)), cut, pal.trace, p(2));
            }
            return;
        }
        Kind::Help => {
            // A circle with a question mark. Filled with the accent while its
            // note is open, so the open state is obvious.
            let colour = if hovered { pal.accent } else { pal.panel };
            let ring = if hovered { pal.ink } else { pal.ink2 };
            dc.disc(b.rect, colour, ring, p(2));
            // The question mark is drawn as a polyline so it matches the ring's
            // weight and needs no font coverage. The hook is five segments.
            let ink = pal.ink;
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
            dc.polyline(&hook, ink, p(2));
            // The dot.
            dc.fill(rc(cx - p(2), cy + p(5), cx + p(2), cy + p(9)), ink);
            if focused {
                dc.outline(grow(b.rect, p(5)), 0, pal.trace, p(2));
            }
            return;
        }
        _ => {}
    }

    let (base, ink) = match b.kind {
        Kind::Primary => (pal.accent, pal.on_accent),
        _ => (pal.chip, pal.ink),
    };
    let wiped_ink = pal.on_accent;

    dc.clipped_corner(b.rect, cut, base);
    if !b.enabled {
        // Disabled: hatch over the shape, under the text so it stays readable.
        dc.hatch(b.rect, base, p(7));
    }
    if b.kind == Kind::Menu {
        menu_label(ink);
    } else {
        label(ink);
    }
    if hovered && b.enabled {
        dc.reveal(b.rect, motion.hover_fill(b.action, b.group), 0, |dc| {
            dc.clipped_corner(b.rect, cut, pal.accent);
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
            dc.fill(
                rc(left, band.top, right, band.bottom),
                if hovered { pal.ink } else { pal.accent },
            );
        }
    }
    if focused {
        dc.outline(grow(b.rect, p(3)), cut, pal.trace, p(2));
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
            dc.disc(
                circle,
                if active { pal.accent } else { pal.panel },
                pal.trace,
                weight,
            );
            dc.type_line(
                circle,
                "?",
                if active { pal.on_accent } else { pal.trace },
                16,
                Face::Bold,
                Align::Center,
            );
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

/// Where the "disconnected" toast appears: centred under the command bar.
pub fn disconnect_toast_bounds(layout: &Layout) -> RECT {
    let p = |n| scale(n, layout.dpi);
    let x = layout.window.right / 2;
    let y = layout.header.bottom + p(STRIP_H + 20);
    rc(x - p(72), y, x + p(72), y + p(38))
}

pub fn disconnect_toast(dc: &Canvas, layout: &Layout) {
    let pal = palette();
    let rect = disconnect_toast_bounds(layout);
    dc.fill(rect, pal.ink);
    dc.fill(
        rc(rect.left, rect.top, rect.left + scale(6, layout.dpi), rect.bottom),
        pal.accent,
    );
    dc.type_line(
        rect,
        "已断开",
        on_ink(pal),
        scale(15, layout.dpi),
        Face::Bold,
        Align::Center,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui;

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
            assert!(setting_note(4, &state).contains(appearance));
            if windows {
                assert!(setting_note(0, &state).contains("登录 Windows 时自动打开"));
                assert!(setting_note(1, &state).contains("每隔 4 小时"));
                assert!(setting_note(1, &state).contains("仍可手动检查"));
                assert!(setting_note(2, &state).contains("安装并重启"));
                assert!(setting_note(5, &state).contains("每次询问"));
            } else {
                assert!(setting_note(0, &state).contains("不支持设置开机自启"));
                assert!(setting_note(5, &state).contains("关闭主窗口时会直接退出"));
                for row in [1, 2] {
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
                    (Action::ToggleStartup, 0, 0), (Action::ToggleAutoUpdate, 0, 1),
                    (Action::CheckUpdate, 0, 2), (Action::CloseBehavior, 0, 5),
                    (Action::CloseBehavior, 1, 5), (Action::CloseBehavior, 2, 5),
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
        }
    }
}





