//! Drawing for the home screen, settings, and relay pages.

use super::layout::{home_heading_space, home_inset, scale, Action, Button, Kind, Layout, Page, SettingRow};
use super::motion::MotionFrame;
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

/// App identity, current destination, and the actions available from it.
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
    if layout.style == ThemeStyle::Apple {
        dc.fill(rc(0, 0, w, bottom), pal.bar);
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

    dc.fill(layout.header, pal.panel);
    dc.hline(0, w, bottom - 1, pal.rule);
    let title_x = if let Some(back) = layout.buttons.iter().find(|b| b.action == Action::Back) {
        back.rect.right + p(10)
    } else {
        let side = p(24).max(20);
        let x = p(24).max(16);
        let y = (bottom - side) / 2;
        dc.app_icon(rc(x, y, x + side, y + side));
        x + side + p(10)
    };
    let title_end = layout.crumb_left - p(16).max(10);
    let title_size = (14..=p(21).max(16)).rev()
        .find(|&size| dc.text_width("RCRemote", size, Face::Bold) <= title_end - title_x)
        .unwrap_or(14);
    dc.type_line(rc(title_x, 0, title_end, bottom),
        "RCRemote", pal.ink, title_size, Face::Bold, Align::Left);

    if layout.home() {
        if let Some(settings) = layout.buttons.iter().find(|b| b.action == Action::Settings) {
            let rect = settings.rect;
            let key = Some((Action::Settings, 0));
            if hover == key || focus == key {
                dc.surface(rect, pal.chip, if focus == key { pal.trace } else { pal.chip }, 22);
            }
            let x = (rect.left + rect.right) / 2;
            let y = (rect.top + rect.bottom) / 2;
            for (dy, dx) in [(-7, -4), (0, 5), (7, -2)] {
                dc.polyline(&[(x - 10, y + dy), (x + 10, y + dy)], pal.ink, 2);
                dc.disc(rc(x + dx - 3, y + dy - 3, x + dx + 3, y + dy + 3), pal.panel, pal.ink, 2);
            }
        }
        return;
    }
    let height = p(36).max(30);
    let top = (bottom - height) / 2;
    let crumb = rc(layout.crumb_left, top, layout.crumb_left + layout.crumb_capsule_width, top + height);
    let tab_size = p(15).max(13);
    let center = (crumb.left + crumb.right) / 2;
    let half = (dc.text_width(layout.crumb, tab_size, Face::Bold) / 2 + 4).min(crumb.width() / 2);
    dc.fill(rc(center - half, bottom - 3, center + half, bottom), pal.trace);
    dc.type_line(crumb, layout.crumb, pal.trace, tab_size, Face::Bold, Align::Center);

    let mut nav_end = crumb.right;
    for b in layout.buttons.iter().filter(|b| b.rect.bottom <= bottom) {
        draw_button(dc, b, hover, focus, motion, layout, pal);
        nav_end = nav_end.max(b.rect.right);
    }
    let version = format!("v{}", rcremote::VERSION_STR);
    let right = account_left - p(12);
    let left = nav_end + p(14);
    let size = p(14).max(13);
    if right - left >= dc.text_width(&version, size, Face::Body) {
        dc.type_line(rc(left, 0, right, bottom), &version, pal.ink2, size, Face::Body, Align::Right);
    }
}

