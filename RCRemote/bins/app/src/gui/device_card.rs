use super::*;
fn update_locked(s: &State, id: &str) -> bool {
    matches!(
        s.update_status.get(id).map(String::as_str),
        Some("queued" | "checking" | "updating" | "current" | "updated")
    )
}
#[derive(PartialEq)]
pub(in crate::gui) struct UpdateConfirmation {
    pub(in crate::gui) id: String,
    url: String,
    owner: u64,
    name: String,
    version: String,
}
impl UpdateConfirmation {
    pub(in crate::gui) fn new(s: &State, id: String) -> Option<Self> {
        if !s.signed_in || !s.online || !s.update_devices.contains(&id) || update_locked(s, &id) {
            return None;
        }
        let d = s.devices.iter().find(|d| d.id == id)?;
        Some(Self {
            id,
            url: s.settings.url.clone(),
            owner: s.github_id,
            name: d.name.clone(),
            version: d.version.clone(),
        })
    }
    pub(in crate::gui) fn show(&self, ctx: &egui::Context, s: &State) -> Option<bool> {
        if Self::new(s, self.id.clone()).as_ref() != Some(self) {
            return Some(false);
        }
        let modal = egui::Modal::new("confirm-device-update".into())
            .frame(egui::Frame::popup(&ctx.style()).inner_margin(22).corner_radius(18))
            .show(ctx, |ui| {
                ui.set_width(328.0);
                ui.label(text(tr!("远程更新 RCRemote", "Update RCRemote remotely"), 20, true));
                ui.add_space(8.0);
                ui.label(text(format!("{} · v{}", self.name, self.version), 16, true));
                let notice = tr!(
                    "有新版时会重启这台设备上的 RCRemote，断开当前连接。电脑不会重启。",
                    "If an update is available, RCRemote will restart and disconnect active sessions. The computer won't restart."
                );
                ui.label(text(notice, 15, false));
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    let cancel = button(ui, tr!("取消", "Cancel"), 104.0, false, true);
                    let ok = button(ui, tr!("检查并更新", "Check and update"), 190.0, true, true);
                    if cancel { Some(false) } else if ok { Some(true) } else { None }
                }).inner
            });
        modal
            .inner
            .or_else(|| modal.should_close().then_some(false))
    }
}

pub(in crate::gui) fn control_banner(ui: &Ui, snapshot: &Snapshot) {
    if let Some(peer) = &snapshot.controller {
        crate::gui::toast::notice(
            ui.ctx(),
            &format!("{} · {peer}", tr!("正在被控制", "Under remote control")),
        );
    }
}

pub(in crate::gui) fn device_button(
    ui: &mut Ui,
    row: &ListedDevice<'_>,
    available: bool,
    controlled: bool,
) -> egui::Response {
    let locked = controlled || row.session == DeviceSession::Connected;
    let open = row.session.can_focus();
    let enabled = !locked && (open || (row.session == DeviceSession::Idle && available));
    let (caption, label) = if locked {
        (
            tr!("正在被控制", "Under control"),
            tr!(
                format!("{}正在被控制", row.name),
                format!("{} is under remote control", row.name)
            ),
        )
    } else if open {
        (
            tr!("打开会话", "Open Session"),
            tr!(
                format!("打开{}的会话", row.name),
                format!("Open session with {}", row.name)
            ),
        )
    } else {
        (
            tr!("连接", "Connect"),
            tr!(
                format!("连接{}", row.name),
                format!("Connect to {}", row.name)
            ),
        )
    };
    let response = ui
        .add_enabled_ui(enabled, |ui| {
            control(
                ui,
                caption,
                if locked || open { 132.0 } else { 86.0 },
                true,
                enabled,
                false,
                None,
            )
        })
        .inner;
    response
        .ctx
        .accesskit_node_builder(response.id, |node| node.set_label(label));
    response
}

