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
            .area(egui::Modal::default_area("confirm-device-update".into()).fade_in(false))
            .frame(egui::Frame::popup(&ctx.style()).fill(theme::color(theme::palette().panel)).inner_margin(22).corner_radius(18))
            .show(ctx, |ui| {
                configure(ui);
                ui.set_width(328.0);
                ui.label(text(tr!("远程更新 RCRemote", "Update RCRemote remotely"), 20, true));
                ui.add_space(8.0);
                ui.label(text(format!("{}  v{}", self.name, self.version), 16, true));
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
        modal.inner.or_else(|| modal.should_close().then_some(false))
    }
}

pub(in crate::gui) fn control_banner(ui: &Ui, snapshot: &Snapshot) {
    if let Some(peer) = &snapshot.controller {
        crate::gui::toast::notice(
            ui.ctx(),
            &format!("{}  {peer}", tr!("正在被控制", "Under remote control")),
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
            tr!(format!("连接{}", row.name), format!("Connect to {}", row.name)),
        )
    };
    let response = ui
        .add_enabled_ui(enabled, |ui| {
            control(ui, caption, 188.0, true, enabled, false, None)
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
        let screen = egui::Rect::from_min_size(r.min + egui::vec2(1.0, 1.0), egui::vec2(23.0, 16.0));
        ui.painter().rect_stroke(screen, 3, pen, egui::StrokeKind::Inside);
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
    let (status, available) = row.availability(s.online);
    let controlled = s.controlled_devices.iter().any(|id| id == row.id);
    let dimmed = row.offline || !s.online;
    let p = theme::palette();
    let panel = theme::color(p.panel);
    let ink = theme::color(p.ink);
    let radius = if apple() { 16 } else { 10 };
    let preview = s.desktop_previews.get(row.id);
    let width = ui.available_width();
    let aspect = preview.map_or(16.0 / 9.0, |v| v.image.size[0] as f32 / v.image.size[1] as f32);
    let height = (width / aspect).clamp(116.0, width.max(116.0));
    let (card, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let inner = card.shrink(1.0);
    let painter = ui.painter().clone();
    painter.rect_filled(card, radius, theme::color(p.paper));
    if let Some(preview) = preview {
        let texture = preview.texture[usize::from(dimmed)].get_or_init(|| {
            let mut image = preview.image.clone();
            if dimmed {
                for pixel in &mut image.pixels {
                    let gray =
                        (54 * u16::from(pixel.r()) + 183 * u16::from(pixel.g()) + 19 * u16::from(pixel.b()))
                            >> 8;
                    *pixel = Color32::from_gray(gray as u8);
                }
            }
            ui.ctx()
                .load_texture("device wallpaper", image, egui::TextureOptions::LINEAR)
        });
        let w = inner.width().min(inner.height() * aspect);
        let image = egui::Rect::from_center_size(inner.center(), egui::vec2(w, w / aspect));
        painter.add(
            egui::epaint::RectShape::filled(image, radius - 1, Color32::WHITE).with_texture(
                texture.id(),
                egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
            ),
        );
    } else {
        painter.rect_filled(inner, radius - 1, panel);
        painter.text(
            inner.center() + egui::vec2(0.0, 18.0),
            egui::Align2::CENTER_CENTER,
            tr!("暂无桌面预览", "Preview unavailable"),
            Face::Body.id(14),
            ink,
        );
    }
    let menu_rect = egui::Rect::from_min_size(
        inner.right_top() + egui::vec2(-TOUCH - 6.0, 6.0),
        egui::Vec2::splat(TOUCH),
    );
    let waiting = row.waiting_for_login && row.session == DeviceSession::Idle && !controlled;
    let ready = s.online && s.signed_in && s.github_id != 0;
    let enabled = if waiting {
        ready
    } else {
        !controlled && (row.session.can_focus() || (row.session == DeviceSession::Idle && available))
    };
    let caption = if waiting {
        tr!("就绪后连接", "Connect when ready")
    } else if row.session.can_focus() {
        tr!("打开会话", "Open Session")
    } else {
        tr!("连接", "Connect")
    };
    let mut action = None;
    let mut target = card;
    target.max.x = menu_rect.left();
    let mut body = ui.new_child(egui::UiBuilder::new().max_rect(target));
    if !enabled {
        body.disable();
    }
    let hit = body.interact(target, ui.id().with("open-card"), egui::Sense::click());
    let label = if row.session.can_focus() {
        tr!(
            format!("打开{}的会话", row.name),
            format!("Open session with {}", row.name)
        )
    } else {
        format!("{caption}{}", row.name)
    };
    hit.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, &label));
    let strip = egui::Rect::from_min_max(menu_rect.left_bottom(), card.max);
    let tail = body.interact(
        strip,
        ui.id().with("open-edge"),
        egui::Sense::click().difference(egui::Sense::focusable_noninteractive()),
    );
    if !enabled {
        hit.ctx.accesskit_node_builder(hit.id, |node| {
            node.set_disabled();
            node.set_value(status);
        });
    }
    if waiting || row.session.can_focus() || (!available && !dimmed) {
        let label = if enabled { caption } else { status };
        let rect = egui::Rect::from_min_size(
            inner.left_bottom() + egui::vec2(6.0, -42.0),
            egui::vec2((width - 14.0).min(206.0), 36.0),
        );
        painter.rect_filled(rect, 6, panel);
        painter.with_clip_rect(rect).text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            label,
            Face::Bold.id(14),
            ink,
        );
    }
    if (hit.clicked() || tail.clicked()) && enabled && !ui.memory(|m| m.any_popup_open()) {
        action = Some(Action::OpenDevice(row.id.into()));
    }
    let hover = hit.hovered() || tail.hovered() || hit.has_focus();
    hit.on_hover_cursor(if enabled {
        egui::CursorIcon::PointingHand
    } else {
        egui::CursorIcon::Default
    })
    .on_hover_text(if enabled {
        caption
    } else if controlled {
        tr!("正在被控制", "Under control")
    } else {
        status
    });
    let title_width = painter
        .layout_no_wrap(row.name.into(), Face::Bold.id(17), ink)
        .size()
        .x;
    let badge = egui::Rect::from_min_size(
        inner.min + egui::Vec2::splat(6.0),
        egui::vec2((title_width + 62.0).min(width - TOUCH - 20.0), TOUCH),
    );
    painter.rect_filled(badge, 8, panel);
    let mut header =
        ui.new_child(egui::UiBuilder::new().max_rect(badge.shrink2(egui::vec2(9.0, (TOUCH - 24.0) / 2.0))));
    header.spacing_mut().interact_size.y = 24.0;
    device_heading(&mut header, row.name, !dimmed, ink);
    if dimmed {
        painter.rect_filled(
            inner,
            radius - 1,
            Color32::from_rgba_unmultiplied(84, 84, 84, 145),
        );
    }
    painter.rect_stroke(
        card,
        radius,
        egui::Stroke::new(
            if hover && enabled { 2.0_f32 } else { 1.0_f32 },
            theme::color(if hover && enabled { p.accent } else { p.rule }),
        ),
        egui::StrokeKind::Inside,
    );
    if let Some(status) = row
        .session
        .status()
        .filter(|_| row.session != DeviceSession::Connected)
    {
        crate::gui::toast::notice(ui.ctx(), &format!("{}  {status}", row.name));
    }
    let owned = row
        .device
        .is_none_or(|d| d.account.eq_ignore_ascii_case(&s.account));
    let manage = owned && s.signed_in && s.github_id != 0 && s.local_device_id.as_deref() != Some(row.id);
    let more = ui
        .interact(menu_rect, ui.id().with("more"), egui::Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    more.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, true, tr!("更多操作", "More actions"))
    });
    let popup = more.id.with("actions");
    if more.clicked() {
        ui.memory_mut(|m| m.toggle_popup(popup));
    }
    let active = more.hovered() || more.has_focus() || ui.memory(|m| m.is_popup_open(popup));
    painter.rect_filled(
        menu_rect,
        8,
        if active {
            panel.lerp_to_gamma(ink, 0.16)
        } else {
            panel
        },
    );
    for dy in [-7.0, 0.0, 7.0] {
        painter.circle_filled(menu_rect.center() + egui::vec2(0.0, dy), 2.0, ink);
    }
    if !ui.memory(|m| m.is_popup_open(popup)) {
        return action;
    }
    configure_popup(ui, p);
    let mut anchor = more;
    anchor.rect.min.x = menu_rect.right() - 206.0;
    egui::popup_below_widget(
        ui,
        popup,
        &anchor,
        egui::PopupCloseBehavior::CloseOnClickOutside,
        |ui| {
            configure(ui);
            ui.set_width(188.0);
            ui.spacing_mut().item_spacing.y = 3.0;
            ui.spacing_mut().interact_size.y = TOUCH;
            if waiting {
                if button(ui, caption, 188.0, true, ready) {
                    action = Some(Action::OpenDevice(row.id.into()));
                }
            } else if device_button(ui, row, available, controlled).clicked() {
                action = Some(Action::OpenDevice(row.id.into()));
            }
            let mut item = |label: &str, enabled: bool, danger: bool| {
                let color = if danger {
                    if panel.r() < 128 {
                        Color32::from_rgb(255, 128, 128)
                    } else {
                        Color32::from_rgb(170, 29, 42)
                    }
                } else {
                    ink
                };
                ui.add_enabled(
                    enabled,
                    egui::Button::new(text(label, 16, false).color(color))
                        .min_size(egui::vec2(188.0, TOUCH))
                        .frame(false),
                )
                .clicked()
            };
            if manage && item(tr!("设备信息", "Device info"), s.online, false) {
                action = Some(Action::ManageDevice(row.id.into(), false));
            }
            let label = match s.update_status.get(row.id).map(String::as_str) {
                Some("queued") => tr!("已排队", "Queued"),
                Some("checking") => tr!("检查中", "Checking"),
                Some("updating") => tr!("更新中", "Updating"),
                Some("failed") => tr!("重试更新", "Retry update"),
                Some("updated") => tr!("已更新", "Updated"),
                Some("current") => tr!("已是最新", "Up to date"),
                _ => tr!("远程更新", "Remote update"),
            };
            if item(
                label,
                available && s.update_devices.iter().any(|id| id == row.id) && !update_locked(s, row.id),
                false,
            ) {
                action = Some(Action::UpdateDevice(row.id.into()));
            }
            if manage && item(tr!("删除设备", "Remove device"), s.online, true) {
                action = Some(Action::ManageDevice(row.id.into(), true));
            }
        },
    );
    if action.is_some() {
        ui.memory_mut(|m| m.close_popup());
    }
    action
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_row_fills_the_card_without_cropping_and_disables_offline_devices() {
        let ctx = egui::Context::default();
        theme::load_fonts(&ctx);
        ctx.enable_accesskit();
        let mut agent = Agent::isolated();
        agent.state.online = true;
        agent.state.signed_in = true;
        agent.state.github_id = 42;
        agent.state.account = "owner".into();
        agent.state.desktop_previews.insert(
            "desk".into(),
            std::sync::Arc::new(crate::hub::TestDevicePreview {
                revision: "fixture".into(),
                image: egui::ColorImage::new([320, 160], Color32::BLUE),
                texture: Default::default(),
            }),
        );
        let device = Device {
            id: "desk".into(),
            name: "Desk".into(),
            host_epoch: None,
            can_host: true,
            account: "owner".into(),
            version: "1.9.8".into(),
            protocol: rcremote::quic::VERSION,
        };
        let draw = |offline: bool| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(440.0, 220.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ctx, |ui| {
                            let row = ListedDevice {
                                id: &device.id,
                                name: &device.name,
                                device: (!offline).then_some(&device),
                                waiting_for_login: false,
                                offline,
                                session: DeviceSession::Idle,
                            };
                            assert!(device_row(ui, &row, &agent.state).is_none());
                        });
                },
            )
        };
        let online = draw(false);
        let border = online
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Rect(rect) if rect.stroke.color == theme::color(theme::palette().rule) => {
                    Some(rect)
                }
                _ => None,
            })
            .unwrap();
        let preview = online
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Rect(rect) if rect.brush.is_some() => Some(rect),
                _ => None,
            })
            .unwrap();
        assert!((preview.rect.left() - border.rect.left()).abs() <= 3.0);
        assert!((preview.rect.right() - (border.rect.right() - 0.5)).abs() <= 3.0);
        assert!(preview.corner_radius.ne > 0 && preview.corner_radius.nw > 0);
        let offline = draw(true);
        for output in [&online, &offline] {
            assert!(!output.shapes.iter().any(|shape| matches!(&shape.shape,
                egui::Shape::Text(t) if t.galley.text().contains("1.9.8") || t.galley.text().contains("@owner"))));
            assert!(output
                .platform_output
                .accesskit_update
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .any(|(_, node)| node.label() == Some("更多操作")));
        }
        let image_index = offline
            .shapes
            .iter()
            .position(|shape| {
                matches!(&shape.shape,
                    egui::Shape::Rect(rect) if rect.brush.is_some()
                )
            })
            .expect("the last received wallpaper should stay on the offline card");
        assert!(offline.shapes[image_index + 1..]
            .iter()
            .any(|shape| matches!(&shape.shape,
                egui::Shape::Rect(rect) if rect.fill == Color32::from_rgba_unmultiplied(84,84,84,145)
            )));
    }

    #[test]
    fn tile_menu_is_independent_of_connect_and_offline_tiles_still_open_info() {
        for offline in [false, true] {
            let ctx = egui::Context::default();
            theme::load_fonts(&ctx);
            let mut agent = Agent::isolated();
            agent.state.signed_in = true;
            agent.state.online = true;
            agent.state.github_id = 5;
            agent.state.account = "owner".into();
            let device = Device {
                id: "desk".into(),
                name: "Desk".into(),
                host_epoch: None,
                can_host: true,
                account: "owner".into(),
                version: "1.9.20".into(),
                protocol: rcremote::quic::VERSION,
            };
            let row = ListedDevice {
                id: "desk",
                name: "Desk",
                device: (!offline).then_some(&device),
                waiting_for_login: false,
                offline,
                session: DeviceSession::Idle,
            };
            let draw = |events| {
                let mut action = None;
                let out = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(440.0, 400.0),
                        )),
                        events,
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default()
                            .frame(egui::Frame::NONE)
                            .show(ctx, |ui| {
                                action = device_row(ui, &row, &agent.state);
                            });
                    },
                );
                (out, action)
            };
            let click = |pos| {
                let event = |pressed| egui::Event::PointerButton {
                    pos,
                    pressed,
                    button: egui::PointerButton::Primary,
                    modifiers: Default::default(),
                };
                draw(vec![egui::Event::PointerMoved(pos), event(true)]);
                draw(vec![event(false)]).1
            };
            draw(vec![]);
            assert_eq!(
                matches!(click(egui::pos2(100.0, 100.0)), Some(Action::OpenDevice(_))),
                !offline
            );
            assert!(click(egui::pos2(410.0, 28.0)).is_none());
            draw(vec![]);
            let out = draw(vec![]).0;
            let info = out
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(t) if t.galley.text() == "设备信息" => {
                        Some(t.visual_bounding_rect().center())
                    }
                    _ => None,
                })
                .expect("info must be reachable");
            assert!(matches!(click(info), Some(Action::ManageDevice(id, false)) if id == "desk"));
        }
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
                    assert!(title.right() <= pane_right - TOUCH, "{name} at {width}");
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
