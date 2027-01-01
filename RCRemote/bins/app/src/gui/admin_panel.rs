mod api;
mod dialogs;
pub(super) mod material;
mod views;

use super::dropdown::{self, Icon};
use crate::{hub, tr};
use api::{Api, Data, Failure, Receipt, Versions};
use dialogs::Editor;
use eframe::egui::{self, Context};
use material::Action;
use std::sync::mpsc::{self, Receiver, TryRecvError};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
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
        egui::TopBottomPanel::top("organization-management-header")
            .frame(material::page(egui::Margin::symmetric(12, 8)))
            .show(ctx, |ui| {
                material::configure(ui);
                ui.add_enabled_ui(can_navigate, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        back = material::secondary(ui, tr!("← 返回", "← Back")).clicked();
                        material::heading(ui, tr!("组织管理", "Organization management"), 20.0);
                        let refresh = |ui: &mut egui::Ui| {
                            material::button(ui, tr!("刷新", "Refresh"), Action::Text, !busy)
                                .clicked()
                        };
                        let requested = if compact {
                            refresh(ui)
                        } else {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let requested = refresh(ui);
                                ui.add(egui::Label::new(&organization.state.account).truncate())
                                    .on_hover_text(&self.origin);
                                requested
                            })
                            .inner
                        };
                        if requested {
                            self.success = None;
                            self.reload = true;
                        }
                    });
                });
                if compact {
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| self.navigation(ui, busy, true));
                }
            });

        let filter_open = ctx.memory(|mem| mem.any_popup_open());
        let escape = ctx.input(|input| input.key_pressed(egui::Key::Escape));
        if back || (can_navigate && !filter_open && escape) {
            ctx.memory_mut(|mem| mem.close_popup());
            return false;
        }
        if !compact {
            egui::SidePanel::left("organization-management-navigation")
                .exact_width(164.0)
                .resizable(false)
                .frame(material::page(egui::Margin::same(12)))
                .show(ctx, |ui| {
                    material::configure(ui);
                    self.navigation(ui, busy, false);
                });
        }

        egui::CentralPanel::default()
            .frame(material::page(egui::Margin::symmetric(
                if compact { 12 } else { 24 },
                12,
            )))
            .show(ctx, |ui| {
                material::configure(ui);
                egui::ScrollArea::vertical()
                    .id_salt(("management", self.tab, self.query.page))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width().min(1120.0));
                        material::heading(ui, self.tab.label(), 28.0);
                        ui.add_space(8.0);
                        if let Some(success) = self.success {
                            material::notice(ui, success, false);
                        }
                        if let Some(error) = &self.error {
                            material::notice(ui, error, true);
                            if material::button(
                                ui,
                                tr!("重试", "Retry"),
                                Action::Text,
                                !busy && can_navigate,
                            )
                            .clicked()
                            {
                                self.reload = true;
                            }
                        }
                        if busy && can_navigate {
                            ui.horizontal_wrapped(|ui| {
                                ui.spinner();
                                ui.label(tr!("正在读取组织数据", "Loading organization data"));
                            });
                        }
                        ui.add_enabled_ui(!busy && can_navigate && !self.reload, |ui| {
                            self.filters(ui);
                            if let Some(data) = &self.data {
                                let response =
                                    views::show(ui, self.tab, data, self.account, &self.query);
                                self.apply_interaction(response);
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

    fn apply_interaction(&mut self, response: views::Interaction) {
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

    fn navigation(&mut self, ui: &mut egui::Ui, busy: bool, compact: bool) {
        ui.add_enabled_ui(!busy && self.editor.is_none(), |ui| {
            for tab in Tab::ALL {
                let width = if compact { 0.0 } else { ui.available_width() };
                if material::selectable(ui, tab.label(), self.tab == tab, width).clicked()
                    && self.tab != tab
                {
                    ui.memory_mut(|mem| mem.close_popup());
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

        material::surface(12).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            let search_for = match tab {
                Tab::Users => tr!("GitHub 用户名或 ID", "GitHub username or ID"),
                Tab::Devices => tr!("设备名、账号或 ID", "Device, account, or ID"),
                _ => tr!(
                    "设备名或 ID（留空查看汇总）",
                    "Device name or ID (blank for summary)"
                ),
            };
            let search_label = material::supporting(ui, search_for);
            let search = ui
                .horizontal_wrapped(|ui| {
                    let width = (ui.available_width() - 104.0).clamp(92.0, 360.0);
                    let field = ui
                        .add(
                            egui::TextEdit::singleline(&mut self.search)
                                .char_limit(if tab == Tab::Diagnostics { 128 } else { 256 })
                                .margin(egui::Margin::symmetric(12, 8))
                                .desired_width(width),
                        )
                        .labelled_by(search_label.id);
                    material::button(ui, tr!("搜索", "Search"), Action::Primary, true).clicked()
                        || (field.lost_focus()
                            && ui.input(|input| input.key_pressed(egui::Key::Enter)))
                })
                .inner;
            if search {
                ui.memory_mut(|mem| mem.close_popup());
                self.query.search = self.search.trim().to_owned();
                self.query.github_id = None;
                self.query.page = 1;
                self.query.before = None;
                self.data = None;
                self.reload = true;
            }

            ui.horizontal_wrapped(|ui| {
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
                            Icon::Info,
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
                            Icon::Monitor,
                            tr!("在线与离线", "Online and offline"),
                            &mut filters.presence,
                            &online,
                        );
                    } else {
                        directory_filter(
                            ui,
                            "status",
                            Icon::Monitor,
                            tr!("全部状态", "All statuses"),
                            &mut filters.status,
                            &[online[0], online[1], ("expired", tr!("已过期", "Expired"))],
                        );
                    }
                    directory_filter(
                        ui,
                        "role",
                        Icon::People,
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
                    let selected = dropdown::combo(
                        ui,
                        "diagnostics-hours",
                        Icon::Clock,
                        &format!("{before} h"),
                        |ui| {
                            [1, 6, 24, 72, 168].into_iter().find(|&hours| {
                                dropdown::option(
                                    ui,
                                    Icon::Clock,
                                    &format!("{hours} h"),
                                    hours == before,
                                )
                                .clicked()
                            })
                        },
                    );
                    if let Some(hours) = selected.filter(|&hours| hours != before) {
                        self.query.hours = hours;
                        self.data = None;
                        self.reload = true;
                    }
                }
            });
        });
        ui.add_space(8.0);
    }
}

fn directory_filter(
    ui: &mut egui::Ui,
    id: &str,
    icon: Icon,
    all: &str,
    selected: &mut Option<&'static str>,
    choices: &[(&'static str, &str)],
) {
    let label = choices
        .iter()
        .find(|(value, _)| *selected == Some(*value))
        .map_or(all, |(_, label)| *label);
    let next = dropdown::combo(ui, id, icon, label, |ui| {
        std::iter::once((None, all))
            .chain(choices.iter().map(|&(value, label)| (Some(value), label)))
            .find_map(|(value, label)| {
                dropdown::option(ui, icon, label, *selected == value)
                    .clicked()
                    .then_some(value)
            })
    });
    if let Some(value) = next {
        *selected = value;
    }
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
        for width in [360.0, 560.0, 980.0] {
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
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, 400.0),
                    )),
                    events: vec![egui::Event::Key {
                        key: egui::Key::Escape,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: egui::Modifiers::NONE,
                    }],
                    ..Default::default()
                },
                |ctx| assert!(panel.draw(ctx, &agent)),
            );
            assert!(panel.editor.is_none());
        }
    }
}