fn device_heading(ui: &mut Ui, name: &str, available: bool, ink: Color32) {
    let p = theme::palette();
    let font_size = if ui.available_width() < 100.0 { 14 } else { 17 };
    ui.horizontal(|ui| {
        let icon_width = 32.0;
        let gap = 6.0;
        ui.spacing_mut().item_spacing.x = gap;
        // The online dot and its stroke extend beyond the monitor outline.
        let (slot, _) = ui.allocate_exact_size(egui::vec2(icon_width, 24.0), egui::Sense::hover());
        let r = egui::Rect::from_min_size(slot.min, egui::vec2(26.0, 24.0));
        let pen = egui::Stroke::new(1.6_f32, ink);
        let screen =
            egui::Rect::from_min_size(r.min + egui::vec2(1.0, 1.0), egui::vec2(23.0, 16.0));
        ui.painter()
            .rect_stroke(screen, 3, pen, egui::StrokeKind::Inside);
        ui.painter().line_segment(
            [
                screen.center_bottom(),
                screen.center_bottom() + egui::vec2(0.0, 4.0),
            ],
            pen,
        );
        ui.painter()
            .hline(r.left() + 7.0..=r.right() - 7.0, r.bottom() - 3.0, pen);
        if available {
            ui.painter().circle(
                screen.right_bottom(),
                4.0,
                Color32::from_rgb(34, 173, 112),
                egui::Stroke::new(1.5_f32, theme::color(p.panel)),
            );
        }
        ui.add(egui::Label::new(text(name, font_size, true).color(ink)).truncate())
            .on_hover_text(name);
    });
}

