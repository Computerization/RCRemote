use super::theme::{self, Face};
use crate::hub::{Agent, Settings};
use eframe::egui::{self, Color32, RichText, Ui, Vec2};
use rcremote::hub::Device;

pub enum Action {
    Back,
    Connect(String),
    Cancel,
}

pub struct Page {
    draft: Settings,
    previous: Settings,
}

impl Page {
    pub fn new(settings: Settings) -> Self {
        Self {
            draft: settings.clone(),
            previous: settings,
        }
    }

    pub fn draw(&mut self, ui: &mut Ui, agent: &mut Agent) -> Option<Action> {
        let mut action = None;
        if agent.state.settings != self.previous {
            self.previous = agent.state.settings.clone();
            self.draft = self.previous.clone();
        }
        let pal = theme::palette();
        let ink = theme::color(pal.ink);
        let rect = ui.available_rect_before_wrap();
        let width = (rect.width() - 48.0).clamp(240.0, 760.0);
        let left = rect.center().x - width / 2.0;
        let column = egui::Rect::from_min_max(
            egui::pos2(left, rect.top()),
            egui::pos2(left + width, rect.bottom()),
        );
        ui.spacing_mut().item_spacing = egui::vec2(10.0, 10.0);
        ui.style_mut().override_font_id = Some(Face::Body.id(15));
        ui.visuals_mut().override_text_color = Some(ink);
        ui.visuals_mut().extreme_bg_color = theme::color(pal.panel);
        ui.visuals_mut().selection.bg_fill = theme::color(pal.chip);
        ui.visuals_mut().selection.stroke.color = ink;
        ui.visuals_mut().widgets.inactive.bg_fill = theme::color(pal.chip);
        ui.visuals_mut().widgets.inactive.fg_stroke.color = ink;
        ui.visuals_mut().widgets.hovered.fg_stroke.color = ink;
        ui.visuals_mut().widgets.active.fg_stroke.color = ink;
        ui.visuals_mut().widgets.hovered.bg_fill = theme::color(pal.chip);
        ui.visuals_mut().widgets.active.bg_fill = theme::color(pal.chip);
        ui.visuals_mut().widgets.noninteractive.bg_stroke.color = theme::color(pal.rule);

        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(column)
                .layout(egui::Layout::top_down(egui::Align::Min)),
            |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("organization-scroll")
                    .show(ui, |ui| {
                        ui.add_space(12.0);
                        ui.horizontal(|ui| {
                            if button(ui, "返回", false, true) {
                                action = Some(Action::Back);
                            }
                            ui.label(RichText::new("组织接入").font(Face::Bold.id(24)));
                        });
                        if !agent.state.status.is_empty() {
                            egui::Frame::NONE
                                .fill(theme::color(if agent.state.online {
                                    pal.chip
                                } else {
                                    pal.accent
                                }))
                                .inner_margin(10)
                                .show(ui, |ui| {
                                    let color = if agent.state.online {
                                        pal.ink
                                    } else {
                                        pal.on_accent
                                    };
                                    ui.label(
                                        RichText::new(&agent.state.status)
                                            .strong()
                                            .size(16.0)
                                            .color(theme::color(color)),
                                    );
                                });
                        }
                        ui.separator();

                        if agent.state.signed_in {
                            let label = if agent.state.account.is_empty() {
                                agent.state.settings.url.clone()
                            } else {
                                format!("@{}  /  {}", agent.state.account, agent.state.settings.url)
                            };
                            ui.label(RichText::new(label).strong().size(16.0));
                        } else {
                            field(
                                ui,
                                "组织服务地址",
                                &mut self.draft.url,
                                "remote.example.org:443",
                                255,
                            );
                        }
                        field(ui, "本机名称", &mut self.draft.name, "显示在设备列表中", 64);
                        if agent.state.signed_in {
                            field(
                                ui,
                                "设备所在地区（可选）",
                                &mut self.draft.region,
                                "与管理员配置一致，例如 CN-EAST",
                                32,
                            );
                            #[cfg(windows)]
                            {
                                ui.checkbox(&mut self.draft.can_host, "允许组织账号控制此设备");
                                ui.add_enabled(
                                    self.draft.can_host,
                                    egui::Checkbox::new(
                                        &mut self.draft.allow_cross_account,
                                        "允许管理员授权的其他账号控制此设备",
                                    ),
                                );
                            }
                        }
                        let changed = self.draft != agent.state.settings;
                        ui.horizontal_wrapped(|ui| {
                            if agent.state.signed_in {
                                if button(ui, "保存设置", changed, changed && !agent.state.busy)
                                {
                                    agent.apply(self.draft.clone());
                                }
                                if button(ui, "退出账号", false, !agent.state.busy) {
                                    agent.logout();
                                }
                            } else if agent.state.challenge.is_none() {
                                let ready = !self.draft.url.trim().is_empty() && !agent.state.busy;
                                if button(ui, "使用 GitHub 登录", true, ready) {
                                    agent.login(self.draft.clone());
                                }
                            }
                        });

                        if let Some(challenge) = &agent.state.challenge {
                            let code = challenge.user_code.clone();
                            let url = challenge.verification_uri.clone();
                            ui.separator();
                            ui.label(RichText::new("在 GitHub 输入此验证码").size(16.0).strong());
                            ui.label(RichText::new(&code).monospace().size(24.0).strong());
                            ui.horizontal_wrapped(|ui| {
                                if button(ui, "打开 GitHub 授权", true, true) {
                                    ui.ctx().open_url(egui::OpenUrl::new_tab(url));
                                }
                                if button(ui, "复制验证码", false, true) {
                                    ui.ctx().copy_text(code);
                                }
                                if button(ui, "取消登录", false, true) {
                                    agent.cancel_login();
                                }
                            });
                        }

                        if agent.state.signed_in {
                            ui.separator();
                            ui.label(RichText::new("在线设备").size(19.0).strong());
                            if agent.state.connecting {
                                if button(ui, "取消连接", false, true) {
                                    action = Some(Action::Cancel);
                                }
                            } else if agent.state.online && agent.state.devices.is_empty() {
                                ui.label("使用同一组织服务登录另一台设备后，它会出现在这里。");
                            }
                            for device in &agent.state.devices {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(RichText::new(device_label(device)).strong());
                                    let compatible = device.protocol == rcremote::PROTO_VERSION;
                                    ui.label(format!(
                                        "@{}  /  v{}  /  {}",
                                        device.account,
                                        device.version,
                                        if compatible {
                                            "兼容"
                                        } else {
                                            "协议不兼容"
                                        }
                                    ));
                                    if button(
                                        ui,
                                        "连接",
                                        true,
                                        device.can_host && compatible && !agent.state.connecting,
                                    ) {
                                        action = Some(Action::Connect(device.id.clone()));
                                    }
                                });
                                ui.separator();
                            }
                        }
                        ui.add_space(16.0);
                    })
            },
        );
        action
    }
}

