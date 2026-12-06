use super::favorites::{Favorites, SavedDevice, Target};
use super::state::{PublicStatus, Snapshot};
use super::theme::{self, Face};
use crate::hub::{Agent, Settings, State};
use eframe::egui::{self, Color32, RichText, Ui};
use rcremote::hub::Device;
use std::io::Read;
use std::sync::mpsc;
use std::time::Duration;

pub enum Action {
    Back,
    Settings,
    Join,
    Logout,
    Connect,
    Cancel,
    Open(Target),
    Favorite(SavedDevice),
    CopyHost,
    RelayAccess,
    RelayNode,
}

#[derive(Default)]
pub struct Page {
    code: String,
    avatar_id: u64,
    avatar_result: Option<mpsc::Receiver<Option<egui::ColorImage>>>,
    avatar: Option<egui::TextureHandle>,
    device_settings: Option<(Settings, Settings)>,
}

impl Page {
    pub fn prefill(&mut self, code: &str) {
        self.code = code.chars().filter(|c| !c.is_whitespace()).collect();
    }

    pub fn account(&mut self, ui: &mut Ui, state: &State, width: f32) -> Option<Action> {
        self.update_avatar(ui.ctx(), if state.signed_in { state.github_id } else { 0 });
        let pal = theme::palette();
        let name = if state.signed_in {
            account_name(state)
        } else {
            "登录"
        };
        let avatar = state
            .signed_in
            .then_some((self.avatar.as_ref(), state.account.as_str()));
        let response = control(ui, name, width, false, true, true, avatar);
        let popup = response.id.with("account-menu");
        if response.clicked() {
            ui.memory_mut(|memory| memory.toggle_popup(popup));
        }
        let visuals = ui.visuals_mut();
        visuals.window_fill = theme::color(pal.panel);
        visuals.window_stroke = egui::Stroke::new(1.0_f32, theme::color(pal.rule));
        visuals.menu_corner_radius = egui::CornerRadius::ZERO;
        visuals.popup_shadow = egui::epaint::Shadow::NONE;
        let action = egui::popup_below_widget(
            ui,
            popup,
            &response,
            egui::PopupCloseBehavior::CloseOnClickOutside,
            |ui| {
                let mut action = None;
                configure(ui);
                ui.set_width(width);
                if state.signed_in {
                    ui.label(text(format!("@{}", state.account), 15, true));
                    ui.separator();
                }
                let label = if state.signed_in {
                    "组织服务"
                } else {
                    "接入组织服务"
                };
                if button(ui, label, width, !state.signed_in, true) {
                    action = Some(Action::Join);
                }
                if button(ui, "设置", width, false, true) {
                    action = Some(Action::Settings);
                }
                if state.signed_in && button(ui, "退出登录", width, false, !state.busy) {
                    action = Some(Action::Logout);
                }
                action
            },
        )
        .flatten();
        if action.is_some() {
            ui.memory_mut(|memory| memory.close_popup());
        }
        action
    }

    pub fn draw(&mut self, ui: &mut Ui, agent: &mut Agent) -> Option<Action> {
        configure(ui);
        let mut action = None;
        egui::ScrollArea::vertical().id_salt("organization-join").show(ui, |ui| {
            if button(ui, "返回", 84.0, false, true) {
                action = Some(Action::Back);
            }
            ui.add_space(12.0);
            title(ui, "ORGANIZATION", "组织服务");
            if !agent.state.status.is_empty() {
                status(ui, &agent.state.status, !agent.state.online);
            }
            if agent.state.signed_in {
                self.code.clear();
                ui.label(text(account_name(&agent.state), 20, true));
                ui.label(text(&agent.state.settings.url, 15, false));
                if !agent.state.service_version.is_empty() {
                    ui.label(text(format!("服务版本 v{}", agent.state.service_version), 15, false));
                }
                ui.separator();
                self.device_profile(ui, agent);
                if button(ui, "退出登录", 130.0, false, !agent.state.busy) {
                    agent.logout();
                }
            } else if let Some(challenge) = agent.state.challenge.clone() {
                self.device_settings = None;
                ui.label(text("在 GitHub 输入验证码", 16, true));
                ui.label(RichText::new(&challenge.user_code).font(Face::Field.id(29)));
                ui.horizontal_wrapped(|ui| {
                    if button(ui, "打开 GitHub", 140.0, true, true) {
                        ui.ctx().open_url(egui::OpenUrl::new_tab(challenge.verification_uri));
                    }
                    if button(ui, "复制验证码", 130.0, false, true) {
                        ui.ctx().copy_text(challenge.user_code);
                    }
                    if button(ui, "取消登录", 116.0, false, true) {
                        agent.cancel_login();
                    }
                });
            } else {
                ui.horizontal(|ui| {
                    ui.label(text("组织接入码", 16, true));
                    help(ui, "接入码由组织管理员提供。GitHub 登录后，同一账号的设备会自动出现在首页。");
                });
                let width = ui.available_width().min(520.0);
                let field = paste_field(ui, "join-code", &mut self.code, "粘贴组织接入码", width, !agent.state.busy);
                let ready = !agent.state.busy && (!self.code.is_empty() || !agent.state.settings.url.is_empty());
                if button(ui, "使用 GitHub 登录", 190.0, true, ready)
                    || ready && submitted(ui, &field)
                {
                    agent.login(&self.code);
                }
            }
        });
        action
    }

