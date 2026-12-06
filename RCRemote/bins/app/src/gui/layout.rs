//! Geometry and hit testing for each page, shared by every desktop client.
//!
//! The numbers are the ones the Windows interface has always used, so the
//! portable build lays its pages out exactly like the original.

use super::state::Snapshot;
use super::theme::{inside, inside_cut, rc, RECT};
use super::state::{PublicStatus, Startup, UpdateStatus};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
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
    CheckUpdate,
    InstallUpdate,
    ConfirmUpdate,
    DeferUpdate,
    Appearance,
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
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Page {
    Home,
    Settings,
    Account,
    Organization,
    RelayHost,
    RelayNode,
}

/// How a pressable block is drawn.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// Quiet action: chip fill, accent wipe on hover.
    Quiet,
    /// The one main action of a group: accent fill at rest.
    Primary,
    /// Action that opens a menu; carries a caret.
    Menu,
    /// Two-state switch: square track and knob.
    Switch,
    /// One segment of a segmented choice.
    Segment,
    /// Segment that is selected: ink fill, reversed text.
    SegmentOn,
    /// A small square back button with a chevron.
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
    pub window: RECT,
    pub input: RECT,
    pub buttons: Vec<Button>,
    pub dpi: u32,
    pub page: Page,
    pub header: RECT,
    /// The page name shown in the command bar.
    pub crumb: &'static str,
    pub crumb_width: i32,
    /// Home: the two panels. Settings and relay: the content column.
    pub panels: [RECT; 2],
    /// Settings: one rectangle per row.
    pub settings_rows: [RECT; 6],
    /// Settings: where the explanation appears when a row's disclosure is open.
    pub note: RECT,
    /// Relay pages: the content column.
    pub relay_panel: RECT,
    pub relay_inputs: [Option<RECT>; 3],
    /// Relay pages: where the explanation appears.
    pub relay_note: RECT,
    /// Home: where a message for the whole screen appears.
    pub notice: RECT,
    pub footer: RECT,
}

pub fn scale(n: i32, dpi: u32) -> i32 {
    (n * dpi as i32 + 48) / 96
}

/// A control of `width` whose right edge sits at `right`, vertically at `top`.
fn control_right_rect(right: i32, width: i32, top: i32, height: i32) -> RECT {
    rc(right - width, top, right, top + height)
}

