mod api;
mod dialogs;
mod views;

use crate::{hub, tr};
use api::{Api, Data, Failure, Receipt, Versions};
use dialogs::Editor;
use eframe::egui::{self, Context};
use std::sync::mpsc::{self, Receiver, TryRecvError};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Overview,
    Users,
    Devices,
    Sessions,
    Relays,
    Policy,
    Diagnostics,
}

impl Tab {
    const ALL: [Self; 7] = [
        Self::Overview,
        Self::Users,
        Self::Devices,
        Self::Sessions,
        Self::Relays,
        Self::Policy,
        Self::Diagnostics,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Overview => tr!("概览", "Overview"),
            Self::Users => tr!("成员", "Members"),
            Self::Devices => tr!("设备", "Devices"),
            Self::Sessions => tr!("会话", "Sessions"),
            Self::Relays => tr!("中继", "Relays"),
            Self::Policy => tr!("策略", "Policy"),
            Self::Diagnostics => tr!("诊断", "Diagnostics"),
        }
    }
}

#[derive(Clone)]
struct Query {
    search: String,
    github_id: Option<String>,
    page: u64,
    directory: DirectoryFilters,
    hours: u32,
    before: Option<i64>,
}

impl Default for Query {
    fn default() -> Self {
        Self {
            search: String::new(),
            github_id: None,
            page: 1,
            directory: DirectoryFilters::default(),
            hours: 24,
            before: None,
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct DirectoryFilters {
    status: Option<&'static str>,
    role: Option<&'static str>,
    presence: Option<&'static str>,
}

enum Reply {
    Data(Data),
    Save(Receipt),
    Versions(Versions),
}

pub(super) struct Panel {
    origin: String,
    account: u64,
    tab: Tab,
    query: Query,
    search: String,
    data: Option<Data>,
    reload: bool,
    pending: Option<Receiver<Result<Reply, Failure>>>,
    editor: Option<Editor>,
    success: Option<&'static str>,
    error: Option<String>,
}

impl Panel {
    pub(super) fn new(origin: String, account: u64) -> Self {
        Self {
            origin,
            account,
            tab: Tab::Overview,
            query: Query::default(),
            search: String::new(),
            data: None,
            reload: true,
            pending: None,
            editor: None,
            success: None,
            error: None,
        }
    }

    pub(super) fn matches(&self, origin: Option<&str>, account: u64) -> bool {
        origin == Some(self.origin.as_str()) && account == self.account
    }

    fn start(
        &mut self,
        ctx: &Context,
        organization: &hub::Agent,
        request: impl FnOnce(Api) -> Result<Reply, Failure> + Send + 'static,
    ) {
        self.error = None;
        if let Some(editor) = &mut self.editor {
            editor.error = None;
        }
        let Some((http, token)) = organization.admin_access(&self.origin, self.account) else {
            self.error = Some(
                tr!(
                    "当前组织登录已失效。",
                    "Your organization sign-in is no longer available."
                )
                .into(),
            );
            return;
        };
        let (tx, rx) = mpsc::channel();
        let origin = self.origin.clone();
        let ctx = ctx.clone();
        self.pending = Some(rx);
        std::thread::spawn(move || {
            let result = Api::new(http, &origin, token).and_then(request);
            let _ = tx.send(result);
            ctx.request_repaint();
        });
    }

    fn poll(&mut self) {
        let Some(pending) = &self.pending else { return };
        let result = match pending.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(Failure(
                tr!(
                    "管理请求意外结束。请刷新。",
                    "The request stopped unexpectedly. Refresh to check."
                )
                .into(),
            )),
        };
        self.pending = None;
        match result {
            Ok(Reply::Data(data)) => self.data = Some(data),
            Ok(Reply::Save(Receipt::Saved)) => {
                self.success = self.editor.take().map(|editor| editor.success);
                self.reload = true;
                self.data = None;
            }
            Ok(Reply::Save(Receipt::Removal(code))) => {
                if let Some(editor) = &mut self.editor {
                    editor.finish_removal(code);
                }
            }
            Ok(Reply::Versions(versions)) => {
                if let Some(editor) = &mut self.editor {
                    editor.show_versions(versions);
                }
            }
            Err(Failure(message)) => {
                if let Some(editor) = &mut self.editor {
                    editor.error = Some(message);
                } else {
                    self.error = Some(message);
                }
            }
        }
    }

    pub(super) fn draw(&mut self, ctx: &Context, organization: &hub::Agent) -> bool {
        self.poll();
        if self.reload {
            self.reload = false;
            let (tab, query) = (self.tab, self.query.clone());
            self.start(ctx, organization, move |api| {
                api.load(tab, query).map(Reply::Data)
            });
        }

        let busy = self.pending.is_some();
        let can_navigate = self.editor.is_none();
        let compact = ctx.screen_rect().width() < 660.0;
        let mut back = false;
        egui::TopBottomPanel::top("organization-management-header").show(ctx, |ui| {
            ui.add_enabled_ui(can_navigate, |ui| {
                ui.horizontal(|ui| {
                    back = ui.button(tr!("‹ 返回", "‹ Back")).clicked();
                    ui.heading(tr!("组织管理", "Organization Management"));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled(!busy, egui::Button::new(tr!("刷新", "Refresh")))
                            .clicked()
                        {
                            self.success = None;
                            self.reload = true;
                        }
                        if !compact {
                            ui.add(egui::Label::new(&organization.state.account).truncate())
                                .on_hover_text(&self.origin);
                        }
                    });
                });
            });
            if compact {
                ui.separator();
                ui.horizontal_wrapped(|ui| self.navigation(ui, busy));
            }
        });

        if back || (can_navigate && ctx.input(|input| input.key_pressed(egui::Key::Escape))) {
            return false;
        }
        if !compact {
            egui::SidePanel::left("organization-management-navigation")
                .exact_width(132.0)
                .resizable(false)
                .show(ctx, |ui| {
                    ui.add_space(8.0);
                    self.navigation(ui, busy);
                });
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading(self.tab.label());
            if let Some(success) = self.success {
                ui.label(success);
            }
            if let Some(error) = &self.error {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            if busy && self.editor.is_none() {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(tr!("正在读取组织数据", "Loading organization data"));
                });
            }
            ui.add_enabled_ui(!busy && can_navigate && !self.reload, |ui| {
                self.filters(ui);
                egui::ScrollArea::vertical()
                    .id_salt(("management", self.tab.label(), self.query.page))
                    .show(ui, |ui| {
                        if let Some(data) = &self.data {
                            let response =
                                views::show(ui, self.tab, data, self.account, &self.query);
                            if response.editor.is_some() {
                                self.editor = response.editor;
                            }
                            if let Some(page) = response.page {
                                self.query.page = page;
                                self.data = None;
                                self.reload = true;
                            }
                            if let Some(before) = response.before {
                                self.query.before = before;
                                self.data = None;
                                self.reload = true;
                            }
                            if let Some(search) = response.search {
                                self.search = search.clone();
                                self.query = Query {
                                    github_id: Some(search),
                                    ..Query::default()
                                };
                                self.tab = Tab::Devices;
                                self.data = None;
                                self.reload = true;
                            }
                        }
                    });
            });
        });

        if let Some(editor) = &mut self.editor {
            match editor.draw(ctx, busy) {
                dialogs::Event::Stay => {}
                dialogs::Event::Close => self.editor = None,
                dialogs::Event::Submit(command) => {
                    self.success = None;
                    self.start(ctx, organization, move |api| {
                        api.submit(command).map(Reply::Save)
                    });
                }
                dialogs::Event::Versions => {
                    self.start(ctx, organization, |api| {
                        api.get(&["relay-versions"], &[]).map(Reply::Versions)
                    });
                }
            }
        }
        if self.reload {
            ctx.request_repaint();
        }
        true
    }

    fn navigation(&mut self, ui: &mut egui::Ui, busy: bool) {
        ui.add_enabled_ui(!busy && self.editor.is_none(), |ui| {
            for tab in Tab::ALL {
                if ui.selectable_label(self.tab == tab, tab.label()).clicked() && self.tab != tab {
                    self.tab = tab;
                    self.query = Query::default();
                    self.search.clear();
                    self.data = None;
                    self.success = None;
                    self.reload = true;
                }
            }
        });
    }

    fn filters(&mut self, ui: &mut egui::Ui) {
        let tab = self.tab;
        if !matches!(tab, Tab::Users | Tab::Devices | Tab::Diagnostics) {
            return;
        }

        ui.horizontal_wrapped(|ui| {
            let hint = match tab {
                Tab::Users => tr!("GitHub 用户名或 ID", "GitHub username or ID"),
                Tab::Devices => tr!("设备名、账号或 ID", "Device, account, or ID"),
                _ => tr!(
                    "设备名或 ID（留空查看汇总）",
                    "Device name or ID (blank for summary)"
                ),
            };
            let field = ui.add(
                egui::TextEdit::singleline(&mut self.search)
                    .char_limit(if tab == Tab::Diagnostics { 128 } else { 256 })
                    .hint_text(hint)
                    .desired_width(235.0),
            );
            if ui.button(tr!("搜索", "Search")).clicked()
                || (field.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)))
            {
                self.query.search = self.search.trim().to_owned();
                self.query.github_id = None;
                self.query.page = 1;
                self.query.before = None;
                self.data = None;
                self.reload = true;
            }

            if matches!(tab, Tab::Users | Tab::Devices) {
                let before = self.query.directory;
                let filters = &mut self.query.directory;
                let online = [
                    ("online", tr!("在线", "Online")),
                    ("offline", tr!("离线", "Offline")),
                ];
                if tab == Tab::Users {
                    directory_filter(
                        ui,
                        "status",
                        tr!("全部访问状态", "All access statuses"),
                        &mut filters.status,
                        &[
                            ("active", tr!("正常", "Active")),
                            ("suspended", tr!("已停用", "Suspended")),
                        ],
                    );
                    directory_filter(
                        ui,
                        "presence",
                        tr!("在线与离线", "Online and offline"),
                        &mut filters.presence,
                        &online,
                    );
                } else {
                    directory_filter(
                        ui,
                        "status",
                        tr!("全部状态", "All statuses"),
                        &mut filters.status,
                        &[online[0], online[1], ("expired", tr!("已过期", "Expired"))],
                    );
                }
                directory_filter(
                    ui,
                    "role",
                    tr!("全部角色", "All roles"),
                    &mut filters.role,
                    &[
                        ("member", tr!("普通成员", "Member")),
                        ("vip", "VIP"),
                        ("owner", tr!("所有者", "Owner")),
                    ],
                );
                if *filters != before {
                    self.query.page = 1;
                    self.data = None;
                    self.reload = true;
                }
            } else if self.query.search.is_empty() {
                let before = self.query.hours;
                egui::ComboBox::from_id_salt("diagnostics-hours")
                    .selected_text(format!("{} h", before))
                    .show_ui(ui, |ui| {
                        for hours in [1, 6, 24, 72, 168] {
                            ui.selectable_value(&mut self.query.hours, hours, format!("{hours} h"));
                        }
                    });
                if self.query.hours != before {
                    self.data = None;
                    self.reload = true;
                }
            }
        });
        ui.add_space(8.0);
    }
}