/// The connection form and access routes share a baseline. Each action stays
/// with the device or route it affects.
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
    let apple = layout.style == ThemeStyle::Apple;
    let [guest, host] = layout.panels;
    let inset = home_inset(layout.dpi, apple);
    let radius = p(20).max(12) as u8;
    let heading = |rect: RECT, text: &str| {
        dc.type_line(
            rc(rect.left + inset, rect.top + p(18), rect.right - inset,
                rect.top + p(58).max(44)),
            text, pal.ink, p(23).max(18), Face::Bold, Align::Left,
        );
    };
    for panel in [guest, host] {
        dc.surface(panel, pal.panel, pal.rule, radius);
    }
    heading(guest, tr!("连接远端设备", "Connect to a Device"));
    heading(host, tr!("本机远程访问", "Remote Access"));

    let input = layout.input;
    dc.type_line(
        rc(input.left, input.top - p(30).max(25), guest.right - inset, input.top - p(7)),
        tr!("对方的连接码", "Connection Code"), pal.ink, p(15).max(13), Face::Bold, Align::Left,
    );
    draw_input(dc, input, pal, layout.dpi);
    let connect_bottom = layout.buttons.iter()
        .find(|b| matches!(b.action, Action::Connect | Action::CancelConnect))
        .map_or(guest.top, |b| b.rect.bottom);
    let status_step = p(31).max(25);
    for (index, text) in state.preview.iter().enumerate() {
        let y = connect_bottom + p(8) + status_step * index as i32;
        if y + status_step > guest.bottom - p(8) { break; }
        draw_status_line(dc,
            rc(input.left, y, guest.right - inset, y + status_step - 3),
            text, pal, p(14).max(13),
        );
    }

    let x = host.left + inset;
    let end = host.right - inset;
    let row_top = host.top + home_heading_space(layout.dpi, apple);
    let route = |y: i32, name: &str, status: &str, live: bool, status_line: Option<RECT>| {
        let text_right = layout.buttons.iter()
            .filter(|b| b.rect.top == y && b.rect.left >= host.left)
            .map(|b| b.rect.left - p(6)).min().unwrap_or(end);
        let diameter = p(10).max(7);
        let mark_y = y + p(7).max(5);
        let mark = rc(x, mark_y, x + diameter, mark_y + diameter);
        dc.disc(mark, if live { pal.accent } else { pal.panel },
            if live { pal.accent } else { pal.ink2 }, 1);
        let text_left = x + p(22);
        let line_h = p(24).max(19);
        dc.type_line(rc(text_left, y, text_right, y + line_h),
            name, pal.ink, p(17).max(14), Face::Bold, Align::Left);
        dc.type_line(
            status_line.unwrap_or_else(|| rc(text_left, y + line_h, text_right, y + line_h * 2)),
            status, pal.ink2, p(15).max(13), Face::Body, Align::Left,
        );
    };
    let lan_live = state.host_kind == HOST_KIND_LISTEN;
    let lan_status = match (lan_live, state.host_address.map(|address| address.port())) {
        #[cfg(target_os = "macos")]
        (false, _) if state.macos_host && state.relay_registration.is_some() => tr!("未开启", "Off").to_owned(),
        #[cfg(target_os = "macos")]
        (true, _) if state.macos_host => state.host_status.clone(),
        (true, Some(port)) => tr!(format!("正在监听 UDP {port}"), format!("Listening on UDP {port}")),
        _ => state.host_status.clone(),
    };
    route(row_top, tr!("局域网直连", "LAN Direct"), &lan_status, lan_live, None);

    let public_y = row_top + 2 * super::layout::home_row_step(layout.dpi);
    let (public_label, public_live) = match (state.settings_platform, &state.public_status) {
        #[cfg(target_os = "macos")]
        (SettingsPlatform::MacOS, _) if state.macos_host =>
            (tr!("可使用自建中继跨网连接", "Use a relay across networks").to_owned(), false),
        (SettingsPlatform::Linux | SettingsPlatform::MacOS, _) =>
            (tr!("此版本仅支持主控，无法接受公网直连", "This build can only control devices").to_owned(), false),
        (_, PublicStatus::Open) => {
            let address = state.public_address.map_or_else(
                || tr!("已开放", "Open").to_owned(),
                |address| tr!(format!("已开放  {address}"), address.to_string()),
            );
            (address, true)
        }
        (_, PublicStatus::Working) => (tr!("正在请路由器开放端口", "Opening port…").to_owned(), false),
        (_, PublicStatus::Unavailable(_)) =>
            (tr!("路由器不支持自动开放", "Auto-forwarding failed").to_owned(), false),
        (_, PublicStatus::Closed) => (tr!("未开启", "Off").to_owned(), false),
    };
    dc.hline(x, end, public_y - 1, pal.rule);
    let status_line = if state.settings_platform == SettingsPlatform::Windows {
        layout.public_status_line
    } else {
        let line_h = p(24).max(19);
        Some(rc(x, public_y + line_h, end, public_y + line_h * 2))
    };
    route(public_y, tr!("公网直连", "Public Direct"), &public_label, public_live, status_line);

    for b in layout.buttons.iter().filter(|b| b.rect.top >= guest.top) {
        draw_button(dc, b, hover, focus, motion, layout, pal);
    }
}