    fn device_profile(&mut self, ui: &mut Ui, agent: &mut Agent) {
        let settings = &agent.state.settings;
        let (original, draft) = self
            .device_settings
            .get_or_insert_with(|| (settings.clone(), settings.clone()));
        if original != settings {
            *original = settings.clone();
            *draft = settings.clone();
        }
        egui::CollapsingHeader::new(text("本机资料", 17, true)).show(ui, |ui| {
            for (label, field, limit) in [
                ("设备名称", &mut draft.name, 64),
                ("设备地区（可选）", &mut draft.region, 32),
            ] {
                ui.label(text(label, 15, true));
                ui.add(
                    egui::TextEdit::singleline(field)
                        .font(Face::Body.id(16))
                        .char_limit(limit)
                        .desired_width(ui.available_width().min(390.0)),
                );
            }
            #[cfg(windows)]
            if draft.can_host {
                ui.checkbox(
                    &mut draft.allow_cross_account,
                    "允许管理员授权的其他账号访问",
                );
            }
            if button(
                ui,
                "保存本机资料",
                140.0,
                true,
                draft != original && !agent.state.busy,
            ) {
                agent.apply(draft.clone());
            }
        });
    }

    fn update_avatar(&mut self, ctx: &egui::Context, id: u64) {
        if self.avatar_id != id {
            self.avatar_id = id;
            self.avatar = None;
            self.avatar_result = (id != 0).then(|| {
                let (tx, rx) = mpsc::channel();
                let ctx = ctx.clone();
                std::thread::spawn(move || {
                    let _ = tx.send(fetch_avatar(id));
                    ctx.request_repaint();
                });
                rx
            });
        }
        if let Some(Ok(image)) = self.avatar_result.as_ref().map(mpsc::Receiver::try_recv) {
            self.avatar = image.map(|image| {
                ctx.load_texture("github-avatar", image, egui::TextureOptions::LINEAR)
            });
            self.avatar_result = None;
        }
    }
}

