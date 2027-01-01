//! Apple main window. Navigation, disclosure and unsaved form values stay local to the view.
//! Connection, login, editing and preferences use the same controller as the other desktop UI.
use super::{
    organization, theme, Action, Controller, Page, Target, FIELD_CODE, FIELD_INVITATION,
    FIELD_NODE_ADDRESS, FIELD_NODE_PORT, POLL_INTERVAL,
};
use crate::tr;
use eframe::egui::{self, vec2, Align, Context, Frame, RichText, Ui};

#[path = "apple_ui/profile.rs"]
mod profile;

#[path = "apple_ui/home.rs"]
mod home;
#[path = "apple_ui/settings.rs"]
mod settings;
#[cfg(test)]
mod tests {
    include!("apple_ui/tests.rs");

    #[test]
    fn compact_devices_shows_only_service_failures_and_first_device_above_tabs() {
        for width in [560.0, SIDEBAR_BREAKPOINT - 1.0] {
            let mut w = Window::new(width, 400.0);
            let state = &mut w.app.organization.state;
            state.signed_in = true;
            state.online = true;
            state.status = "已接入组织服务".into();
            state.devices.push(rcremote::hub::Device {
                host_epoch: None,
                id: "desk".into(), name: "上海设计教室  三楼主机  ".repeat(8),
                account: "qa-member".into(), version: "1.8.1".into(),
                protocol: rcremote::quic::VERSION, can_host: true,
            });
            w.frame(vec![]);
            let out = w.frame(vec![]);
            let text: Vec<_> = out.shapes.iter().filter_map(|s| match &s.shape {
                egui::Shape::Text(t) => Some((t, s.clip_rect)),
                _ => None,
            }).collect();
            assert!(!text.iter().any(|(t, _)| t.galley.text() == "组织服务在线"));
            assert!(!text.iter().any(|(t, _)| t.galley.text() == "已接入组织服务"));
            assert!(!text.iter().any(|(t, _)| t.galley.text().contains("v1.8.1")));
            let (detail, clip) = text.iter().find(|(t, _)| t.galley.text().starts_with("上海设计教室"))
                .expect("the device name remains visible in compact mode");
            assert!(clip.contains_rect(detail.visual_bounding_rect()));
            let tabs = node(&out, "本机").bounds().unwrap();
            assert!(detail.visual_bounding_rect().bottom() < tabs.y0 as f32);

            // A stale successful sign-in must not mask loss of the connection.
            w.app.organization.state.online = false;
            w.app.organization.state.connection_failed = true;
            let offline = w.frame(vec![]);
            assert_eq!(node(&out, "本机").bounds(), node(&offline, "本机").bounds());
            let device_origin = |output: &egui::FullOutput| {
                output.shapes.iter().find_map(|s| match &s.shape {
                    egui::Shape::Text(t) if t.galley.text().starts_with("上海设计教室") => Some(t.pos),
                    _ => None,
                }).unwrap()
            };
            assert_eq!(device_origin(&out), device_origin(&offline));
            assert_eq!(offline.shapes.iter().filter(|s| matches!(&s.shape,
                egui::Shape::Text(t) if t.galley.text() == "组织服务连接未响应")).count(), 1);
            w.app.organization.state.online = true;
            w.app.organization.state.connection_failed = false;
            let recovered = w.frame(vec![]);
            assert!(!recovered.shapes.iter().any(|s| matches!(&s.shape,
                egui::Shape::Text(t) if t.galley.text() == "组织服务连接未响应")));
        }
    }
}
#[path = "apple_ui/widgets.rs"]
mod widgets;

use widgets::{button, group, notice};
const TOUCH: f32 = 44.0;
const SIDEBAR_BREAKPOINT: f32 = 744.0;
const SIDEBAR_WIDTH: f32 = 192.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Home {
    Devices,
    Connect,
    Local,
}

