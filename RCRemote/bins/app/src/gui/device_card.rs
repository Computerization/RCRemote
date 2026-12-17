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

pub(in crate::gui) fn control_banner(ui: &mut Ui, snapshot: &Snapshot) {
    let Some(peer) = &snapshot.controller else {
        return;
    };
    let p = theme::palette();
    let ink = theme::color(p.on_accent);
    egui::Frame::NONE
        .corner_radius(12)
        .inner_margin(12)
        .fill(theme::color(p.accent))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(egui::Vec2::splat(16.0), egui::Sense::hover());
                ui.painter()
                    .circle_stroke(r.center(), 7.0, egui::Stroke::new(1.5_f32, ink));
                ui.painter().circle_filled(r.center(), 3.5, ink);
                ui.label(text(tr!("正在被控制", "Under remote control"), 17, true).color(ink));
            });
            ui.add(egui::Label::new(text(peer, 14, false).color(ink)).truncate())
                .on_hover_text(peer);
        });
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

fn device_heading(ui: &mut Ui, name: &str, available: bool) {
    let p = theme::palette();
    ui.horizontal(|ui| {
        let icon_width = 32.0;
        let gap = 6.0;
        let width = ui.available_width();
        if width - icon_width - gap > 300.0 {
            // Set the trailing inset before placing widgets so the cursor stays after the icon.
            ui.set_max_width(width - 48.0);
        }
        ui.spacing_mut().item_spacing.x = gap;
        // The online dot and its stroke extend beyond the monitor outline.
        let (slot, _) = ui.allocate_exact_size(egui::vec2(icon_width, 24.0), egui::Sense::hover());
        let r = egui::Rect::from_min_size(slot.min, egui::vec2(26.0, 24.0));
        let pen = egui::Stroke::new(1.6_f32, theme::color(p.ink));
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
        ui.add(egui::Label::new(text(name, 17, true)).truncate())
            .on_hover_text(name);
    });
}

pub(in crate::gui) fn device_row(ui: &mut Ui, row: &ListedDevice<'_>, s: &State) -> Option<Action> {
    let (availability, available) = row.availability(s.online);
    let controlled = s.controlled_devices.iter().any(|id| id == row.id);
    let p = theme::palette();
    let mut action = None;
    egui::Frame::NONE
        .corner_radius(if apple() { 16 } else { 10 })
        .inner_margin(12)
        .stroke(egui::Stroke::new(1.0_f32, theme::color(p.rule)))
        .fill(theme::color(p.panel))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            device_heading(ui, row.name, available);
            let detail = row.details(availability);
            let line = row
                .device
                .filter(|_| ui.available_width() < 300.0)
                .map_or_else(
                    || detail.clone(),
                    |d| format!("{availability} · v{}", d.version),
                );
            ui.add(egui::Label::new(text(line, 15, false)).truncate())
                .on_hover_text(detail);
            if let Some(status) = row
                .session
                .status()
                .filter(|_| row.session != DeviceSession::Connected)
            {
                ui.label(text(status, 14, true));
            }
            ui.horizontal_wrapped(|ui| {
                #[cfg(windows)]
                if row.waiting_for_login && row.device.is_none() && s.online && s.signed_in
                    && !controlled && row.session == DeviceSession::Idle
                {
                    if button(ui, tr!("Windows 远程登录", "Windows sign-in"), 168.0, true, true) {
                        action = Some(Action::WindowsLogin(row.id.into()));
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
                    if button(
                        ui,
                        label,
                        118.0,
                        false,
                        s.online && !update_locked(s, row.id),
                    ) {
                        action = Some(Action::UpdateDevice(row.id.into()));
                    }
                }
            });
        });
    action
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_row_keeps_painted_name_clear_of_online_monitor_and_pane_edge() {
        for (short, long) in [
            ("Desk", "Living room workstation".repeat(8)),
            ("电脑", "客厅远程工作站".repeat(16)),
        ] {
            for (width, trailing_inset) in [(164.0, 0.0), (280.0, 0.0), (560.0, 48.0)] {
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
                    assert!(title.right() <= pane_right - 13.0 - trailing_inset, "{name} at {width}");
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