fn mix(base: u32, tone: u32, amount: f32) -> u32 {
    let tint = color(base).lerp_to_gamma(color(tone), amount);
    u32::from(tint.r()) | u32::from(tint.g()) << 8 | u32::from(tint.b()) << 16
}

fn selected_tint(pal: Palette) -> u32 {
    mix(pal.panel, pal.accent, 0.13)
}

fn draw_status_line(dc: &Canvas, rect: RECT, text: &str, pal: Palette, size: i32) {
    let tint = selected_tint(pal);
    dc.surface(rect, tint, tint, 12);
    dc.type_line(rc(rect.left + 10, rect.top, rect.right - 10, rect.bottom),
        text, pal.ink, size, Face::Body, Align::Left);
}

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
        format!("软件更新  V{}", rcremote::VERSION_STR),
        format!("App Update  v{}", rcremote::VERSION_STR),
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
        tr!("管理员窗口与 UAC", "Elevated Windows & UAC"),
    ];
    let label = |setting: SettingRow| match setting {
        SettingRow::VirtualDisplay => super::virtual_display_settings::title(),
        _ => labels[setting as usize],
    };
    let windows = state.settings_platform == SettingsPlatform::Windows;
    let update_status = state.update_status.label();

    let apple = layout.style == ThemeStyle::Apple;
    if !apple {
        let mut rows = layout.settings_entries().peekable();
        while let Some((section, first)) = rows.next() {
            let margin = layout.window.right - first.right;
            if first.left > margin {
                let heading = match section {
                    SettingRow::Startup => tr!("常规", "General"),
                    SettingRow::Language => tr!("界面", "Interface"),
                    _ => tr!("远程访问", "Remote access"),
                };
                dc.type_line(rc(margin, first.top, first.left - 8, first.bottom),
                    heading, pal.trace, 15, Face::Bold, Align::Left);
            }
            let mut bottom = first.bottom;
            while let Some((_, row)) = rows.next_if(|(_, row)| row.top == bottom) {
                bottom = row.bottom;
            }
            dc.surface(rc(first.left, first.top, first.right, bottom),
                pal.panel, pal.panel, p(20).max(12) as u8);
        }
    }

    let mut rows = layout.settings_entries().peekable();
    while let Some((setting, row)) = rows.next() {
        let title = label(setting);
        let value = match setting {
            SettingRow::Diagnostics if !apple && crate::telemetry::enabled_by_org() =>
                tr!("组织已启用上传", "Org uploads enabled"),
            SettingRow::Diagnostics if !apple => tr!("组织未启用上传", "Org uploads disabled"),
            SettingRow::Diagnostics => super::diagnostic_settings::status(),
            SettingRow::Startup if windows && (apple || state.startup == super::state::Startup::OtherCopy) =>
                state.startup.label(),
            SettingRow::Startup if windows => "",
            SettingRow::Startup => tr!("此版本不支持", "Unavailable in this build"),
            SettingRow::AutoUpdate if state.update_status == UpdateStatus::Unsupported => {
                tr!("此版本不支持", "Unavailable in this build")
            }
            SettingRow::AutoUpdate if apple && state.auto_update => tr!("已开启", "On"),
            SettingRow::AutoUpdate if apple => tr!("已关闭", "Off"),
            SettingRow::AutoUpdate => "",
            SettingRow::Update if !apple && matches!(state.update_status, UpdateStatus::Idle) => "",
            SettingRow::Update => &update_status,
            SettingRow::Relay => match &state.relay_registration {
                Some(registration) if registration.code.is_some() => tr!("已上线", "Online"),
                Some(_) => tr!("正在接入", "Connecting…"),
                None => tr!("未接入", "Offline"),
            },
            SettingRow::Close if !windows => tr!("直接退出", "Always Quit"),
            SettingRow::Close | SettingRow::Appearance | SettingRow::Language
            | SettingRow::VirtualDisplay => "",
            SettingRow::SecureDesktop => {
                #[cfg(windows)]
                { super::secure_desktop_settings::status() }
                #[cfg(not(windows))]
                { "" }
            }
        };
        let inset = if apple { 8 } else { p(22).max(14) };
        let x = row.left + inset;
        let control_left = layout.buttons.iter()
            .filter(|b| b.rect.top >= row.top && b.rect.bottom <= row.bottom)
            .map(|b| b.rect.left)
            .min()
            .map_or(row.right - inset, |left| left - p(10));
        let title_size = if apple { 16 } else { p(17).max(14) };
        let value_size = if apple { 14 } else { p(15).max(13) };
        let mid = row.top + row.height() / 2;
        let title_face = if apple { Face::Bold } else { Face::Body };
        let compact = !apple && row.height() < 48;
        let (title_rect, value_rect) = if compact && !value.is_empty() {
            let title_right = (x + dc.text_width(title, title_size, title_face) + 2).min(control_left);
            let value_left = title_right + p(14).max(8);
            (rc(x, row.top, title_right, row.bottom), rc(value_left, row.top, control_left, row.bottom))
        } else if value.is_empty() {
            (rc(x, row.top, control_left, row.bottom), RECT::default())
        } else {
            (rc(x, row.top, control_left, mid + 1), rc(x, mid + 1, control_left, row.bottom))
        };
        dc.type_line(title_rect, title, pal.ink, title_size, title_face, Align::Left);
        dc.type_line(value_rect, value, pal.ink2, value_size, Face::Body, Align::Left);
        if rows.peek().is_some_and(|(_, next)| next.top == row.bottom) {
            dc.hline(x, row.right - inset, row.bottom - 1, mix(pal.panel, pal.rule, 0.55));
        }
    }

    if !apple {
        for first in layout.buttons.iter().filter(|b| b.group == 0 && matches!(b.kind, Kind::Segment | Kind::SegmentOn)) {
            let right = layout.buttons.iter().rfind(|b| b.action == first.action)
                .map_or(first.rect.right, |last| last.rect.right);
            let track = rc(first.rect.left, first.rect.top + 1, right, first.rect.bottom - 1);
            let fill = if first.enabled { pal.panel } else { mix(pal.panel, pal.ink, 0.05) };
            dc.surface(track, fill, pal.rule, (track.height() / 2) as u8);
        }
    }
    for b in &layout.buttons {
        if b.rect.top > layout.header.bottom {
            draw_button(dc, b, hover, focus, motion, layout, pal);
        }
    }

    let note = [focus, hover].into_iter().flatten().find_map(|(action, group)| match action {
        Action::ToggleDiagnosticOptOut => Some(SettingRow::Diagnostics as u8),
        Action::ToggleNote => Some(group),
        _ => None,
    });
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
            draw_tooltip(dc, anchor, label(setting), &details, pal, layout);
            return;
        }
        draw_tooltip(dc, anchor, label(setting), help, pal, layout);
    }
}