impl Home {
    const ALL: [Self; 3] = [Self::Devices, Self::Connect, Self::Local];
    fn title(self) -> &'static str {
        match self {
            Self::Devices => tr!("我的设备", "My Devices"),
            Self::Connect => tr!("连接", "Connect"),
            Self::Local => tr!("本机", "This Device"),
        }
    }
}

#[derive(Default)]
pub(super) struct Navigation {
    home: Option<Home>,
    joined: Option<bool>,
    node_from_local: bool,
    profile: Option<profile::Draft>,
    leave_organization: bool,
    leave_opener: Option<egui::Id>,
}

impl Navigation {
    fn current(&mut self, joined: bool, has_code: bool) -> Home {
        if self.joined != Some(joined) {
            self.home = None;
            self.profile = None;
            self.leave_organization = false;
            self.leave_opener = None;
            self.joined = Some(joined);
        }
        *self.home.get_or_insert(if joined && !has_code {
            Home::Devices
        } else {
            Home::Connect
        })
    }
}

impl Controller {
    pub(super) fn apple_frame(&mut self, ctx: &Context, close_modal: bool) {
        let home = self.apple_navigation.current(
            self.organization.state.signed_in,
            !self.fields[FIELD_CODE].is_empty(),
        );
        let split = ctx.screen_rect().width() >= SIDEBAR_BREAKPOINT;
        let mut locked = close_modal
            || self.organization_page.confirming_logout()
            || self.apple_navigation.leave_organization
            || self.snapshot.update_prompt.is_some();
        locked |= self.apple_toolbar(ctx, locked);
        let p = theme::palette();
        if split {
            egui::SidePanel::left("apple-sidebar")
                .resizable(false)
                .exact_width(SIDEBAR_WIDTH)
                .show_separator_line(true)
                .frame(
                    Frame::NONE
                        .fill(theme::color(p.panel))
                        .inner_margin(egui::Margin::symmetric(12, 20)),
                )
                .show(ctx, |ui| {
                    widgets::style(ui);
                    if locked {
                        ui.disable();
                    }
                    self.apple_destinations(ui, home, false);
                });
        } else {
            egui::TopBottomPanel::bottom("apple-tab-bar")
                .show_separator_line(true)
                .frame(Frame::NONE.fill(theme::color(p.panel)).inner_margin(8))
                .show(ctx, |ui| {
                    widgets::style(ui);
                    if locked {
                        ui.disable();
                    }
                    ui.horizontal(|ui| self.apple_destinations(ui, home, true));
                });
        }
        let home = self.apple_navigation.home.unwrap_or(home);
        egui::CentralPanel::default()
            .frame(
                Frame::NONE
                    .fill(theme::color(p.paper))
                    .inner_margin(if split { 24 } else { 16 }),
            )
            .show(ctx, |ui| {
                widgets::style(ui);
                if locked {
                    ui.disable();
                }
                self.apple_detail(ui, home);
            });

        if !close_modal {
            if self.organization_page.confirming_logout() {
                if let Some(action) = self
                    .organization_page
                    .confirm_logout(ctx, self.organization.state.signed_in)
                {
                    self.organization_action(ctx, action);
                }
            } else if self.apple_navigation.leave_organization {
                self.apple_leave_alert(ctx);
            } else if let Some(version) = &self.snapshot.update_prompt {
                if let Some(action) = update_alert(ctx, version, self.snapshot.update_migration) {
                    self.run(ctx, action, None);
                }
            } else if !locked {
                if self.page == Page::RelayNode
                    && self.apple_navigation.node_from_local
                    && !self.code_pending()
                    && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
                {
                    self.apple_back(ctx);
                } else {
                    self.escape(ctx);
                }
            }
        }
        if self.preview.pending() {
            ctx.request_repaint_after(POLL_INTERVAL);
        }
    }