pub fn dashboard(
    ui: &mut Ui,
    snapshot: &Snapshot,
    state: &State,
    favorites: &Favorites,
    code: &mut String,
) -> Option<Action> {
    configure(ui);
    let mut action = None;
    let bounds = ui.max_rect();
    let gap = 28.0;
    let split = bounds.left() + (bounds.width() - gap) * 0.48;
    let left = egui::Rect::from_min_max(bounds.min, egui::pos2(split, bounds.bottom()));
    let right = egui::Rect::from_min_max(egui::pos2(split + gap, bounds.top()), bounds.max);
    ui.painter().vline(
        split + gap / 2.0,
        bounds.y_range(),
        egui::Stroke::new(1.0_f32, theme::color(theme::palette().rule)),
    );
    column(ui, left, "organization-devices", |ui| {
        title(ui, "MY DEVICES", "我的设备");
        let connection = if state.online {
            "组织服务在线"
        } else {
            "正在重新连接组织服务"
        };
        status(ui, connection, !state.online);
        let service = &state.settings.url;
        let account = &state.account;
        if state.devices.is_empty() && state.online {
            ui.label(text(
                "使用同一 GitHub 账号接入的其他设备会显示在这里。",
                15,
                false,
            ));
        }
        for device in &state.devices {
            let target = Target::organization(service, account, device);
            let saved = favorites
                .entries()
                .iter()
                .any(|entry| entry.target == target);
            let compatible = device.protocol == rcremote::quic::VERSION;
            let detail = device_details(device, compatible);
            let can_connect = device.can_host && compatible && !snapshot.connecting;
            if let Some(chosen) = device_row(ui, &device.name, &detail, &target, saved, can_connect)
            {
                action = Some(chosen);
            }
        }
        ui.add_space(16.0);
        ui.label(text("收藏", 20, true));
        let mut empty = true;
        for device in favorites
            .entries()
            .iter()
            .filter(|entry| entry.target.belongs_to(service, account))
        {
            let (name, detail, reachable) = match &device.target {
                Target::Code(_) => (&device.name, String::from("连接码设备"), true),
                Target::Organization { id, .. } => {
                    if let Some(online) = state.devices.iter().find(|device| &device.id == id) {
                        let compatible = online.protocol == rcremote::quic::VERSION;
                        (
                            &online.name,
                            device_details(online, compatible),
                            compatible && online.can_host,
                        )
                    } else {
                        (&device.name, String::from("离线"), false)
                    }
                }
            };
            empty = false;
            if let Some(chosen) = device_row(
                ui,
                name,
                &detail,
                &device.target,
                true,
                reachable && !snapshot.connecting,
            ) {
                action = Some(chosen);
            }
        }
        if empty {
            ui.label(text("收藏的设备会保存在此。", 15, false));
        }
    });
    column(ui, right, "organization-connect", |ui| {
        title(ui, "LOCAL ACCESS", "本机远程访问");
        let width = ui.available_width();
        if cfg!(windows) {
            let can_copy = !snapshot.host_code.is_empty()
                || matches!(snapshot.public_status, PublicStatus::Open)
                || snapshot
                    .relay_registration
                    .as_ref()
                    .is_some_and(|relay| relay.code.is_some());
            let short = width < 380.0;
            let copy_label = if short {
                "复制码"
            } else {
                "复制本机连接码"
            };
            let relay_label = match (short, snapshot.relay_registration.is_some()) {
                (false, true) => "管理中继接入",
                (false, false) => "接入独立中继",
                (true, true) => "已接入",
                (true, false) => "接入中继",
            };
            let node_label = match (short, snapshot.relay_node_running) {
                (false, true) => "管理中继节点",
                (false, false) => "运行中继节点",
                (true, _) => "中继节点",
            };
            let width = (width - 2.0 * ui.spacing().item_spacing.x) / 3.0;
            ui.horizontal(|ui| {
                if button(ui, copy_label, width, can_copy, can_copy) {
                    action = Some(Action::CopyHost);
                }
                if button(ui, relay_label, width, false, true) {
                    action = Some(Action::RelayAccess);
                }
                if button(ui, node_label, width, false, true) {
                    action = Some(Action::RelayNode);
                }
            });
        } else {
            ui.label(text(&snapshot.host_status, 15, false));
        }
        if let Some(message) = snapshot.host_notice {
            status(ui, message, false);
        }
        ui.add_space(12.0);
        ui.separator();
        title(ui, "CONNECT", "通过连接码连接");
        let field = paste_field(
            ui,
            "dashboard-code",
            code,
            "粘贴设备连接码",
            width,
            !snapshot.connecting,
        );
        let mut input_type = None;
        let trimmed = code.trim();
        if trimmed.starts_with(rcremote::hub::JOIN_PREFIX) {
            input_type = Some("组织接入码");
        } else if rcremote::relay::is_invitation(trimmed) {
            input_type = Some("中继接入码");
        }
        let candidate = input_type
            .is_none()
            .then(|| crate::connection::parse_target(trimmed).ok())
            .flatten();
        if let Some(label) = input_type {
            ui.label(text(label, 15, true));
        } else if !snapshot.connecting {
            for line in &snapshot.preview {
                ui.label(text(line, 15, true));
            }
        }
        ui.horizontal_wrapped(|ui| {
            if snapshot.connecting {
                if button(ui, "取消连接", 125.0, true, true) {
                    action = Some(Action::Cancel);
                }
            } else {
                let ready = !trimmed.is_empty();
                if button(
                    ui,
                    if input_type.is_some() {
                        "接入"
                    } else {
                        "连接"
                    },
                    92.0,
                    true,
                    ready,
                ) || ready && submitted(ui, &field)
                {
                    action = Some(Action::Connect);
                }
                if let Some((address, _)) = candidate {
                    let target = Target::Code(trimmed.into());
                    let saved = favorites
                        .entries()
                        .iter()
                        .any(|entry| entry.target == target);
                    if button(ui, if saved { "已收藏" } else { "收藏" }, 86.0, false, true) {
                        let name = address
                            .trim_start_matches("rcr-relay://")
                            .split('/')
                            .next()
                            .unwrap_or(&address)
                            .to_owned();
                        action = Some(Action::Favorite(SavedDevice { name, target }));
                    }
                }
            }
        });
        if !snapshot.status.is_empty() {
            status(ui, &snapshot.status, true);
        }
    });
    action
}