/// The explanation as a floating panel beside the block it belongs to. It
/// opens to the left of the button so it covers the row's text, never the
/// controls on the right. Drawn after everything else so it sits on top.
fn draw_tooltip(dc: &Canvas, anchor: RECT, title: &str, text: &str, pal: Palette, layout: &Layout) {
    let surface = dc.width();
    let apple = layout.style == ThemeStyle::Apple;
    let p = |n| if apple { n } else { scale(n, layout.dpi) };
    let width = p(360).max(270).min(surface - p(24));
    let size = p(15).max(13);
    let title_bottom = p(34).max(28);
    let height = title_bottom + dc.block_height(text, width - p(32), size, Face::Body) + p(12);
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
            panel.top + title_bottom,
        ),
        title,
        pal.ink,
        size,
        Face::Bold,
        Align::Left,
    );
    dc.type_block(
        rc(
            panel.left + p(16),
            panel.top + title_bottom,
            panel.right - p(14),
            panel.bottom - p(10),
        ),
        text,
        pal.ink,
        size,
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
        VirtualDisplay => "",
        SecureDesktop => tr!("系统安装版可在普通启动时控制管理员窗口、锁屏和 UAC，同时保留文件拖放。先用登记账号打开一次 RCRemote，才可尝试开机登录前连接；登录前仅提供画面与键鼠，登录交接可能短暂断开。", "Machine Setup enables elevated-window, lock-screen and UAC control during a normal launch, alongside file drag/drop. Open RCRemote once as the enrolled user for pre-login access. Only video and keyboard/mouse are available before sign-in; sign-in handover may briefly disconnect."),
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
    let apple = layout.style == ThemeStyle::Apple;
    let node_page = layout.page == Page::RelayNode;
    let panel = layout.relay_panel;
    let inset = if apple { 0 } else { p(24).max(16) };
    let (left, top) = (panel.left + inset, panel.top + inset);
    let help = layout.buttons.iter().find(|b| b.kind == Kind::Help && b.group == 9);
    let title_right = help.map_or(panel.right - inset, |b| b.rect.left - p(8));
    if !apple {
        let mut form = panel;
        form.bottom = (layout.relay_note.top + p(8)).min(panel.bottom);
        dc.surface(form, pal.panel, pal.panel, p(20).max(12) as u8);
    }
    dc.type_line(
        rc(left, top, title_right, top + p(36).max(30)),
        if node_page {
            tr!("在这台电脑上运行中继节点", "Run a Relay Node on This Device")
        } else {
            tr!("让这台电脑通过中继节点跨网接入", "Use a Relay for Remote Access")
        },
        pal.ink,
        p(23).max(18),
        Face::Bold,
        Align::Left,
    );

    let labels: [&str; 3] = if node_page {
        [tr!("监听端口", "Listen Port"), tr!("公网地址和端口", "Public Address and Port"), ""]
    } else {
        ["", "", tr!("节点接入信息", "Relay Invitation")]
    };
    for (input, label) in layout.relay_inputs.iter().zip(labels) {
        let Some(input) = *input else { continue };
        dc.type_line(
            rc(input.left, input.top - p(30).max(25), input.right, input.top - p(7)),
            label,
            pal.ink,
            p(15).max(13),
            Face::Bold,
            Align::Left,
        );
        draw_input(dc, input, pal, layout.dpi);
    }

    let local_node_status = state.relay_node_running.then(|| {
        let version = rcremote::VERSION_STR;
        let protocol = rcremote::quic::relay::VERSION;
        tr!(
            format!("本机中继 v{version}，协议 {protocol}"),
            format!("Local relay v{version}, protocol {protocol}"),
        )
    });
    let status = if node_page { local_node_status.as_deref() } else { state.relay_node_line.as_deref() };
    if let Some(text) = status {
        let note = layout.relay_note;
        draw_status_line(dc, rc(note.left, note.top, note.right, note.top + p(36).max(32)),
            text, pal, p(15).max(13));
    }

    for b in &layout.buttons {
        if b.rect.top > layout.header.bottom {
            draw_button(dc, b, hover, focus, motion, layout, pal);
        }
    }

    if [hover, focus].contains(&Some((Action::ToggleNote, 9))) {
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
        if let Some(help) = help {
            draw_tooltip(dc, help.rect, tr!("说明", "Help"), text, pal, layout);
        }
    }
}

