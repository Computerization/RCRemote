//! Geometry and hit testing for each page, shared by every desktop client.

use super::state::{CloseChoice, PublicStatus, SettingsPlatform, Snapshot, Startup, UpdateStatus};
use super::theme::{inside, rc, theme_style, ThemeStyle, RECT};
use crate::locale::{language, Language as LocaleLanguage};
use crate::tr;
use eframe::egui;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Action {
    Copy,
    PasteCode,
    Renew,
    RenewRelayCode,
    Connect,
    CancelConnect,
    LocalOptions,
    Settings,
    Organization,
    Back,
    ToggleStartup,
    ToggleAutoUpdate,
    ToggleDiagnosticOptOut,
    CheckUpdate,
    DownloadSetup,
    InstallUpdate,
    ConfigureVirtualDisplay,
    ConfirmUpdate,
    DeferUpdate,
    Appearance,
    Language,
    PublicRoute,
    CopyPublicCode,
    CloseBehavior,
    ToggleNote,
    RelayHostPage,
    RelayNodePage,
    NodeToggle,
    CopyInvitation,
    RegistrationToggle,
    CopyRelayCode,
    #[cfg(target_os = "macos")]
    MacHost,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Page {
    Home,
    Settings,
    Account,
    Organization,
    RelayHost,
    RelayNode,
}

/// Stable help IDs, independent of the order used to display the rows.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum SettingRow {
    Startup,
    AutoUpdate,
    Update,
    Relay,
    Appearance,
    Close,
    Language,
    Diagnostics,
    SecureDesktop,
    VirtualDisplay = 10,
}

impl SettingRow {
    fn order(style: ThemeStyle, windows: bool) -> &'static [Self] {
        use SettingRow::*;
        match style {
            ThemeStyle::Endfield if windows => &[Startup, Close, AutoUpdate, Update, VirtualDisplay, SecureDesktop, Relay, Diagnostics, Language, Appearance],
            ThemeStyle::Endfield => &[Startup, Close, AutoUpdate, Update, Relay, Diagnostics, Language, Appearance],
            ThemeStyle::Apple => &[Startup, AutoUpdate, Update, Relay, Appearance, Close],
        }
    }
}

/// How a pressable block is drawn.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// Secondary action.
    Quiet,
    /// The one main action of a group: accent fill at rest.
    Primary,
    /// Action that opens a menu; carries a caret.
    Menu,
    /// Two-state switch.
    Switch,
    /// One segment of a segmented choice.
    Segment,
    /// Segment that is selected.
    SegmentOn,
    /// Back navigation.
    Back,
    /// Shows or hides the explanation for one row: a circle with a question
    /// mark.
    Help,
}

pub struct Button {
    pub action: Action,
    pub rect: RECT,
    pub label: &'static str,
    pub kind: Kind,
    pub enabled: bool,
    /// For `Kind::Switch`: whether the switch is on.
    pub on: bool,
    /// For `Kind::Segment` and `Kind::Help`: which choice or row.
    pub group: u8,
}

pub struct Layout {
    pub(super) style: ThemeStyle,
    pub(super) interaction: Option<ControlInteraction>,
    pub window: RECT,
    pub input: RECT,
    pub buttons: Vec<Button>,
    pub dpi: u32,
    pub page: Page,
    pub header: RECT,
    /// The page name shown in the top app bar.
    pub crumb: &'static str,
    pub(super) crumb_left: i32,
    pub(super) crumb_capsule_width: i32,
    /// Reserve enough of the existing account-width budget for the navigation.
    pub crumb_width: i32,
    /// Home: the two panels. Settings and relay: the content column.
    pub panels: [RECT; 2],
    /// Settings: six shared row slots in visual order.
    pub settings_rows: [RECT; 6],
    /// Material's extra rows.
    language_row: RECT,
    diagnostics_row: RECT,
    secure_desktop_row: Option<RECT>,
    virtual_display_row: Option<RECT>,
    /// Settings: where the explanation appears when a row's disclosure is open.
    pub note: RECT,
    /// Relay pages: the content column.
    pub relay_panel: RECT,
    pub relay_inputs: [Option<RECT>; 3],
    /// Relay pages: where the explanation appears.
    pub relay_note: RECT,
    /// Full-width status line when the public buttons leave too little room.
    pub(super) public_status_line: Option<RECT>,
    pub footer: RECT,
}

/// Feedback from egui's actual pointer capture and keyboard focus for this frame.
#[derive(Default)]
pub(super) struct ControlInteraction {
    pub hover: Option<(Action, u8)>,
    pub focus: Option<(Action, u8)>,
    pub pressed: Option<(Action, u8)>,
}

// Geometry here is already in egui points. The density used to fit the old
// desktop artwork must never shrink an Apple interaction target.
pub(super) const TOUCH: i32 = 44;

pub fn scale(n: i32, dpi: u32) -> i32 {
    (n * dpi as i32 + 48) / 96
}

/// A control of `width` whose right edge sits at `right`, vertically at `top`.
fn control_right_rect(right: i32, width: i32, top: i32, height: i32) -> RECT {
    rc(right - width, top, right, top + height)
}