/// Widest the content column gets at 96 DPI. Lines stay readable on a very
/// wide window.
const COLUMN: i32 = 1120;
const COLUMN_MIN: i32 = 620;
const BAR_H: i32 = 64;
const ROW_H: i32 = 64;
pub const BUTTON_H: i32 = 38;
pub const FIELD_H: i32 = 46;
const NOTE_H: i32 = 132;
impl Layout {
    pub fn new(window: RECT, dpi: u32, state: &Snapshot) -> Self {
        use Action::*;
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
        let pad = p(32);
        let bar_h = p(BAR_H);
        let header = rc(0, 0, w, bar_h);
        let footer = rc(0, h, w, h);
        let mut input = RECT::default();
        let mut panels = [RECT::default(); 2];
        let mut settings_rows = [RECT::default(); 6];
        let mut note = RECT::default();
        let mut relay_panel = RECT::default();
        let mut relay_inputs = [None; 3];
        let mut relay_note = RECT::default();
        let mut notice = RECT::default();
        let mut crumb = "首页";
        let mut crumb_width = p(56);

        let column = (w - pad * 2).clamp(p(COLUMN_MIN), p(COLUMN));
        let left = (w - column) / 2;
        let right = left + column;

        if matches!(page, Page::Organization | Page::Account) {
            crumb = if page == Page::Account { "账号登录" } else { "组织接入" };
            crumb_width = p(76);
        } else if page == Page::Settings {
            crumb = "设置";
            crumb_width = p(56);
            let mut y = bar_h + p(32);
            for slot in settings_rows.iter_mut() {
                *slot = rc(left, y, right, y + p(ROW_H));
                y += p(ROW_H);
            }
            let note_top = y + p(20);
            note = rc(left, note_top, right, (note_top + p(NOTE_H)).min(h - p(12)));
            add(
                Back,
                rc(
                    left,
                    bar_h + p(10),
                    left + p(BUTTON_H),
                    bar_h + p(10 + BUTTON_H),
                ),
                "返回",
                Kind::Back,
                true,
                false,
            );
            // Controls are placed from the right edge inward.
            let control_right = right - p(20);
            let row_mid = |row: RECT| (row.top + row.bottom - p(BUTTON_H)) / 2;
            let switch_w = p(56);
            let help_d = p(36);
            let gap = p(10);
            // Row 1: start with Windows.
            add(
                ToggleStartup,
                control_right_rect(
                    control_right,
                    switch_w,
                    row_mid(settings_rows[0]),
                    p(BUTTON_H),
                ),
                "",
                Kind::Switch,
                true,
                state.startup != Startup::Off,
            );
            // Row 2: check for updates automatically.
            let update_supported = !matches!(state.update_status, UpdateStatus::Unsupported);
            add(
                ToggleAutoUpdate,
                control_right_rect(
                    control_right,
                    switch_w,
                    row_mid(settings_rows[1]),
                    p(BUTTON_H),
                ),
                "",
                Kind::Switch,
                update_supported,
                state.auto_update && update_supported,
            );
            // Row 3: software update.
            let (update_action, update_label, update_kind, update_enabled) =
                match &state.update_status {
                    UpdateStatus::Available(_) => (InstallUpdate, "查看新版本", Kind::Primary, true),
                    UpdateStatus::Ready(_) => (InstallUpdate, "安装并重启", Kind::Primary, true),
                    status => (CheckUpdate, "检查更新", Kind::Quiet, status.can_check()),
                };
            let update_w = p(132);
            add(
                update_action,
                control_right_rect(control_right, update_w, row_mid(settings_rows[2]), p(BUTTON_H)),
                update_label,
                update_kind,
                update_enabled,
                false,
            );
            // Row 4: relay. Always available, so this opens the node page
            // rather than switching anything off.
            add(
                RelayNodePage,
                control_right_rect(
                    control_right,
                    p(132),
                    row_mid(settings_rows[3]),
                    p(BUTTON_H),
                ),
                "管理中继节点",
                Kind::Quiet,
                true,
                false,
            );
            // Row 5: appearance, as a segmented choice.
            let appearance_w = p(112);
            let top = row_mid(settings_rows[4]);
            let appearance_x = control_right - appearance_w * 3;
            for (index, choice) in [
                super::theme::Appearance::System,
                super::theme::Appearance::Light,
                super::theme::Appearance::Dark,
            ]
            .into_iter()
            .enumerate()
            {
                let on = state.appearance == choice;
                buttons.push(Button {
                    action: Appearance,
                    rect: rc(
                        appearance_x + appearance_w * index as i32,
                        top,
                        appearance_x + appearance_w * (index as i32 + 1),
                        top + p(BUTTON_H),
                    ),
                    label: choice.label(),
                    kind: if on { Kind::SegmentOn } else { Kind::Segment },
                    enabled: true,
                    on,
                    group: index as u8,
                });
            }
            // Row 6: closing the window, as a segmented choice.
            let seg_w = p(124);
            let top = row_mid(settings_rows[5]);
            let seg_x = control_right - seg_w * 3;
            for (index, (behavior, label)) in [
                (super::state::CloseChoice::Ask, "每次询问"),
                (super::state::CloseChoice::Tray, "最小化到托盘"),
                (super::state::CloseChoice::Quit, "直接退出"),
            ]
            .into_iter()
            .enumerate()
            {
                let on = state.close_behavior == behavior;
                buttons.push(Button {
                    action: CloseBehavior,
                    rect: rc(
                        seg_x + seg_w * index as i32,
                        top,
                        seg_x + seg_w * (index as i32 + 1),
                        top + p(BUTTON_H),
                    ),
                    label,
                    kind: if on { Kind::SegmentOn } else { Kind::Segment },
                    enabled: true,
                    on,
                    group: index as u8,
                });
            }
            // One help button per row, left of that row's control.
            let widths = [
                switch_w,
                switch_w,
                update_w,
                p(132),
                appearance_w * 3,
                seg_w * 3,
            ];
            for (index, row) in settings_rows.iter().enumerate() {
                let reserved = widths[index];
                let x = control_right - reserved - gap - help_d;
                let y = (row.top + row.bottom - help_d) / 2;
                buttons.push(Button {
                    action: ToggleNote,
                    rect: rc(x, y, x + help_d, y + help_d),
                    label: "",
                    kind: Kind::Help,
                    enabled: true,
                    on: state.note_row == Some(index as u8),
                    group: index as u8,
                });
            }
        } else if matches!(page, Page::RelayHost | Page::RelayNode) {
            let node_page = page == Page::RelayNode;
            crumb = if node_page {
                "中继节点"
            } else {
                "中继接入"
            };
            crumb_width = p(76);
            let top = bar_h + p(32 + BUTTON_H + 24);
            relay_panel = rc(left, top, right, h - p(20));
            add(
                Back,
                rc(
                    left,
                    bar_h + p(10),
                    left + p(BUTTON_H),
                    bar_h + p(10 + BUTTON_H),
                ),
                "返回",
                Kind::Back,
                true,
                false,
            );
            // Title block: eyebrow 18, title 40, then 28 of air.
            let field_top = top + p(18 + 40 + 28 + 28);
            let field = |x, end| rc(x, field_top, end, field_top + p(FIELD_H));
            let action_top = field_top + p(FIELD_H + 18);
            let main = rc(left, action_top, left + p(180), action_top + p(BUTTON_H));
            let secondary = rc(
                left + p(190),
                action_top,
                left + p(190 + 150),
                action_top + p(BUTTON_H),
            );
            if node_page {
                relay_inputs[0] = Some(field(left, left + p(150)));
                relay_inputs[1] = Some(field(left + p(162), right));
                if state.relay_node_running {
                    add(
                        CopyInvitation,
                        main,
                        "复制节点接入信息",
                        Kind::Primary,
                        true,
                        false,
                    );
                    add(NodeToggle, secondary, "停止节点", Kind::Quiet, true, false);
                } else {
                    add(NodeToggle, main, "启动节点", Kind::Primary, true, false);
                }
            } else {
                relay_inputs[2] = Some(field(left, right));
                if let Some(host) = &state.relay_registration {
                    add(
                        CopyRelayCode,
                        main,
                        match host.copy_result {
                            Some(true) => "已复制",
                            Some(false) => "复制失败 · 重试",
                            None => "复制中继连接码",
                        },
                        Kind::Primary,
                        host.code.is_some(),
                        false,
                    );
                    add(
                        RegistrationToggle,
                        secondary,
                        "解除中继接入",
                        Kind::Quiet,
                        true,
                        false,
                    );
                    add(
                        RenewRelayCode,
                        rc(
                            left + p(350),
                            action_top,
                            left + p(350 + 150),
                            action_top + p(BUTTON_H),
                        ),
                        "更换中继连接码",
                        Kind::Quiet,
                        host.code.is_some(),
                        false,
                    );
                } else {
                    add(
                        RegistrationToggle,
                        main,
                        "接入中继",
                        Kind::Primary,
                        true,
                        false,
                    );
                }
            }
            let note_top = action_top + p(BUTTON_H + 24);
            relay_note = rc(left, note_top, right, note_top + p(NOTE_H));
            buttons.push(Button {
                action: ToggleNote,
                rect: rc(
                    right - p(36),
                    bar_h + p(10),
                    right,
                    bar_h + p(10 + BUTTON_H),
                ),
                label: "",
                kind: Kind::Help,
                enabled: true,
                on: state.note_row == Some(9),
                group: 9,
            });
        } else if !state.organization_home {
            // Home before joining an organization.
            let gap = p(24);
            let split = left + (column - gap) * 54 / 100;
            let spare = h - bar_h - p(36) - p(336) - p(84);
            let top = bar_h + p(36) + (spare / 2).max(0);
            let bottom = top + p(336);
            panels[0] = rc(left, top, split, bottom);
            panels[1] = rc(split + gap, top, right, bottom);
            let notice_top = bottom
                + if matches!(state.public_status, PublicStatus::Unavailable(_)) {
                    p(78)
                } else {
                    p(18)
                };
            notice = rc(left, notice_top, right, notice_top + p(42));
            let connecting = state.connecting;
            let x = panels[0].left + p(28);
            let end = panels[0].right - p(28);
            let field_top = top + p(124);
            input = rc(x, field_top, end - p(88), field_top + p(FIELD_H));
            add(
                PasteCode,
                rc(end - p(80), field_top, end, field_top + p(FIELD_H)),
                "粘贴",
                Kind::Quiet,
                !connecting,
                false,
            );
            let action_top = field_top + p(FIELD_H + 16);
            add(
                if connecting { CancelConnect } else { Connect },
                rc(x, action_top, x + p(132), action_top + p(BUTTON_H)),
                if connecting { "取消连接" } else { "连接" },
                Kind::Primary,
                true,
                false,
            );
            // Right panel: one row per access route, each with its action.
            let hright = panels[1].right - p(28);
            let row_top = top + p(116);
            add(
                Copy,
                rc(hright - p(124), row_top, hright, row_top + p(BUTTON_H)),
                "复制连接码",
                Kind::Quiet,
                !state.host_code.is_empty(),
                false,
            );
            add(
                RelayHostPage,
                rc(
                    hright - p(124),
                    row_top + p(52),
                    hright,
                    row_top + p(52 + BUTTON_H),
                ),
                if state.relay_registration.is_some() {
                    "管理中继接入"
                } else {
                    "接入中继"
                },
                Kind::Quiet,
                true,
                false,
            );
            // Third route: public direct, opened on the router. Its buttons
            // sit on the row, above the bottom action row.
            let public_top = row_top + p(104) + p(2);
            match &state.public_status {
                PublicStatus::Open => {
                    add(
                        CopyPublicCode,
                        rc(
                            hright - p(124),
                            public_top,
                            hright,
                            public_top + p(BUTTON_H),
                        ),
                        "复制公网连接码",
                        Kind::Quiet,
                        true,
                        false,
                    );
                    add(
                        PublicRoute,
                        rc(
                            hright - p(124) - p(8) - p(96),
                            public_top,
                            hright - p(124) - p(8),
                            public_top + p(BUTTON_H),
                        ),
                        "关闭",
                        Kind::Quiet,
                        true,
                        false,
                    );
                }
                PublicStatus::Working => {
                    add(
                        PublicRoute,
                        rc(
                            hright - p(124),
                            public_top,
                            hright,
                            public_top + p(BUTTON_H),
                        ),
                        "正在打开",
                        Kind::Quiet,
                        false,
                        false,
                    );
                }
                _ => {
                    add(
                        PublicRoute,
                        rc(
                            hright - p(124),
                            public_top,
                            hright,
                            public_top + p(BUTTON_H),
                        ),
                        "开启公网直连",
                        Kind::Quiet,
                        true,
                        false,
                    );
                }
            }
            add(
                LocalOptions,
                rc(
                    hright - p(124),
                    bottom - p(24) - p(BUTTON_H),
                    hright,
                    bottom - p(24),
                ),
                "本机选项",
                Kind::Menu,
                true,
                false,
            );
        }

        Self {
            window,
            header,
            panels,
            settings_rows,
            note,
            relay_panel,
            relay_inputs,
            relay_note,
            input,
            notice,
            buttons,
            footer,
            dpi,
            page,
            crumb,
            crumb_width,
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

    /// Which pressable block, if any, is under the point.
    pub fn hit(&self, point: (i32, i32)) -> Option<Action> {
        self.block_at(point).map(|(action, _)| action)
    }

    /// The block under the point, with the part of a multi-part control.
    pub fn block_at(&self, point: (i32, i32)) -> Option<(Action, u8)> {
        let cut = scale(8, self.dpi);
        self.buttons
            .iter()
            .find(|b| {
                if !b.enabled {
                    return false;
                }
                if b.kind == Kind::Help {
                    let dx = point.0 - (b.rect.left + b.rect.right) / 2;
                    let dy = point.1 - (b.rect.top + b.rect.bottom) / 2;
                    let r = (b.rect.right - b.rect.left) / 2;
                    dx * dx + dy * dy <= r * r
                } else {
                    inside_cut(b.rect, cut, point)
                }
            })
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
        let r = scale(18, self.dpi);
        self.buttons
            .iter()
            .find(|b| {
                if b.kind != Kind::Help {
                    return false;
                }
                let dx = point.0 - (b.rect.left + b.rect.right) / 2;
                let dy = point.1 - (b.rect.top + b.rect.bottom) / 2;
                dx * dx + dy * dy <= r * r
            })
            .map(|b| b.group)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_update_control_matches_the_update_status() {
        use UpdateStatus::*;

        let mut state = Snapshot {
            page: Page::Settings,
            ..Snapshot::default()
        };
        assert!(state.update_prompt.is_none());
        for (status, action, label, enabled) in [
            (Idle, Action::CheckUpdate, "检查更新", true),
            (Current, Action::CheckUpdate, "检查更新", true),
            (Failed, Action::CheckUpdate, "检查更新", true),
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
            public_status: PublicStatus::Unavailable("测试".into()),
            ..Snapshot::default()
        };
        let home = Layout::new(window, 96, &state);
        assert!(home.notice.top >= home.panels[1].bottom + scale(68, home.dpi));
        assert!(home.notice.bottom <= window.bottom);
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