fn column(ui: &mut Ui, rect: egui::Rect, id: &'static str, draw: impl FnOnce(&mut Ui)) {
    ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
        ui.set_clip_rect(ui.clip_rect().intersect(rect));
        egui::ScrollArea::vertical().id_salt(id).show(ui, draw);
    });
}

fn device_row(
    ui: &mut Ui,
    name: &str,
    detail: &str,
    target: &Target,
    saved: bool,
    can_connect: bool,
) -> Option<Action> {
    let pal = theme::palette();
    egui::Frame::NONE
        .fill(theme::color(pal.panel))
        .stroke(egui::Stroke::new(1.0_f32, theme::color(pal.rule)))
        .inner_margin(10)
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.add(egui::Label::new(text(name, 17, true)).truncate())
                .on_hover_text(name);
            ui.add(egui::Label::new(text(detail, 15, false)).truncate())
                .on_hover_text(detail);
            ui.horizontal_wrapped(|ui| {
                let connect = button(ui, "连接", 84.0, false, can_connect);
                let favorite = button(
                    ui,
                    if saved { "取消收藏" } else { "收藏" },
                    98.0,
                    false,
                    true,
                );
                if connect {
                    Some(Action::Open(target.clone()))
                } else if favorite {
                    Some(Action::Favorite(SavedDevice {
                        name: name.into(),
                        target: target.clone(),
                    }))
                } else {
                    None
                }
            })
            .inner
        })
        .inner
}

fn device_details(device: &Device, compatible: bool) -> String {
    let status = if !compatible {
        "协议不兼容"
    } else if device.can_host {
        "在线"
    } else {
        "仅主控"
    };
    format!("{status} / @{} / v{}", device.account, device.version)
}

pub fn device_label(device: &Device) -> String {
    format!(
        "{} / {}",
        device.name,
        device_details(device, device.protocol == rcremote::quic::VERSION)
    )
}

fn account_name(state: &State) -> &str {
    if !state.display_name.is_empty() {
        &state.display_name
    } else if !state.account.is_empty() {
        &state.account
    } else {
        "GitHub 账号"
    }
}

fn configure(ui: &mut Ui) {
    let pal = theme::palette();
    ui.spacing_mut().item_spacing = egui::vec2(8.0, 9.0);
    ui.visuals_mut().override_text_color = Some(theme::color(pal.ink));
    ui.visuals_mut().extreme_bg_color = theme::color(pal.panel);
    ui.visuals_mut().selection.bg_fill = theme::color(pal.accent);
    ui.visuals_mut().selection.stroke.color = theme::color(pal.on_accent);
    ui.visuals_mut().widgets.noninteractive.bg_stroke.color = theme::color(pal.rule);
}

fn text(value: impl Into<String>, size: i32, bold: bool) -> RichText {
    RichText::new(value).font(if bold { Face::Bold } else { Face::Body }.id(size))
}

fn title(ui: &mut Ui, label: &str, title: &str) {
    ui.label(RichText::new(format!("// {label}")).font(Face::Field.id(13)));
    ui.label(text(title, 26, true));
    ui.add_space(4.0);
}

fn help(ui: &mut Ui, message: &str) {
    let response = ui.add(egui::Label::new(text("ⓘ", 17, true)).sense(egui::Sense::hover()));
    response.on_hover_text(message);
}

fn status(ui: &mut Ui, message: &str, highlighted: bool) {
    let pal = theme::palette();
    let progress = ui
        .ctx()
        .animate_bool_with_time(ui.id().with(("status", message)), true, 0.18);
    egui::Frame::NONE
        .fill(
            theme::color(if highlighted { pal.accent } else { pal.chip })
                .gamma_multiply(0.55 + progress * 0.45),
        )
        .inner_margin(8)
        .show(ui, |ui| {
            ui.label(text(message, 16, true).color(theme::color(if highlighted {
                pal.on_accent
            } else {
                pal.ink
            })));
        });
}

fn code_field(
    ui: &mut Ui,
    id: &'static str,
    code: &mut String,
    hint: &str,
    width: f32,
    enabled: bool,
) -> egui::Response {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 44.0), egui::Sense::hover());
    let pal = theme::palette();
    ui.painter().rect_filled(rect, 0.0, theme::color(pal.panel));
    let edit = egui::TextEdit::singleline(code)
        .id(ui.id().with(id))
        .font(Face::Body.id(16))
        .hint_text(hint)
        .password(true)
        .char_limit(768)
        .min_size(rect.size())
        .frame(false)
        .margin(egui::Margin::symmetric(10, 0))
        .vertical_align(egui::Align::Center)
        .interactive(enabled);
    let response = ui.put(rect, edit);
    ui.painter().rect_stroke(
        rect,
        0.0,
        egui::Stroke::new(
            if response.has_focus() { 2.0_f32 } else { 1.0 },
            theme::color(if response.has_focus() {
                pal.ink
            } else {
                pal.rule
            }),
        ),
        egui::StrokeKind::Inside,
    );
    response
}