/// Field outline around the existing native text editor.
pub fn draw_input(dc: &Canvas, input: RECT, pal: Palette, dpi: u32) {
    dc.surface(grow(input, 1), pal.panel, pal.ink2, scale(12, dpi).max(12) as u8);
}

/// Selected values, pointer state, and keyboard focus each have a distinct mark.
fn draw_button(
    dc: &Canvas,
    b: &Button,
    hover: Option<(Action, u8)>,
    focus: Option<(Action, u8)>,
    motion: MotionFrame,
    layout: &Layout,
    pal: Palette,
) {
    let key = (b.action, b.group);
    let focused = b.enabled && focus == Some(key);
    let hovered = b.enabled && hover == Some(key);
    let pressed = b.enabled && layout.interaction.as_ref().map_or_else(
        || hovered && motion.press_band(b.action, b.group).is_some(),
        |feedback| feedback.pressed == Some(key),
    );
    if layout.style == ThemeStyle::Apple {
        draw_apple_button(dc, b, hovered, focused, pressed, pal);
        return;
    }
    draw_material_button(dc, b, hovered, focused, pressed, pal, layout.dpi);
}

fn draw_material_button(
    dc: &Canvas, b: &Button, hovered: bool, focused: bool, pressed: bool, pal: Palette, dpi: u32,
) {
    let p = |n| scale(n, dpi);
    let (cx, cy) = ((b.rect.left + b.rect.right) / 2, (b.rect.top + b.rect.bottom) / 2);
    let ink = if b.enabled { pal.ink } else { pal.ink2 };
    let state = if pressed { 0.14 } else if hovered { 0.08 } else { 0.0 };
    let neutral = if b.enabled { pal.panel } else { mix(pal.panel, pal.ink, 0.05) };
    let state_fill = |base| mix(base, pal.ink, state);
    let pill = |rect: RECT, tint, border| {
        let radius = (rect.height().min(rect.width()) / 2) as u8;
        if focused {
            dc.surface(rect, pal.accent, pal.accent, radius);
            dc.surface(grow(rect, -2), tint, pal.panel, radius.saturating_sub(2));
        } else {
            dc.surface(rect, tint, border, radius);
        }
    };
    let mut face = grow(b.rect, -2);
    let line = p(2).max(1);
    let text_size = p(15).max(13);

    match b.kind {
        Kind::Switch => {
            let half_w = p(24).max(17);
            let half_h = p(14).max(10);
            let track = rc(cx - half_w, cy - half_h, cx + half_w, cy + half_h);
            let fill = state_fill(if b.on { pal.accent } else { neutral });
            if focused {
                let outline = grow(track, 3);
                dc.surface(outline, pal.panel, pal.accent, (outline.height() / 2) as u8);
            }
            dc.surface(track, fill, if b.on { fill } else { pal.ink2 }, half_h as u8);
            let radius = if b.on { half_h - 3 } else { half_h - 5 };
            let thumb = if b.on { track.right - half_h } else { track.left + half_h };
            let thumb_color = if b.on { pal.on_accent } else { pal.ink2 };
            dc.disc(rc(thumb - radius, cy - radius, thumb + radius, cy + radius),
                thumb_color, thumb_color, 1);
        }
        Kind::Segment | Kind::SegmentOn => {
            face = grow(b.rect, -3);
            if b.on || hovered || pressed || focused {
                let tint = state_fill(if b.on { selected_tint(pal) } else { neutral });
                pill(face, tint, tint);
            }
            let text_face = if b.on { Face::Bold } else { Face::Body };
            let (label, check) = if b.on && face.width() >= dc.text_width(b.label, text_size, text_face) + 26 {
                (rc(face.left + 17, face.top, face.right - 3, face.bottom), Some(face.left + 10))
            } else {
                (rc(face.left + 2, face.top, face.right - 2, face.bottom), None)
            };
            dc.type_line(label, b.label, ink, text_size, text_face, Align::Center);
            if let Some(x) = check {
                dc.polyline(&[(x - 4, cy), (x - 1, cy + 3), (x + 4, cy - 3)], ink, line);
            }
        }
        Kind::Back | Kind::Help => {
            let radius = p(16).max(12).min(face.width().min(face.height()) / 2);
            face = rc(cx - radius, cy - radius, cx + radius, cy + radius);
            let tint = state_fill(if b.on { selected_tint(pal) } else { pal.panel });
            if hovered || b.on || focused {
                pill(face, tint, tint);
            }
            if b.kind == Kind::Back {
                dc.polyline(&[(cx, cy - 6), (cx - 6, cy), (cx, cy + 6)], ink, line);
                dc.polyline(&[(cx - 6, cy), (cx + 7, cy)], ink, line);
            } else {
                let mark = rc(cx - 8, cy - 8, cx + 8, cy + 8);
                dc.disc(mark, tint, pal.ink2, 1);
                dc.polyline(&[(cx, cy - 1), (cx, cy + 4)], ink, 2);
                dc.disc(rc(cx - 1, cy - 5, cx + 1, cy - 3), ink, ink, 1);
            }
        }
        _ => {
            let primary = b.enabled && b.kind == Kind::Primary;
            let borderless = b.action == Action::Settings;
            let fill = if primary {
                mix(pal.accent, pal.on_accent, state)
            } else {
                state_fill(neutral)
            };
            if !borderless || hovered || focused || pressed {
                let border = if primary || borderless { fill } else { pal.rule };
                pill(face, fill, border);
            }
            let fg = if primary { pal.on_accent } else { ink };
            let trailing_icon = b.kind == Kind::Menu || b.action == Action::Connect;
            let label_right = face.right - if trailing_icon { p(26).max(24) } else { 2 };
            dc.type_line(rc(face.left + 2, face.top, label_right, face.bottom),
                b.label, fg, text_size, Face::Bold, Align::Center);
            let x = face.right - p(17).max(14);
            if b.kind == Kind::Menu {
                dc.polyline(&[(x - 4, cy - 2), (x, cy + 2), (x + 4, cy - 2)], fg, line);
            } else if b.action == Action::Connect {
                dc.polyline(&[(x - 6, cy), (x + 5, cy)], fg, line);
                dc.polyline(&[(x, cy - 5), (x + 5, cy), (x, cy + 5)], fg, line);
            }
        }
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
            assert_eq!(rows.len(), 10);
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
    fn english_material_canvas_fits_minimum_window() {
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
                    let address = layout.public_status_line.unwrap().rect();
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
                        let motion = super::super::motion::Motion::new(true).sample();
                        chrome(&canvas, &layout, &state, hover, None, motion, 420);
                    });
                });
                let mut saw_title = false;
                let mut saw_diagnostics_help = false;
                let mut relay_labels = [false; 2];
                let mut saw_full_public_address = false;
                let mut settings_labels = std::collections::HashSet::new();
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
                        saw_diagnostics_help |= label_text == super::super::diagnostic_settings::help()
                            && label_text.contains("7 days");
                        saw_full_public_address |= label_text == "255.255.255.255:65535";
                        if page == Page::Settings {
                            settings_labels.insert(label_text);
                        }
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
                    for label in ["Start at Login", "On Window Close", "Auto-check Updates",
                        &format!("App Update  v{}", rcremote::VERSION_STR),
                        super::super::virtual_display_settings::title(), "Elevated Windows & UAC",
                        "Relay", super::super::diagnostic_settings::label(), "Language", "Appearance"]
                    {
                        assert!(settings_labels.contains(label), "missing first-frame settings row: {label}");
                    }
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
    fn material_header_leaves_room_for_the_full_title_at_each_width() {
        let ctx = egui::Context::default();
        load_fonts(&ctx);
        for (width, height) in [(560, 400), (920, 580), (980, 610)] {
            let screen = rc(0, 0, width, height);
            let layout = Layout::for_style(screen, 96, &Snapshot::default(), ThemeStyle::Endfield);
            for pal in [LIGHT, DARK] {
                let raw = egui::RawInput { screen_rect: Some(screen.rect()), ..Default::default() };
                let output = ctx.run(raw, |ctx| {
                    let canvas = Canvas::new(ctx.layer_painter(egui::LayerId::background()), ctx, width);
                    let motion = super::super::motion::Motion::new(true).sample();
                    draw_bar(&canvas, &layout, None, None, motion, pal, width - 120);
                });
                let visible_title = output.shapes.iter().any(|shape| {
                    matches!(&shape.shape, egui::Shape::Text(t) if t.galley.text() == "RCRemote"
                        && shape.clip_rect.contains_rect(t.visual_bounding_rect())
                        && layout.crumb_left as f32 - t.visual_bounding_rect().right() >= 9.0)
                });
                assert!(visible_title, "the {width}-point header clips or crowds its title");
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
                egui::Shape::Circle(c) if start.contains(c.center) &&
                    c.fill == if layout.style == ThemeStyle::Apple { egui::Color32::WHITE } else { color(pal.on_accent) } =>
                {
                    let min_radius = if layout.style == ThemeStyle::Apple { 10.0 } else { 7.0 };
                    assert!(c.center.x > start.center().x && c.radius >= min_radius);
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
                        group.contains_rect(r.rect) && r.fill == color(if layout.style == ThemeStyle::Apple {
                            pal.panel
                        } else {
                            selected_tint(pal)
                        }) && r.corner_radius.nw > 0;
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
        assert!(circular_thumb && capsule && segmented_track && selected_face);
        assert!(!cut_switch);
    }
}