pub(in crate::gui) fn device_row(ui: &mut Ui, row: &ListedDevice<'_>, s: &State) -> Option<Action> {
    let (availability, available) = row.availability(s.online);
    let controlled = s.controlled_devices.iter().any(|id| id == row.id);
    let p = theme::palette();
    let dimmed = row.offline || !s.online;
    let radius = if apple() { 16 } else { 10 };
    let panel = theme::color(p.panel);
    let ink = theme::color(p.ink);
    let ink = if dimmed { ink.lerp_to_gamma(panel, 0.42) } else { ink };
    let mut action = None;
    let card = egui::Frame::NONE
        .corner_radius(radius)
        .inner_margin(12)
        .stroke(egui::Stroke::new(1.0_f32, theme::color(p.rule)))
        .fill(if dimmed { panel.lerp_to_gamma(theme::color(p.paper), 0.55) } else { panel })
        .show(ui, |ui| {
            let width = ui.available_width();
            let rect = ui.available_rect_before_wrap();
            let left = egui::Rect::from_min_max(rect.min, egui::pos2(rect.center().x - 6.0, rect.bottom()));
            ui.scope_builder(egui::UiBuilder::new().max_rect(left), |ui| {
                let mut clip = ui.clip_rect();
                clip.max.x = clip.max.x.min(left.right());
                ui.set_clip_rect(clip);
                device_heading(ui, row.name, available, ink);
                let detail = row.details(availability);
                let label = if let Some(device) = row.device.filter(|_| ui.available_width() < 180.0) {
                    let summary = format!("{availability} · v{}", device.version);
                    egui::Label::new(text(summary, 14, false).color(ink)).wrap()
                } else {
                    egui::Label::new(text(&detail, 15, false).color(ink)).truncate()
                };
                ui.add(label).on_hover_text(detail);
                if let Some(status) = row.session.status().filter(|_| row.session != DeviceSession::Connected) {
                    crate::gui::toast::notice(ui.ctx(), &format!("{} · {status}", row.name));
                }
                ui.horizontal_wrapped(|ui| {
                    if row.waiting_for_login && row.session == DeviceSession::Idle && !controlled {
                        let enabled = s.online && s.signed_in && s.github_id != 0;
                        if button(ui, tr!("就绪后连接", "Connect when ready"), 168.0, true, enabled) {
                            action = Some(Action::OpenDevice(row.id.into()));
                        }
                        return;
                    }
                    if device_button(ui, row, available, controlled).clicked() {
                        action = Some(Action::OpenDevice(row.id.into()));
                    }
                    if s.update_devices.iter().any(|id| id == row.id) {
                        let label = match s.update_status.get(row.id).map(String::as_str) {
                            Some("queued") => tr!("已排队", "Queued"),
                            Some("checking") => tr!("检查中", "Checking"),
                            Some("updating") => tr!("更新中", "Updating"),
                            Some("failed") => tr!("重试更新", "Retry update"),
                            Some("updated") => tr!("已更新", "Updated"),
                            Some("current") => tr!("已是最新", "Up to date"),
                            _ => tr!("远程更新", "Update"),
                        };
                        if button(ui, label, 118.0, false, available && !update_locked(s, row.id)) {
                            action = Some(Action::UpdateDevice(row.id.into()));
                        }
                    }
                });
            });
            ui.set_min_width(width);
        });
    let bounds = card.response.rect.shrink(1.0);
    let preview_rect = egui::Rect::from_min_max(
        egui::pos2(bounds.center().x, bounds.top()),
        bounds.max,
    );
    let corners = egui::CornerRadius { nw: 0, ne: radius - 1, sw: 0, se: radius - 1 };
    let preview = s.desktop_previews.get(row.id).filter(|_| available || dimmed);
    let painter = ui.painter().with_clip_rect(preview_rect);
    if let Some(preview) = preview {
        let texture = preview.texture.get_or_init(|| {
            ui.ctx().load_texture("device wallpaper", preview.image.clone(), egui::TextureOptions::LINEAR)
        });
        let source_aspect = texture.aspect_ratio();
        let target_aspect = preview_rect.aspect_ratio();
        let uv_size = egui::vec2(
            (target_aspect / source_aspect).min(1.0),
            (source_aspect / target_aspect).min(1.0),
        );
        let uv = egui::Rect::from_center_size(egui::pos2(0.5, 0.5), uv_size);
        painter.add(
            egui::epaint::RectShape::filled(preview_rect, corners, Color32::WHITE)
                .with_texture(texture.id(), uv),
        );
        if dimmed {
            painter.rect_filled(
                preview_rect,
                corners,
                theme::color(p.paper).gamma_multiply(0.78),
            );
        }
    } else {
        painter.rect_filled(preview_rect, corners, theme::color(p.paper));
    }
    let owned = row.device.is_none_or(|d| d.account.eq_ignore_ascii_case(&s.account));
    if owned && s.signed_in && s.github_id != 0 && s.local_device_id.as_deref() != Some(row.id) {
        let width = (preview_rect.width() - 12.0).clamp(36.0, 96.0);
        let rect = egui::Rect::from_min_size(
            preview_rect.right_bottom() - egui::vec2(width + 6.0, 38.0), egui::vec2(width, 32.0));
        let label = if width >= 78.0 { tr!("设备管理", "Manage") } else { tr!("管理", "Edit") };
        let button = egui::Button::new(text(label, 14, true).color(theme::color(p.ink)))
            .fill(panel).stroke(egui::Stroke::new(1.0_f32, theme::color(p.rule))).corner_radius(8);
        ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
            if !s.online { ui.disable(); }
            if ui.put(rect, button).clicked() { action = Some(Action::ManageDevice(row.id.into())); }
        });
    }
    action
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_row_fills_the_right_half_inside_the_border_and_disables_offline_devices() {
        let ctx = egui::Context::default();
        theme::load_fonts(&ctx);
        ctx.enable_accesskit();
        let mut agent = Agent::isolated();
        agent.state.online = true;
        agent.state.signed_in = true;
        agent.state.github_id = 42;
        agent.state.account = "owner".into();
        agent.state.desktop_previews.insert("desk".into(), std::sync::Arc::new(
            crate::hub::TestDevicePreview {
                revision: "fixture".into(),
                image: egui::ColorImage::new([320, 160], Color32::BLUE),
                texture: Default::default(),
            },
        ));
        let device = Device {
            id: "desk".into(), name: "Desk".into(), host_epoch: None, can_host: true,
            account: "owner".into(), version: "1.9.8".into(), protocol: rcremote::quic::VERSION,
        };
        let draw = |offline: bool| ctx.run(egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(440.0, 220.0))),
            ..Default::default()
        }, |ctx| {
            egui::CentralPanel::default().frame(egui::Frame::NONE).show(ctx, |ui| {
                let row = ListedDevice {
                    id: &device.id, name: &device.name, device: (!offline).then_some(&device),
                    waiting_for_login: false, offline, session: DeviceSession::Idle,
                };
                assert!(device_row(ui, &row, &agent.state).is_none());
            });
        });
        let online = draw(false);
        let border = online.shapes.iter().find_map(|shape| match &shape.shape {
            egui::Shape::Rect(rect) if rect.stroke.color == theme::color(theme::palette().rule) => Some(rect),
            _ => None,
        }).unwrap();
        let preview = online.shapes.iter().find_map(|shape| match &shape.shape {
            egui::Shape::Rect(rect) if rect.brush.is_some() => Some(rect),
            _ => None,
        }).unwrap();
        assert_eq!(preview.rect.left(), border.rect.center().x);
        assert!((preview.rect.right() - (border.rect.right() - 0.5)).abs() <= 1.0);
        assert!(preview.corner_radius.ne > 0 && preview.corner_radius.nw == 0);
        let offline = draw(true);
        for output in [&online, &offline] {
            assert!(output.shapes.iter().any(|shape| matches!(&shape.shape,
                egui::Shape::Text(t) if t.galley.text() == "设备管理")));
        }
        assert!(offline.platform_output.accesskit_update.as_ref().unwrap().nodes.iter().any(|(_, node)| {
            node.label() == Some("连接Desk") && node.is_disabled()
        }));
        assert!(offline.shapes.iter().any(|shape| matches!(&shape.shape,
            egui::Shape::Text(text) if text.galley.text() == "设备离线"
        )));
        let image_index = offline.shapes.iter().position(|shape| matches!(&shape.shape,
            egui::Shape::Rect(rect) if rect.brush.is_some()
        )).expect("the last received wallpaper should stay on the offline card");
        assert!(offline.shapes[image_index + 1..].iter().any(|shape| matches!(&shape.shape,
            egui::Shape::Rect(rect) if rect.fill == theme::color(theme::palette().paper).gamma_multiply(0.78)
        )));
    }

    #[test]
    fn device_row_keeps_painted_name_clear_of_online_monitor_and_pane_edge() {
        for (short, long) in [
            ("Desk", "Living room workstation".repeat(8)),
            ("电脑", "客厅远程工作站".repeat(16)),
        ] {
            for width in [220.0, 280.0, 560.0] {
                for (name, should_elide) in [(short, false), (long.as_str(), true)] {
                    let ctx = egui::Context::default();
                    theme::load_fonts(&ctx);
                    let mut agent = Agent::isolated();
                    agent.state.online = true;
                    let device = Device {
                        host_epoch: None,
                        id: "desk".into(),
                        name: name.into(),
                        account: "user".into(),
                        version: "1.0".into(),
                        protocol: rcremote::quic::VERSION,
                        can_host: true,
                    };
                    let row = ListedDevice {
                        id: &device.id,
                        name: &device.name,
                        device: Some(&device),
                        waiting_for_login: false,
                        offline: false,
                        session: DeviceSession::Idle,
                    };
                    let mut pane_right = 0.0;
                    let output = ctx.run(
                        egui::RawInput {
                            screen_rect: Some(egui::Rect::from_min_size(
                                egui::Pos2::ZERO,
                                egui::vec2(width, 180.0),
                            )),
                            ..Default::default()
                        },
                        |ctx| {
                            egui::CentralPanel::default()
                                .frame(egui::Frame::NONE)
                                .show(ctx, |ui| {
                                    let pane = ui.available_rect_before_wrap().shrink(16.0);
                                    column(ui, pane, "organization-devices", |ui| {
                                        pane_right = ui.available_rect_before_wrap().right();
                                        ui.push_id(row.id, |ui| device_row(ui, &row, &agent.state));
                                    });
                                });
                        },
                    );
                    let mut icon = egui::Rect::NOTHING;
                    let mut title = None;
                    for clipped in &output.shapes {
                        match &clipped.shape {
                            egui::Shape::Circle(dot) if dot.fill == Color32::from_rgb(34, 173, 112) => {
                                icon = icon.union(clipped.shape.visual_bounding_rect());
                            }
                            egui::Shape::Text(text) if text.galley.text() == name => {
                                assert_eq!(text.galley.elided, should_elide, "{name} at {width}");
                                title = Some(clipped.shape.visual_bounding_rect());
                            }
                            _ => {}
                        }
                    }
                    let title = title.expect("device name should paint text");
                    assert!(icon.is_positive(), "the monitor online dot should paint");
                    assert!(title.is_positive(), "{name} at {width}");
                    assert!(icon.right() < title.left(), "{name} at {width}");
                    // The device frame contributes a 12-point margin and a 1-point stroke.
                    assert!(title.right() <= (pane_right + 16.0) / 2.0 - 6.0, "{name} at {width}");
                }
            }
        }
    }

    #[test]
    fn remote_update_confirmation_is_bound_to_account_hub_and_target() {
        let mut agent = Agent::isolated();
        let s = &mut agent.state;
        s.signed_in = true;
        s.online = true;
        s.github_id = 7;
        s.devices.push(Device {
            host_epoch: None,
            id: "desk".into(),
            name: "Desk".into(),
            account: "user".into(),
            version: "1.8.41".into(),
            protocol: rcremote::quic::VERSION,
            can_host: true,
        });
        let dialog = |state: &State| UpdateConfirmation::new(state, "desk".into());
        assert!(dialog(s).is_none());
        s.update_devices.push("desk".into());
        let original = dialog(s).unwrap();
        s.controlled_devices.push("desk".into());
        assert!(dialog(s).as_ref() == Some(&original));
        s.github_id += 1;
        assert!(dialog(s).as_ref() != Some(&original));
        s.github_id -= 1;
        s.settings.url.push_str("/changed");
        assert!(dialog(s).as_ref() != Some(&original));
        for status in ["queued", "checking", "updating", "current", "updated"] {
            s.update_status.insert("desk".into(), status.into());
            assert!(dialog(s).is_none());
        }
        s.update_status.insert("desk".into(), "failed".into());
        assert!(dialog(s).is_some());
        s.online = false;
        assert!(dialog(s).is_none());
    }
}