fn add_segments(
    buttons: &mut Vec<Button>,
    action: Action,
    right: i32,
    top: i32,
    height: i32,
    choices: &[(&'static str, bool, i32)],
    enabled: bool,
) -> i32 {
    let total = choices.iter().map(|&(_, _, width)| width).sum::<i32>();
    let mut left = right - total;
    for (index, &(label, on, width)) in choices.iter().enumerate() {
        buttons.push(Button {
            action,
            rect: rc(left, top, left + width, top + height),
            label,
            kind: if on { Kind::SegmentOn } else { Kind::Segment },
            enabled,
            on,
            group: index as u8,
        });
        left += width;
    }
    total
}

/// Widest the content column gets at 96 DPI. Lines stay readable on a very
/// wide window.
const COLUMN: i32 = 1120;
const COLUMN_MIN: i32 = 620;
const BAR_H: i32 = 64;
const ROW_H: i32 = 64;
pub const FIELD_H: i32 = 46;
const NOTE_H: i32 = 132;

pub(super) fn home_row_step(dpi: u32) -> i32 {
    scale(52, dpi).max(TOUCH + 2)
}

pub(super) fn home_inset(dpi: u32, apple: bool) -> i32 {
    scale(if apple { 28 } else { 24 }, dpi)
}

pub(super) fn home_heading_space(dpi: u32, apple: bool) -> i32 {
    if apple { scale(116, dpi) } else { scale(86, dpi).max(62) }
}

impl Layout {
    pub fn new(window: RECT, dpi: u32, state: &Snapshot) -> Self {
        Self::for_style(window, dpi, state, theme_style())
    }

    pub(super) fn for_style(window: RECT, dpi: u32, state: &Snapshot, style: ThemeStyle) -> Self {
        use Action::*;
        let apple = style == ThemeStyle::Apple;
        let english = language() == LocaleLanguage::English;
        let (w, h) = (window.right, window.bottom);
        let page = state.page;
        let dpi = if matches!(page, Page::Organization | Page::Account) {
            dpi
        } else {
            dpi.min((w * 96 / 880).min(h * 96 / 600).max(1) as u32)
        };
        let p = |n| scale(n, dpi);
        let mut buttons: Vec<Button> = Vec::new();
        let mut add = |action, rect, label, kind, enabled, on| {
            buttons.push(Button {
                action,
                rect,
                label,
                kind,
                enabled,
                on,
                group: 0,
            });
        };
        let pad = if apple { p(32) } else { p(32).max(18) };
        let bar_h = p(BAR_H).max(if apple { 46 } else { 48 });
        let button_h = if apple { TOUCH } else { p(40).max(28) };
        let bar_button = |x, width| {
            let y = (bar_h - TOUCH) / 2;
            rc(x, y, x + width, y + TOUCH)
        };
        let header = rc(0, 0, w, bar_h);
        let footer = rc(0, h, w, h);
        let mut input = RECT::default();
        let mut panels = [RECT::default(); 2];
        let mut public_status_line = None;
        let mut settings_rows = [RECT::default(); 6];
        let mut language_row = RECT::default();
        let mut diagnostics_row = RECT::default();
        let mut secure_desktop_row = None;
        let mut virtual_display_row = None;
        let mut note = RECT::default();
        let mut relay_panel = RECT::default();
        let mut relay_inputs = [None; 3];
        let mut relay_note = RECT::default();
        let mut crumb = tr!("首页", "Home");
        let mut crumb_width = p(64).max(48);
        let crumb_left = if page == Page::Home {
            p(208).max(136)
        } else {
            p(208).max(165)
        };

        let column = (w - pad * 2).clamp(p(COLUMN_MIN), p(COLUMN));
        let left = (w - column) / 2;
        let right = left + column;

        if !apple && page == Page::Home {
            add(
                Settings,
                bar_button(crumb_left + crumb_width + p(8), p(92).max(68)),
                tr!("设置", "Settings"),
                Kind::Quiet,
                true,
                false,
            );
        }

        if matches!(page, Page::Organization | Page::Account) {
            (crumb, crumb_width) = if page == Page::Account {
                (tr!("账号登录", "Sign In"), p(80).max(70))
            } else {
                (tr!("组织接入", "Organization"), p(tr!(88, 132)).max(tr!(72, 106)))
            };
        } else if page == Page::Settings {
            crumb = tr!("设置", "Settings");
            crumb_width = p(tr!(64, 88)).max(tr!(48, 76));
            let windows = state.settings_platform == SettingsPlatform::Windows;
            let settings = SettingRow::order(style, windows);
            let section_width = if !apple && column >= 800 { 132 } else { 0 };
            let mut y = bar_h + if apple {
                // Fit six targets, status and a bottom inset.
                (h - bar_h - 6 * TOUCH - p(48) - 4).clamp(1, 6)
            } else { p(20).max(12) };
            let group_gap = if apple { 0 } else { p(14).max(8) };
            let row_height = if apple {
                // Reserve space for the status line.
                ((h - y - p(48) - 4) / 6).clamp(TOUCH, ROW_H)
            } else {
                ((h - y - p(44) - group_gap * 2) / settings.len() as i32)
                    .clamp(button_h, p(ROW_H).max(button_h))
            };
            add(
                Back,
                bar_button(if apple { left } else { p(16).max(10) }, TOUCH),
                tr!("返回", "Back"),
                Kind::Back,
                true,
                false,
            );
            // Controls are placed from the right edge inward.
            let control_right = right - p(20);
            let row_mid = |row: RECT| row.top + (row.height() - button_h) / 2;
            let switch_w = if apple { 56 } else { p(56) };
            let help_d = if apple { TOUCH } else { p(44).max(28).min(row_height) };
            let gap = p(10);
            let update_supported = !matches!(state.update_status, UpdateStatus::Unsupported);
            let update_w = if apple { p(132).max(100) } else { p(tr!(132, 180)).max(tr!(92, 152)) };
            let appearance_w = p(112).max(if apple { 72 } else { 78 });
            let close_w = p(124).max(if apple { 104 } else { 92 });
            let mut slots = settings_rows.iter_mut();
            for &setting in settings {
                if !apple && (matches!(setting, SettingRow::VirtualDisplay | SettingRow::Language)
                    || !windows && setting == SettingRow::Relay)
                {
                    y += group_gap;
                }
                let row = rc(left + section_width, y, right, y + row_height);
                y = row.bottom;
                if setting == SettingRow::Language {
                    language_row = row;
                } else if setting == SettingRow::Diagnostics {
                    diagnostics_row = row;
                } else if setting == SettingRow::SecureDesktop {
                    secure_desktop_row = Some(row);
                } else if setting == SettingRow::VirtualDisplay {
                    virtual_display_row = Some(row);
                } else {
                    *slots.next().expect("shared settings row") = row;
                }
                let top = row_mid(row);
                let mut control = |action, width, label, kind, enabled, on| {
                    buttons.push(Button {
                        action,
                        rect: control_right_rect(control_right, width, top, button_h),
                        label,
                        kind,
                        enabled,
                        on,
                        group: 0,
                    });
                    width
                };
                let reserved = match setting {
                    SettingRow::VirtualDisplay => {
                        control(
                            ConfigureVirtualDisplay,
                            p(tr!(142, 218)).max(tr!(110, 192)),
                            super::virtual_display_settings::configure_label(),
                            Kind::Quiet,
                            true,
                            false,
                        );
                        continue;
                    }
                    SettingRow::SecureDesktop => 0,
                    SettingRow::Diagnostics => control(
                        ToggleDiagnosticOptOut, switch_w, "", Kind::Switch, true,
                        crate::telemetry::opted_out(),
                    ),
                    SettingRow::Startup => control(
                        ToggleStartup, switch_w, "", Kind::Switch, windows,
                        windows && state.startup != Startup::Off,
                    ),
                    SettingRow::AutoUpdate => control(
                        ToggleAutoUpdate, switch_w, "", Kind::Switch, update_supported,
                        state.auto_update && update_supported,
                    ),
                    SettingRow::Update if windows && state.update_status == UpdateStatus::Failed => {
                        let width = p(112).max(100);
                        for (action, label, right) in [
                            (CheckUpdate, tr!("重新检查", "Retry"), control_right - width - gap),
                            (DownloadSetup, tr!("下载安装包", "Get Setup"), control_right),
                        ] {
                            buttons.push(Button {
                                action, rect: control_right_rect(right, width, top, button_h),
                                label, kind: Kind::Quiet, enabled: true, on: false, group: 0,
                            });
                        }
                        width * 2 + gap
                    }
                    SettingRow::Update => {
                        let (action, label, kind, enabled) = match &state.update_status {
                            UpdateStatus::Available(_) => (InstallUpdate, tr!("查看新版本", "View Update"), Kind::Primary, true),
                            UpdateStatus::Ready(_) => (InstallUpdate, tr!("安装并重启", "Install & Restart"), Kind::Primary, true),
                            status => (CheckUpdate, tr!("检查更新", "Check for Updates"), Kind::Quiet, status.can_check()),
                        };
                        control(action, update_w, label, kind, enabled, false)
                    }
                    SettingRow::Relay => {
                        let width = p(112).max(100);
                        for (action, label, right) in [
                            (RelayHostPage, tr!("中继接入", "Relay Access"), control_right - width - gap),
                            (RelayNodePage, tr!("运行中继", "Run Relay"), control_right),
                        ] {
                            buttons.push(Button {
                                action,
                                rect: control_right_rect(right, width, top, button_h),
                                label,
                                kind: Kind::Quiet,
                                enabled: true,
                                on: false,
                                group: 0,
                            });
                        }
                        width * 2 + gap
                    }
                    SettingRow::Appearance => {
                        use super::theme::Appearance as ColorMode;
                        let choices = [ColorMode::System, ColorMode::Light, ColorMode::Dark]
                            .map(|choice| (choice.label(), state.appearance == choice, appearance_w));
                        add_segments(&mut buttons, Appearance, control_right, top, button_h, &choices, true)
                    }
                    SettingRow::Close => {
                        let widths = if !apple && english {
                            [p(88).max(64), p(156).max(132), p(88).max(64)]
                        } else {
                            [close_w; 3]
                        };
                        let choices = std::array::from_fn::<_, 3, _>(|index| {
                            let choice = [CloseChoice::Ask, CloseChoice::Tray, CloseChoice::Quit][index];
                            (choice.label(), windows && state.close_behavior == choice, widths[index])
                        });
                        add_segments(&mut buttons, CloseBehavior, control_right, top, button_h, &choices, windows)
                    }
                    SettingRow::Language => {
                        let width = p(112).max(76);
                        let choices = [("简体中文", !english, width), ("English", english, width)];
                        add_segments(&mut buttons, Action::Language, control_right, top, button_h, &choices, true)
                    }
                };
                let x = control_right - reserved - gap - help_d;
                let top = (row.top + row.bottom - help_d) / 2;
                buttons.push(Button {
                    action: ToggleNote,
                    rect: rc(x, top, x + help_d, top + help_d),
                    label: "",
                    kind: Kind::Help,
                    enabled: true,
                    on: state.note_row == Some(setting as u8),
                    group: setting as u8,
                });
            }
            let note_top = y + p(20);
            note = rc(left, note_top, right, (note_top + p(NOTE_H)).min(h - p(12)));
        } else if matches!(page, Page::RelayHost | Page::RelayNode) {
            let node_page = page == Page::RelayNode;
            (crumb, crumb_width) = if node_page {
                (tr!("中继节点", "Relay Node"), p(tr!(88, 112)).max(tr!(72, 94)))
            } else {
                (tr!("中继接入", "Relay Access"), p(tr!(88, 124)).max(tr!(72, 104)))
            };
            let top = bar_h + p(20).max(12);
            relay_panel = rc(left, top, right, h - p(20));
            add(
                Back,
                bar_button(if apple { left } else { p(16).max(10) }, TOUCH),
                tr!("返回", "Back"),
                Kind::Back,
                true,
                false,
            );
            let inset = if apple { 0 } else { p(24).max(16) };
            let (left, right) = (left + inset, right - inset);
            let field_top = top + if apple { p(114) } else { p(104).max(76) };
            let field_h = p(FIELD_H).max(TOUCH);
            let field = |x, end| rc(x, field_top, end, field_top + field_h);
            let action_top = field_top + field_h + p(18);
            let main_right = left + p(180).max(136);
            let button_h = button_h.max(TOUCH);
            let main = rc(left, action_top, main_right, action_top + button_h);
            let secondary = rc(main.right + 8, action_top, main.right + 8 + p(150).max(116), main.bottom);
            if node_page {
                relay_inputs[0] = Some(field(left, left + p(150)));
                relay_inputs[1] = Some(field(left + p(162), right));
                if state.relay_node_running {
                    add(
                        CopyInvitation,
                        main,
                        tr!("复制节点接入信息", "Copy Invite"),
                        Kind::Primary,
                        true,
                        false,
                    );
                    add(NodeToggle, secondary, tr!("停止节点", "Stop Node"), Kind::Quiet, true, false);
                } else {
                    add(NodeToggle, main, tr!("启动节点", "Start Node"), Kind::Primary, true, false);
                }
            } else {
                relay_inputs[2] = Some(field(left, right));
                if let Some(host) = &state.relay_registration {
                    add(
                        CopyRelayCode,
                        main,
                        match host.copy_result {
                            Some(true) => tr!("已复制", "Copied"),
                            Some(false) => tr!("复制失败  重试", "Retry Copy"),
                            None => tr!("复制中继连接码", "Copy Code"),
                        },
                        Kind::Primary,
                        host.code.is_some(),
                        false,
                    );
                    add(
                        RegistrationToggle,
                        secondary,
                        tr!("解除中继接入", "Leave Relay"),
                        Kind::Quiet,
                        true,
                        false,
                    );
                    add(
                        RenewRelayCode,
                        rc(secondary.right + 8, action_top, secondary.right + 8 + secondary.width(), main.bottom),
                        tr!("更换中继连接码", "Renew Code"),
                        Kind::Quiet,
                        host.code.is_some(),
                        false,
                    );
                } else {
                    add(
                        RegistrationToggle,
                        main,
                        tr!("接入中继", "Join Relay"),
                        Kind::Primary,
                        true,
                        false,
                    );
                }
            }
            let note_top = main.bottom + if apple { 8 } else { p(20).max(12) };
            relay_note = rc(left, note_top, right, note_top + p(NOTE_H));
            buttons.push(Button {
                action: ToggleNote,
                rect: if apple {
                    rc(right - TOUCH, top, right, top + TOUCH)
                } else { rc(
                    right - TOUCH,
                    top + p(12),
                    right,
                    top + p(12) + TOUCH,
                ) },
                label: "",
                kind: Kind::Help,
                enabled: true,
                on: state.note_row == Some(9),
                group: 9,
            });
        } else if !state.organization_home {
            // Home before joining an organization.
            let gap = p(24).max(14);
            let split = left + (column - gap) * if apple { 46 } else { 48 } / 100;
            let button_h = button_h.max(TOUCH);
            let row_step = home_row_step(dpi);
            let inset = home_inset(dpi, apple);
            let route_w = p(124).max(116);
            let public_copy_w = if apple { route_w } else { p(tr!(136, 64)).max(tr!(102, 58)) };
            let public_close_w = if apple { TOUCH } else { p(64).max(50) };
            let host_text_width = right - split - gap - inset * 2;
            let status_below_actions = !apple && state.settings_platform == SettingsPlatform::Windows
                && match &state.public_status {
                    PublicStatus::Open => state.public_address.is_some()
                        && host_text_width - public_copy_w - public_close_w - p(16) < p(260).max(170),
                    PublicStatus::Working | PublicStatus::Unavailable(_) =>
                        host_text_width - route_w - p(28) < p(190).max(150),
                    PublicStatus::Closed => false,
                };
            let extra = if status_below_actions { p(28).max(22) } else { 0 };
            let heading_space = home_heading_space(dpi, apple);
            let card_h = heading_space + 4 * row_step + p(20).max(12) + extra;
            let footer = if matches!(state.public_status, PublicStatus::Unavailable(_)) { p(78) } else { 0 };
            let margin = if apple { 6 } else { p(20).max(12) };
            let top = bar_h + margin + ((h - bar_h - margin - card_h - footer) / 2).max(0);
            let bottom = top + card_h;
            panels[0] = rc(left, top, split, bottom);
            panels[1] = rc(split + gap, top, right, bottom);
            let connecting = state.connecting;
            let x = panels[0].left + inset;
            let end = panels[0].right - inset;
            let field_top = top + if apple { p(124) } else { p(108).max(84) };
            let field_h = p(FIELD_H).max(TOUCH);
            let paste_w = p(80).max(TOUCH + 12);
            input = rc(x, field_top, end - paste_w - p(8), field_top + field_h);
            add(
                PasteCode,
                rc(end - paste_w, field_top, end, field_top + field_h),
                tr!("粘贴", "Paste"),
                Kind::Quiet,
                !connecting,
                false,
            );
            let action_top = field_top + field_h + p(16);
            add(
                if connecting { CancelConnect } else { Connect },
                rc(x, action_top, if apple { x + p(144).max(104) } else { end }, action_top + button_h),
                if connecting { tr!("取消连接", "Cancel") } else { tr!("连接", "Connect") },
                Kind::Primary,
                true,
                false,
            );
            // Right panel: one row per access route, each with its action.
            let hleft = panels[1].left + inset;
            let hright = panels[1].right - inset;
            let row_top = top + heading_space;
            if status_below_actions {
                let status_top = row_top + 2 * row_step + button_h + p(4);
                public_status_line = Some(rc(
                    hleft + p(22),
                    status_top,
                    hright,
                    status_top + p(22).max(18),
                ));
            }
            let lan_button = (Copy, tr!("复制连接码", "Copy Code"), !state.host_code.is_empty() || state.relay_registration.as_ref().is_some_and(|r| r.code.is_some()));
            #[cfg(target_os = "macos")]
            let lan_button = if state.macos_host {
                (MacHost, tr!("共享 Mac", "Share Mac"), true)
            } else {
                lan_button
            };
            let lan_rect = if lan_button.0 == Copy {
                let copy_top = row_top + row_step;
                let end = if apple { hright } else { hleft + p(154).max(112) };
                rc(hleft, copy_top, end, copy_top + button_h)
            } else {
                rc(hright - route_w, row_top, hright, row_top + button_h)
            };
            add(lan_button.0, lan_rect, lan_button.1, Kind::Quiet, lan_button.2, false);
            // Keep public direct below the LAN controls.
            let public_top = row_top + 2 * row_step;
            match (state.settings_platform, &state.public_status) {
                (SettingsPlatform::Linux | SettingsPlatform::MacOS, _) => {}
                (_, PublicStatus::Open) => {
                    let (copy_w, close_w) = (public_copy_w, public_close_w);
                    add(
                        CopyPublicCode,
                        rc(
                            hright - copy_w,
                            public_top,
                            hright,
                            public_top + button_h,
                        ),
                        tr!("复制公网连接码", "Copy"),
                        Kind::Quiet,
                        true,
                        false,
                    );
                    add(
                        PublicRoute,
                        rc(
                            hright - copy_w - p(8) - close_w,
                            public_top,
                            hright - copy_w - p(8),
                            public_top + button_h,
                        ),
                        tr!("关闭", "Close"),
                        Kind::Quiet,
                        true,
                        false,
                    );
                }
                (_, PublicStatus::Working) => {
                    add(
                        PublicRoute,
                        rc(
                            hright - route_w,
                            public_top,
                            hright,
                            public_top + button_h,
                        ),
                        tr!("正在打开", "Opening…"),
                        Kind::Quiet,
                        false,
                        false,
                    );
                }
                _ => {
                    add(
                        PublicRoute,
                        rc(
                            hright - route_w,
                            public_top,
                            hright,
                            public_top + button_h,
                        ),
                        tr!("开启公网直连", "Enable Direct"),
                        Kind::Quiet,
                        true,
                        false,
                    );
                }
            }
            add(
                LocalOptions,
                rc(
                    hright - route_w,
                    bottom - p(14).max(8) - button_h,
                    hright,
                    bottom - p(14).max(8),
                ),
                tr!("本机选项", "Options"),
                Kind::Menu,
                true,
                false,
            );
        }

        let crumb_capsule_width = crumb_width;
        if !apple && page == Page::Home {
            let nav_right = crumb_left + crumb_width + p(8) + p(92).max(68);
            crumb_width = crumb_width.max(nav_right + p(12) - p(312));
        }

        Self {
            style,
            interaction: None,
            window,
            header,
            panels,
            settings_rows,
            language_row,
            diagnostics_row,
            secure_desktop_row,
            virtual_display_row,
            note,
            relay_panel,
            relay_inputs,
            relay_note,
            input,
            public_status_line,
            buttons,
            footer,
            dpi,
            page,
            crumb,
            crumb_left,
            crumb_capsule_width,
            crumb_width,
        }
    }

    pub fn home(&self) -> bool {
        self.page == Page::Home
    }

    pub fn settings(&self) -> bool {
        self.page == Page::Settings
    }

    pub(super) fn settings_entries(&self) -> impl Iterator<Item = (SettingRow, RECT)> + '_ {
        let mut slots = self.settings_rows.into_iter();
        SettingRow::order(self.style, self.secure_desktop_row.is_some()).iter().copied().map(move |setting| {
            let rect = if setting == SettingRow::Language {
                self.language_row
            } else if setting == SettingRow::Diagnostics {
                self.diagnostics_row
            } else if setting == SettingRow::SecureDesktop {
                self.secure_desktop_row.expect("Windows Material settings row")
            } else if setting == SettingRow::VirtualDisplay {
                self.virtual_display_row.expect("Windows Material settings row")
            } else {
                slots.next().expect("shared settings row")
            };
            (setting, rect)
        })
    }

    pub fn relay(&self) -> bool {
        matches!(self.page, Page::RelayHost | Page::RelayNode)
    }

    /// Register the canvas controls on the page's egui layer before painting.
    /// The returned point routes both pointer and keyboard clicks through the
    /// controller's existing segment/help dispatch.
    pub(super) fn interact_controls(&mut self, ui: &egui::Ui) -> Option<(Action, (i32, i32))> {
        let launcher = self.style == ThemeStyle::Endfield;
        let mut feedback = ControlInteraction::default();
        let mut click = None;
        for b in self.buttons.iter().filter(|b| b.enabled && ui.is_enabled()) {
            // The copy picker registers this widget itself.
            if launcher && b.action == Action::Copy {
                continue;
            }
            let rect = b.rect.rect();
            let key = (b.action, b.group);
            let response = ui.interact(rect, ui.id().with((self.page, key)), egui::Sense::click());
            response.widget_info(|| {
                use egui::{WidgetInfo, WidgetType};
                match b.kind {
                    Kind::Switch => WidgetInfo::selected(
                        WidgetType::Checkbox,
                        true,
                        b.on,
                        if b.action == Action::ToggleDiagnosticOptOut {
                            super::diagnostic_settings::label()
                        } else if b.action == Action::ToggleStartup {
                            tr!("开机自启", "Start at Login")
                        } else {
                            tr!("自动检查更新", "Auto-check Updates")
                        },
                    ),
                    Kind::Segment | Kind::SegmentOn => {
                        WidgetInfo::selected(WidgetType::RadioButton, true, b.on, b.label)
                    }
                    Kind::Help => WidgetInfo::labeled(WidgetType::Button, true, tr!("显示说明", "Show Help")),
                    _ => WidgetInfo::labeled(WidgetType::Button, true, b.label),
                }
            });
            if response.hovered() {
                feedback.hover = Some(key);
            }
            if response.has_focus() {
                feedback.focus = Some(key);
            }
            if response.is_pointer_button_down_on() && response.contains_pointer() {
                feedback.pressed = Some(key);
            }
            // The local folder popup already handles pointer events (including
            // drag-out cancellation). Only forward keyboard activation here.
            if response.clicked() && !(launcher && b.action == Action::LocalOptions && response.interact_pointer_pos().is_some()) {
                let center = rect.center();
                click = Some((b.action, (center.x as i32, center.y as i32)));
            }
        }
        self.interaction = Some(feedback);
        click
    }

    /// Which pressable block, if any, is under the point.
    pub fn hit(&self, point: (i32, i32)) -> Option<Action> {
        self.block_at(point).map(|(action, _)| action)
    }

    /// The block under the point, with the part of a multi-part control.
    pub fn block_at(&self, point: (i32, i32)) -> Option<(Action, u8)> {
        self.buttons
            .iter()
            .find(|b| b.enabled && inside(b.rect, point))
            .map(|b| (b.action, b.group))
    }

    /// The centre of a block for keyboard activation. For an action with
    /// several parts, `group` picks the part.
    pub fn centre_of(&self, action: Action, group: u8) -> Option<(i32, i32)> {
        self.buttons
            .iter()
            .find(|b| b.action == action && b.enabled && b.group == group)
            .or_else(|| {
                self.buttons
                    .iter()
                    .find(|b| b.action == action && b.enabled)
            })
            .map(|b| {
                (
                    (b.rect.left + b.rect.right) / 2,
                    (b.rect.top + b.rect.bottom) / 2,
                )
            })
    }

    /// The segment index under the point for an action, so a click on a
    /// segmented control can be routed to the right value.
    pub fn segment_of(&self, action: Action, point: (i32, i32)) -> u8 {
        self.buttons
            .iter()
            .find(|b| {
                b.action == action
                    && matches!(b.kind, Kind::Segment | Kind::SegmentOn)
                    && inside(b.rect, point)
            })
            .map_or(0, |b| b.group)
    }

    /// The row whose help button is under the point.
    pub fn note_of(&self, point: (i32, i32)) -> Option<u8> {
        self.buttons
            .iter()
            .find(|b| b.kind == Kind::Help && b.enabled && inside(b.rect, point))
            .map(|b| b.group)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn material_home_targets_fit_and_route_their_edges_at_minimum_size() {
        for (w, h) in [(560, 400), (744, 400), (980, 610)] {
            let window = rc(0, 0, w, h);
            for connecting in [false, true] {
                for public_status in [PublicStatus::Closed, PublicStatus::Working, PublicStatus::Open,
                    PublicStatus::Unavailable("测试".into())] {
                    let open = matches!(public_status, PublicStatus::Open);
                    let working = matches!(public_status, PublicStatus::Working);
                    let state = Snapshot {
                        settings_platform: SettingsPlatform::Windows,
                        public_status,
                        connecting,
                        host_code: "fixture".into(),
                        ..Default::default()
                    };
                    let layout = Layout::for_style(window, 96, &state, ThemeStyle::Endfield);
                    let field = layout.input.rect();
                    assert!(field.height() >= TOUCH as f32 && window.rect().contains_rect(field));
                    assert!(window.rect().contains_rect(layout.panels[1].rect()));
                    assert!(layout.buttons.iter().all(|b| b.action != Action::RelayHostPage));
                    let copy = layout.buttons.iter().find(|b| b.action == Action::Copy).unwrap();
                    assert_eq!(copy.rect.left - layout.panels[1].left, home_inset(layout.dpi, false));
                    assert_eq!(copy.rect.width(), scale(154, layout.dpi).max(112));
                    assert_eq!(layout.centre_of(Action::CopyPublicCode, 0).is_some(), open);
                    assert_eq!(layout.centre_of(Action::PublicRoute, 0).is_some(), !working);
                    for (i, button) in layout.buttons.iter().enumerate() {
                        let rect = button.rect;
                        assert!(rect.width() >= TOUCH && rect.height() >= TOUCH, "{:?}", button.action);
                        if button.action == Action::Settings {
                            assert!(layout.header.rect().contains_rect(rect.rect()));
                            assert!(rect.left > layout.crumb_left + layout.crumb_capsule_width);
                            assert!(rect.right <= scale(312, layout.dpi) + layout.crumb_width);
                        } else {
                            let panel = if rect.left < layout.panels[1].left { 0 } else { 1 };
                            assert!(layout.panels[panel].rect().contains_rect(rect.rect()));
                        }
                        assert!(!field.intersect(rect.rect()).is_positive());
                        for other in &layout.buttons[i + 1..] {
                            assert!(!rect.rect().intersect(other.rect.rect()).is_positive());
                        }
                        for xy in [(rect.left, rect.top), (rect.right - 1, rect.bottom - 1)] {
                            assert_eq!(layout.hit(xy), button.enabled.then_some(button.action));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn apple_minimum_window_has_disjoint_full_size_targets() {
        let window = rc(0, 0, 560, 400);
        for page in [Page::Settings, Page::Home, Page::RelayNode, Page::RelayHost] {
            for public_status in [PublicStatus::Open, PublicStatus::Unavailable("路由器".into())] {
                let state = Snapshot {
                    page,
                    public_status,
                    host_code: "test".into(),
                    relay_node_running: true,
                    host_notice: Some("已复制"),
                    status: "状态提示".into(),
                    relay_registration: Some(super::super::state::RelayRegistration {
                        code: Some("test".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                };
                let l = Layout::for_style(window, 96, &state, ThemeStyle::Apple);
                for (i, b) in l.buttons.iter().enumerate() {
                    let rect = b.rect.rect();
                    assert!(
                        window.rect().contains_rect(rect) && rect.width() >= 44.0 && rect.height() >= 44.0,
                        "{page:?} {:?} {rect:?}",
                        b.action
                    );
                    for other in l.buttons.iter().skip(i + 1) {
                        assert!(
                            !rect.intersect(other.rect.rect()).is_positive(),
                            "{:?} overlaps {:?}",
                            b.action,
                            other.action
                        );
                    }
                    for field in l
                        .relay_inputs
                        .iter()
                        .flatten()
                        .chain(l.home().then_some(&l.input))
                    {
                        assert!(!rect.intersect(field.rect()).is_positive());
                    }
                    if b.enabled {
                        for xy in [(b.rect.left, b.rect.top), (b.rect.right - 1, b.rect.bottom - 1)] {
                            assert_eq!(l.block_at(xy), Some((b.action, b.group)));
                            if b.kind == Kind::Help {
                                assert_eq!(l.note_of(xy), Some(b.group));
                            }
                        }
                    }
                }
                if l.settings() {
                    let end = l.settings_rows.last().unwrap().bottom + scale(48, l.dpi);
                    assert!(end <= window.bottom);
                    for (setting, row) in l.settings_entries() {
                        let help = l
                            .buttons
                            .iter()
                            .find(|b| b.kind == Kind::Help && b.group == setting as u8)
                            .unwrap();
                        assert!(help.rect.left - row.left >= 128, "settings label space");
                    }
                }
                if l.home() {
                    assert!(window.rect().contains_rect(l.panels[1].rect()));
                }
            }
        }
        let state = Snapshot {
            page: Page::Settings,
            ..Default::default()
        };
        let material = Layout::for_style(window, 96, &state, ThemeStyle::Endfield);
        let help = material.buttons.iter().find(|b| b.kind == Kind::Help).unwrap();
        assert!(help.rect.width() >= 28 && help.rect.width() == help.rect.height());
        let edge = (help.rect.left, help.rect.top);
        assert_eq!(material.block_at(edge), Some((Action::ToggleNote, help.group)));
        assert_eq!(material.note_of(edge), Some(help.group));
    }

    #[test]
    fn apple_press_stays_with_one_segment_and_keyboard_activates_the_focused_choice() {
        let ctx = egui::Context::default();
        let screen = rc(0, 0, 560, 400);
        let state = Snapshot {
            page: Page::Settings,
            settings_platform: SettingsPlatform::Windows,
            ..Default::default()
        };
        let mut layout = Layout::for_style(screen, 96, &state, ThemeStyle::Apple);
        let point = |group| {
            let (x, y) = layout.centre_of(Action::CloseBehavior, group).unwrap();
            egui::pos2(x as f32, y as f32)
        };
        let (first, second) = (point(0), point(1));
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let mut frame = |events, request_focus| {
            let mut click = None;
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen.rect()),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ctx, |ui| {
                            if request_focus {
                                ui.memory_mut(|m| {
                                    m.request_focus(ui.id().with((Page::Settings, (Action::CloseBehavior, 1_u8))))
                                });
                            }
                            click = layout.interact_controls(ui);
                        });
                },
            );
            let f = layout.interaction.as_ref().unwrap();
            (click, f.hover, f.focus, f.pressed)
        };
        frame(vec![], false);
        let down = frame(vec![egui::Event::PointerMoved(first), button(first, true)], false);
        assert_eq!(down.0, None);
        assert_eq!(down.3, Some((Action::CloseBehavior, 0)));
        frame(vec![egui::Event::PointerMoved(second)], false);
        assert_eq!(frame(vec![button(second, false)], false).0, None);
        assert_eq!(frame(vec![], true).2, Some((Action::CloseBehavior, 1)));
        let enter = egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        assert_eq!(
            frame(vec![enter], false).0,
            Some((Action::CloseBehavior, (second.x as i32, second.y as i32)))
        );
    }

    #[test]
    fn settings_update_control_matches_the_update_status() {
        use UpdateStatus::*;

        let mut state = Snapshot {
            settings_platform: SettingsPlatform::Windows,
            page: Page::Settings,
            ..Snapshot::default()
        };
        assert!(state.update_prompt.is_none());
        for (status, action, label, enabled) in [
            (Idle, Action::CheckUpdate, "检查更新", true),
            (Current, Action::CheckUpdate, "检查更新", true),
            (Failed, Action::CheckUpdate, "重新检查", true),
            (Checking, Action::CheckUpdate, "检查更新", false),
            (Downloading("2.0.0".into()), Action::CheckUpdate, "检查更新", false),
            (Unsupported, Action::CheckUpdate, "检查更新", false),
            (Available("2.0.0".into()), Action::InstallUpdate, "查看新版本", true),
            (Ready("2.0.0".into()), Action::InstallUpdate, "安装并重启", true),
        ] {
            state.update_status = status;
            let layout = Layout::new(rc(0, 0, 560, 400), 96, &state);
            let toggle = layout
                .buttons
                .iter()
                .find(|button| button.action == Action::ToggleAutoUpdate)
                .expect("automatic update toggle");
            let supported = !matches!(state.update_status, Unsupported);
            assert_eq!((toggle.enabled, toggle.on), (supported, supported));
            assert_eq!(layout.centre_of(Action::ToggleAutoUpdate, 0).is_some(), supported);
            let button = layout
                .buttons
                .iter()
                .find(|button| matches!(button.action, Action::CheckUpdate | Action::InstallUpdate))
                .expect("update button");
            assert_eq!((button.action, button.label, button.enabled), (action, label, enabled));
            let setup = layout.buttons.iter().find(|b| b.action == Action::DownloadSetup);
            assert_eq!(setup.is_some(), state.update_status == Failed);
            if let Some(setup) = setup {
                assert!(setup.enabled && setup.rect.left > button.rect.right);
            }
            let help = layout
                .buttons
                .iter()
                .find(|button| button.kind == Kind::Help && button.group == 2)
                .expect("update help");
            assert!(help.rect.right < button.rect.left);
        }
    }

    #[test]
    fn minimum_window_keeps_home_notices_and_settings_controls_inside() {
        let window = rc(0, 0, 560, 400);
        let mut state = Snapshot {
            settings_platform: SettingsPlatform::Windows,
            public_status: PublicStatus::Unavailable("测试".into()),
            ..Snapshot::default()
        };
        let home = Layout::new(window, 96, &state);
        assert!(home.panels[1].bottom + scale(68, home.dpi) <= window.bottom);
        state.status = "Device offline".into();
        assert_eq!(home.panels[1].rect(), Layout::new(window, 96, &state).panels[1].rect());
        let connect = home
            .buttons
            .iter()
            .find(|button| button.action == Action::Connect)
            .unwrap();
        assert!(connect.rect.right <= home.panels[0].right);

        state.page = Page::Settings;
        let settings = Layout::new(window, 96, &state);
        for action in [Action::Appearance, Action::CloseBehavior] {
            for group in 0..3 {
                let point = settings.centre_of(action, group).expect("segment");
                assert!(inside(window, point));
                assert_eq!(settings.block_at(point), Some((action, group)));
                assert_eq!(settings.segment_of(action, point), group);
            }
        }
    }
}