fn paste_field(
    ui: &mut Ui,
    id: &'static str,
    code: &mut String,
    hint: &str,
    width: f32,
    enabled: bool,
) -> egui::Response {
    ui.horizontal(|ui| {
        let field = code_field(ui, id, code, hint, (width - 80.0).max(72.0), enabled);
        if button(ui, "粘贴", 72.0, false, enabled) {
            field.request_focus();
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::RequestPaste);
        }
        field
    })
    .inner
}

fn submitted(ui: &Ui, field: &egui::Response) -> bool {
    field.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter))
}

fn button(ui: &mut Ui, label: &str, width: f32, primary: bool, enabled: bool) -> bool {
    control(ui, label, width, primary, enabled, false, None).clicked()
}

fn control(
    ui: &mut Ui,
    label: &str,
    width: f32,
    primary: bool,
    enabled: bool,
    bar: bool,
    avatar: Option<(Option<&egui::TextureHandle>, &str)>,
) -> egui::Response {
    let pal = theme::palette();
    let primary = primary && enabled;
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(width.min(ui.available_width()).max(16.0), 36.0),
        if enabled {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        },
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
    let hover = enabled && (response.hovered() || response.has_focus());
    let fill = theme::color(if primary {
        pal.accent
    } else if bar {
        pal.bar_chip
    } else {
        pal.chip
    });
    let points = vec![
        rect.left_top(),
        rect.right_top(),
        rect.right_bottom() - egui::vec2(0.0, 7.0),
        rect.right_bottom() - egui::vec2(7.0, 0.0),
        rect.left_bottom(),
    ];
    let shape = |color| egui::Shape::convex_polygon(points.clone(), color, egui::Stroke::NONE);
    ui.painter().add(shape(fill));
    let progress = ui.ctx().animate_bool_with_time(response.id, hover, 0.13);
    if progress > 0.0 && !primary {
        let wipe = egui::Rect::from_min_max(
            rect.min,
            egui::pos2(rect.left() + progress * rect.width(), rect.bottom()),
        );
        ui.painter()
            .with_clip_rect(wipe)
            .add(shape(theme::color(pal.accent)));
    }
    let ink = theme::color(if primary || hover {
        pal.on_accent
    } else if bar {
        pal.bar_ink
    } else if enabled {
        pal.ink
    } else {
        pal.ink2
    });
    let inset = if rect.width() < 100.0 { 4.0 } else { 10.0 };
    let mut label_area = rect.shrink2(egui::vec2(inset, 0.0));
    if let Some((texture, account)) = avatar {
        let at = egui::Rect::from_center_size(
            egui::pos2(rect.left() + 22.0, rect.center().y),
            egui::vec2(23.0, 23.0),
        );
        if let Some(texture) = texture {
            ui.painter().image(
                texture.id(),
                at,
                egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                Color32::WHITE,
            );
        } else {
            ui.painter().rect_filled(at, 0.0, theme::color(pal.accent));
            ui.painter().text(
                at.center(),
                egui::Align2::CENTER_CENTER,
                account.chars().next().unwrap_or('G').to_ascii_uppercase(),
                Face::Bold.id(14),
                theme::color(pal.on_accent),
            );
        }
        label_area.min.x = at.right() + 8.0;
    }
    ui.painter().with_clip_rect(label_area).text(
        if avatar.is_some() {
            label_area.left_center()
        } else {
            label_area.center()
        },
        if avatar.is_some() {
            egui::Align2::LEFT_CENTER
        } else {
            egui::Align2::CENTER_CENTER
        },
        label,
        Face::Bold.id(15),
        ink,
    );
    response
}

fn fetch_avatar(id: u64) -> Option<egui::ColorImage> {
    let http = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()?;
    let response = http
        .get(format!("https://avatars.githubusercontent.com/u/{id}?s=64"))
        .send()
        .ok()?
        .error_for_status()
        .ok()?;
    let mut bytes = Vec::new();
    response.take(512 * 1024).read_to_end(&mut bytes).ok()?;
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(256);
    limits.max_image_height = Some(256);
    reader.limits(limits);
    let image = reader.decode().ok()?.to_rgba8();
    Some(egui::ColorImage::from_rgba_unmultiplied(
        [image.width() as usize, image.height() as usize],
        image.as_raw(),
    ))
}