    fn apple_toolbar(&mut self, ctx: &Context, locked: bool) -> bool {
        let mut account_input = organization::Page::menu_open(ctx);
        let p = theme::palette();
        egui::TopBottomPanel::top("apple-toolbar")
            .show_separator_line(true)
            .frame(
                Frame::NONE
                    .fill(theme::color(p.panel))
                    .inner_margin(egui::Margin::symmetric(16, 8)),
            )
            .show(ctx, |ui| {
                widgets::style(ui);
                if locked {
                    ui.disable();
                }
                let w = ui.available_width();
                let width = organization::Page::account_width(
                    ctx,
                    &self.organization.state,
                    self.account.identity.as_ref(),
                    w * 0.48,
                );
                let (bar, _) = ui.allocate_exact_size(vec2(w, TOUCH), egui::Sense::hover());
                let account_rect = egui::Rect::from_min_size(
                    bar.right_top() - vec2(width, 0.0),
                    vec2(width, TOUCH),
                );
                let action = ui
                    .scope_builder(egui::UiBuilder::new().max_rect(account_rect), |ui| {
                        self.organization_page.account(
                            ui,
                            &self.organization.state,
                            self.account.identity.as_ref(),
                            width,
                        )
                    })
                    .inner;
                account_input |= action.is_some()
                    || organization::Page::menu_open(ctx)
                    || ui.input(|i| {
                        i.pointer.primary_pressed()
                            && i.pointer
                                .interact_pos()
                                .is_some_and(|p| account_rect.contains(p))
                    });
                if let Some(action) = action {
                    self.organization_action(ctx, action);
                }
                ui.scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(egui::Rect::from_min_max(
                            bar.min,
                            account_rect.left_bottom() - vec2(8.0, 0.0),
                        ))
                        .layout(egui::Layout::left_to_right(Align::Center)),
                    |ui| {
                        if account_input {
                            ui.disable();
                        }
                        let show_back = matches!(
                            self.page,
                            Page::Settings | Page::RelayHost | Page::RelayNode
                        ) || self.page == Page::Organization
                            && self.organization.state.signed_in;
                        if show_back && button(ui, tr!("返回", "Back"), true, false).clicked() {
                            self.apple_back(ctx);
                        }
                        if !show_back {
                            let (mark, _) =
                                ui.allocate_exact_size(vec2(32.0, 32.0), egui::Sense::hover());
                            crate::gui::paint_app_icon(ui.painter(), mark);
                        }
                        ui.label(RichText::new("RCRemote").size(20.0).strong());
                    },
                );
            });
        account_input || self.organization_page.confirming_logout()
    }

    fn apple_detail(&mut self, ui: &mut Ui, home: Home) {
        ui.spacing_mut().interact_size = vec2(TOUCH, TOUCH);
        ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
        let page = self.page;
        if page == Page::Account || page == Page::Organization && !self.organization.state.signed_in
        {
            // The OAuth challenge and any prefilled invitation belong to
            // the shared login form, including across a style switch.
            let action = if page == Page::Organization {
                self.organization_page.draw(ui, &mut self.organization, &mut self.account)
            } else {
                self.organization_page.draw_login(ui, &mut self.account)
            };
            if let Some(action) = action {
                self.organization_action(ui.ctx(), action);
            }
            return;
        }
        widgets::scroll(ui, (page, home), |ui| {
            let title = match page {
                Page::Home => home.title(),
                Page::Settings => tr!("设置", "Settings"),
                Page::Organization => tr!("组织服务", "Organization"),
                Page::RelayNode => tr!("中继节点", "Relay Node"),
                Page::RelayHost => tr!("中继接入", "Relay Access"),
                _ => unreachable!(),
            };
            let title = RichText::new(title).size(28.0).strong();
            if cfg!(windows)
                && page == Page::Settings
                && self.snapshot.settings_platform == crate::gui::state::SettingsPlatform::Windows
            {
                ui.horizontal_wrapped(|ui| {
                    ui.heading(title);
                    self.apple_button(
                        ui,
                        crate::gui::virtual_display_settings::configure_label(),
                        Action::ConfigureVirtualDisplay,
                        true,
                        false,
                    );
                });
            } else {
                ui.heading(title);
            }
            organization::control_banner(ui, &self.snapshot);
            match page {
                Page::Home => match home {
                    Home::Devices => self.apple_devices(ui),
                    Home::Connect => self.apple_connect(ui),
                    Home::Local => self.apple_local(ui),
                },
                Page::Settings => self.apple_settings(ui),
                Page::Organization => self.apple_profile(ui),
                Page::RelayNode | Page::RelayHost => self.apple_relay(ui),
                _ => unreachable!(),
            }
        });
    }

    fn apple_destinations(&mut self, ui: &mut Ui, home: Home, compact: bool) {
        let width = if compact {
            (ui.available_width() - 2.0 * ui.spacing().item_spacing.x) / 3.0
        } else {
            ui.available_width()
        };
        for destination in Home::ALL {
            if widgets::destination(
                ui,
                destination,
                self.page == Page::Home && home == destination,
                width,
                compact,
            ) {
                self.apple_navigation.home = Some(destination);
                self.set_page(Page::Home);
            }
        }
    }

    fn apple_button(
        &mut self,
        ui: &mut Ui,
        label: &str,
        action: Action,
        enabled: bool,
        primary: bool,
    ) {
        if button(ui, label, enabled, primary).clicked() {
            if action == Action::RelayNodePage {
                self.apple_navigation.node_from_local = self.page == Page::Home;
            }
            self.run(ui.ctx(), action, None);
        }
    }

    fn apple_back(&mut self, ctx: &Context) {
        if self.page == Page::RelayNode
            && std::mem::take(&mut self.apple_navigation.node_from_local)
        {
            self.set_page(Page::Home);
        } else {
            self.run(ctx, Action::Back, None);
        }
    }

    fn apple_editor(
        &mut self,
        ui: &mut Ui,
        index: usize,
        label: &str,
        hint: &str,
    ) -> egui::Response {
        let editable = ui.is_enabled()
            && !self.backend.field_read_only(index)
            && !(index == FIELD_CODE && self.snapshot.connecting);
        let r = widgets::text_field(
            ui,
            label,
            egui::TextEdit::singleline(&mut self.fields[index])
                .id(egui::Id::new(("connection-field", index)))
                .password(matches!(index, FIELD_CODE | FIELD_INVITATION))
                .hint_text(RichText::new(hint).color(theme::color(theme::palette().ink2)))
                .char_limit(768),
            editable,
        );
        if r.changed() {
            self.status.clear();
            self.backend
                .field_changed(index, &self.fields[index], ui.ctx());
        }
        if ui.is_enabled()
            && editable
            && r.lost_focus()
            && ui.input(|i| i.key_pressed(egui::Key::Enter))
        {
            self.submit(ui.ctx(), index);
        }
        r
    }
}

fn update_alert(ctx: &Context, version: &str, migration: bool) -> Option<Action> {
    let modal = widgets::dialog(ctx, "apple-update", |ui| {
        ui.heading(tr!("软件更新", "Software Update"));
        if migration {
            ui.label(tr!("将保留配置并安装 UAC 安全桌面服务。Windows 会请求管理员确认，完成后重启 RCRemote。", "Keep your settings and install the UAC secure desktop service. Windows will request administrator approval, then RCRemote will restart."));
        } else { ui.label(tr!(
            format!("RCRemote {version} 已发布。安装并重启时，正在进行的连接会断开。"),
            format!("RCRemote {version} is available. Installing and restarting will disconnect active sessions.")
        )); }
        ui.horizontal_wrapped(|ui| {
            if button(ui, tr!("稍后", "Later"), true, false).clicked() {
                Some(Action::DeferUpdate)
            } else if button(ui, tr!("立即更新", "Update Now"), true, true).clicked() {
                Some(Action::ConfirmUpdate)
            } else {
                None
            }
        })
        .inner
    });
    modal
        .inner
        .or_else(|| modal.should_close().then_some(Action::DeferUpdate))
}