fn directory_filter(
    ui: &mut egui::Ui,
    id: &str,
    all: &str,
    selected: &mut Option<&'static str>,
    choices: &[(&'static str, &str)],
) {
    let label = choices
        .iter()
        .find(|(value, _)| *selected == Some(*value))
        .map_or(all, |(_, label)| *label);
    egui::ComboBox::from_id_salt(id)
        .selected_text(label)
        .show_ui(ui, |ui| {
            ui.selectable_value(selected, None, all);
            for &(value, label) in choices {
                ui.selectable_value(selected, Some(value), label);
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn management_results_are_bound_to_one_organization_and_account() {
        let origin = "https://hub.example.test";
        let panel = Panel::new(origin.into(), 9);
        assert!(panel.matches(Some(origin), 9));
        assert!(!panel.matches(None, 9));
        assert!(!panel.matches(Some(origin), 10));
        assert!(!panel.matches(Some("https://other.example.test"), 9));
    }

    #[test]
    fn relay_policy_editor_stays_open_over_the_page_at_both_window_sizes() {
        for width in [560.0, 980.0] {
            let origin = "http://127.0.0.1:9800";
            let mut panel = Panel::new(origin.into(), 9);
            let overview: api::Overview = serde_json::from_value(serde_json::json!({
                "version": "1.9.5",
                "totals": {"users":{"online":1,"total":2}, "devices":{"online":1,"total":2}},
                "sessions": [], "relays": [], "audit": [],
                "admission_percent": 95, "headroom_percent": 20,
                "member_max_kbps": 30_000, "vip_max_kbps": 100_000,
                "presets_kbps": [30_000, 20_000, 10_000],
                "vip_github_users": [], "owner_github_user": "9"
            }))
            .unwrap();
            panel.editor = Some(Editor::policy(&overview.policy));
            panel.tab = Tab::Policy;
            panel.data = Some(Data::Overview(overview, Vec::new()));
            panel.reload = false;
            let agent = hub::Agent::isolated();
            let ctx = Context::default();
            for _ in 0..3 {
                let _ = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(width, 400.0),
                        )),
                        ..Default::default()
                    },
                    |ctx| assert!(panel.draw(ctx, &agent)),
                );
                assert!(panel.editor.is_some());
            }
        }
    }
}