pub fn device_label(device: &Device) -> String {
    if device.can_host {
        device.name.clone()
    } else {
        format!("{} / 未开启被控", device.name)
    }
}

fn field(ui: &mut Ui, label: &str, value: &mut String, hint: &str, limit: usize) {
    ui.label(RichText::new(label).strong().size(15.0));
    ui.add_sized(
        [ui.available_width().min(460.0), 32.0],
        egui::TextEdit::singleline(value)
            .hint_text(hint)
            .char_limit(limit),
    );
}

fn button(ui: &mut Ui, label: &str, primary: bool, enabled: bool) -> bool {
    let pal = theme::palette();
    let font = Face::Bold.id(15);
    let galley = ui
        .painter()
        .layout_no_wrap(label.into(), font, Color32::PLACEHOLDER);
    let size = Vec2::new(galley.size().x + 28.0, 34.0);
    let (rect, response) = ui.allocate_exact_size(
        size,
        if enabled {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        },
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
    let lit = enabled && (primary || response.hovered() || response.has_focus());
    let color = theme::color(if lit { pal.accent } else { pal.chip });
    let ink = theme::color(if lit {
        pal.on_accent
    } else if enabled {
        pal.ink
    } else {
        pal.ink2
    });
    let cut = 6.0;
    ui.painter().add(egui::Shape::convex_polygon(
        vec![
            rect.left_top(),
            rect.right_top(),
            rect.right_bottom() - egui::vec2(0.0, cut),
            rect.right_bottom() - egui::vec2(cut, 0.0),
            rect.left_bottom(),
        ],
        color,
        if response.has_focus() {
            egui::Stroke::new(1.0, theme::color(pal.on_accent))
        } else {
            egui::Stroke::NONE
        },
    ));
    ui.painter()
        .galley_with_override_text_color(rect.center() - galley.size() / 2.0, galley, ink);
    enabled && response.clicked()
}
