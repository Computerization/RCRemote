use super::*;
use crate::gui::state::{PublicStatus, SettingsPlatform};
use organization::Action as Org;

fn device_service_status(ui: &mut Ui, state: &crate::hub::State) {
    let connection = if state.online {
        "组织服务在线"
    } else {
        "正在重新连接组织服务"
    };
    if ui.ctx().screen_rect().width() < SIDEBAR_BREAKPOINT {
        match state.status.as_str() {
            "" | "已接入组织服务" | "组织服务在线" => notice(ui, connection),
            message @ ("正在连接组织服务" | "组织服务暂不可达，正在重试") => {
                notice(ui, if state.online { connection } else { message });
            }
            detail => notice(ui, &format!("{connection} · {detail}")),
        }
    } else {
        notice(ui, connection);
        notice(ui, &state.status);
    }
}

fn device_button(
    ui: &mut Ui,
    row: &organization::ListedDevice<'_>,
    can_connect: bool,
) -> egui::Response {
    let open = row.session.can_focus();
    let enabled = open || (row.session == organization::DeviceSession::Idle && can_connect);
    let response = button(ui, if open { "打开会话" } else { "连接" }, enabled, false);
    response.ctx.accesskit_node_builder(response.id, |node| {
        node.set_label(if open {
            format!("打开{}的会话", row.name)
        } else {
            format!("连接{}", row.name)
        });
    });
    response
}

impl Controller {
    pub(super) fn apple_devices(&mut self, ui: &mut Ui) {
        if !self.organization.state.signed_in {
            group(ui, "组织设备", |ui| {
                ui.label("接入组织服务后，可以在这里连接同一 GitHub 账号下的设备。");
                self.apple_button(ui, "接入组织服务", Action::Organization, true, true);
            });
            return;
        }
        let state = &self.organization.state;
        device_service_status(ui, state);
        if let Some(id) = Self::device_list(ui, state, &self.sessions) {
            self.organization_action(ui.ctx(), Org::OpenDevice(id));
        }
    }

    fn device_list(
        ui: &mut Ui,
        state: &crate::hub::State,
        sessions: &std::collections::BTreeMap<Target, crate::gui::session::Session>,
    ) -> Option<String> {
        let devices = super::super::listed_devices(&state.devices, sessions);
        let mut open = None;
        group(ui, "设备列表", |ui| {
            if devices.is_empty() {
                ui.label(if state.online {
                    "暂无其他在线设备"
                } else {
                    "等待组织服务同步设备"
                });
            }
            for (index, row) in devices.iter().enumerate() {
                ui.push_id(row.id, |ui| {
                    if index > 0 {
                        ui.separator();
                    }
                    let session = row.session;
                    let (availability, can_connect) = row.availability(state.online);
                    let detail = row.details(session.status().unwrap_or(availability));
                    ui.horizontal(|ui| {
                        let width = (ui.available_width() - 120.0).max(TOUCH);
                        ui.allocate_ui_with_layout(
                            vec2(width, TOUCH),
                            egui::Layout::top_down(Align::LEFT),
                            |ui| {
                                ui.set_width(width);
                                let name = egui::Label::new(RichText::new(row.name).strong());
                                if ui.ctx().screen_rect().width() < SIDEBAR_BREAKPOINT {
                                    ui.add(name.truncate()).on_hover_text(row.name);
                                } else {
                                    ui.add(name.wrap());
                                }
                                ui.label(detail);
                            },
                        );
                        if device_button(ui, row, can_connect).clicked() {
                            open = Some(row.id.to_owned());
                        }
                    });
                });
            }
        });
        open
    }

    pub(super) fn apple_connect(&mut self, ui: &mut Ui) {
        widgets::card(ui, |ui| {
            let field = self.apple_editor(ui, FIELD_CODE, "设备连接码", "输入或粘贴连接码");
            let pending = self.snapshot.connecting;
            ui.horizontal_wrapped(|ui| {
                if pending {
                    self.apple_button(ui, "取消连接", Action::CancelConnect, true, true);
                } else {
                    self.apple_button(
                        ui,
                        "建立连接",
                        Action::Connect,
                        !self.fields[FIELD_CODE].trim().is_empty(),
                        true,
                    );
                    if button(ui, "粘贴", true, false).clicked() {
                        field.request_focus();
                        // RequestPaste may arrive in a later frame. The button
                        // replaces the code; ordinary keyboard paste still inserts.
                        if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), field.id) {
                            use egui::text::{CCursor, CCursorRange};
                            let end = self.fields[FIELD_CODE].chars().count();
                            state.cursor.set_char_range(Some(CCursorRange::two(
                                CCursor::new(0),
                                CCursor::new(end),
                            )));
                            egui::TextEdit::store_state(ui.ctx(), field.id, state);
                        }
                        self.run(ui.ctx(), Action::PasteCode, None);
                    }
                }
            });
            let code = self.fields[FIELD_CODE].trim();
            if code.starts_with(rcremote::hub::JOIN_PREFIX) {
                notice(ui, "组织接入码");
            } else if rcremote::relay::is_invitation(code) {
                notice(ui, "中继接入码");
            }
            for line in &self.snapshot.preview {
                notice(ui, line);
            }
        });
    }

    pub(super) fn apple_local(&mut self, ui: &mut Ui) {
        let host = self.snapshot.settings_platform == SettingsPlatform::Windows;
        group(ui, "远程访问", |ui| {
            ui.label(&self.snapshot.host_status);
            if let Some(controller) = &self.snapshot.controller {
                notice(ui, controller);
            }
            if let Some(message) = self.snapshot.host_notice {
                notice(ui, message);
            }
            if host {
                if let Some(addr) = self.snapshot.host_address {
                    ui.label(format!("局域网 · UDP {addr}"));
                }
                ui.horizontal_wrapped(|ui| {
                    if self.snapshot.organization_home {
                        let ready = !self.snapshot.host_code.is_empty()
                            || matches!(self.snapshot.public_status, PublicStatus::Open)
                            || self
                                .snapshot
                                .relay_registration
                                .as_ref()
                                .is_some_and(|r| r.code.is_some());
                        if button(ui, "复制本机连接码", ready, true).clicked() {
                            self.organization_action(ui.ctx(), Org::CopyHost);
                        }
                    }
                    self.apple_button(
                        ui,
                        "复制局域网连接码",
                        Action::Copy,
                        !self.snapshot.host_code.is_empty(),
                        !self.snapshot.organization_home,
                    );
                });
            }
        });
        if host {
            group(ui, "公网直连", |ui| {
                match &self.snapshot.public_status {
                    PublicStatus::Open => {
                        if let Some(address) = self.snapshot.public_address {
                            ui.label(format!("已开启 · {address}"));
                        } else {
                            ui.label("已开启");
                        }
                        ui.horizontal_wrapped(|ui| {
                            self.apple_button(
                                ui,
                                "复制公网连接码",
                                Action::CopyPublicCode,
                                true,
                                false,
                            );
                            self.apple_button(ui, "关闭公网直连", Action::PublicRoute, true, false);
                        });
                    }
                    PublicStatus::Working => {
                        notice(ui, "正在请求路由器开放端口");
                    }
                    state => {
                        if let PublicStatus::Unavailable(reason) = state {
                            notice(ui, reason);
                        }
                        self.apple_button(ui, "开启公网直连", Action::PublicRoute, true, false);
                    }
                }
            });
            group(ui, "中继服务", |ui| {
                let label = match &self.snapshot.relay_registration {
                    Some(r) if r.code.is_some() => "已接入中继",
                    Some(_) => "正在接入中继",
                    None => "未接入中继",
                };
                ui.label(label);
                ui.horizontal_wrapped(|ui| {
                    self.apple_button(ui, "管理中继接入", Action::RelayHostPage, true, false);
                    self.apple_button(ui, "管理中继节点", Action::RelayNodePage, true, false);
                });
            });
        } else {
            group(ui, "中继服务", |ui| {
                self.apple_button(ui, "中继接入说明", Action::RelayHostPage, true, false);
            });
        }
        group(ui, "文件目录", |ui| {
            ui.horizontal_wrapped(|ui| {
                for (label, directory) in [
                    ("打开接收目录", crate::paths::received_dir()),
                    ("打开共享目录", crate::paths::shared_dir()),
                ] {
                    if button(ui, label, true, false).clicked() {
                        if let Err(error) = crate::gui::open_folder(&directory) {
                            self.status = format!("无法打开目录 / {error}");
                        }
                    }
                }
            });
        });
    }

    pub(super) fn apple_relay(&mut self, ui: &mut Ui) {
        let host = self.snapshot.settings_platform == SettingsPlatform::Windows;
        if !host {
            if self.page == Page::RelayHost {
                notice(
                    ui,
                    "在「连接」页输入被控设备的中继连接码，即可通过中继访问。",
                );
                if button(ui, "前往连接", true, true).clicked() {
                    self.apple_navigation.home = Some(Home::Connect);
                    self.set_page(Page::Home);
                }
            } else {
                notice(
                    ui,
                    "此客户端仅支持主控。可在服务器上运行独立中继服务 rcrrelay。",
                );
            }
            return;
        }
        if self.page == Page::RelayNode {
            group(ui, "节点配置", |ui| {
                self.apple_editor(ui, FIELD_NODE_PORT, "监听端口", "UDP 端口");
                self.apple_editor(ui, FIELD_NODE_ADDRESS, "公网地址和端口", "域名或 IP:端口")
                    .on_hover_text(
                        "填写客户端能够访问的 UDP 地址，并在服务器或路由器上开放相应端口。",
                    );
                let running = self.snapshot.relay_node_running;
                ui.horizontal_wrapped(|ui| {
                    if running {
                        self.apple_button(
                            ui,
                            "复制节点接入信息",
                            Action::CopyInvitation,
                            true,
                            true,
                        );
                    }
                    self.apple_button(
                        ui,
                        if running {
                            "停止节点"
                        } else {
                            "启动节点"
                        },
                        Action::NodeToggle,
                        true,
                        !running,
                    );
                });
                notice(ui, &self.snapshot.relay_node_status);
                if running {
                    ui.label(format!(
                        "本机中继 v{} · 协议 {}",
                        rcremote::VERSION_STR,
                        rcremote::quic::relay::VERSION
                    ));
                }
            });
        } else {
            group(ui, "独立中继", |ui| {
                self.apple_editor(ui, FIELD_INVITATION, "节点接入信息", "粘贴节点接入码")
                    .on_hover_text("粘贴节点提供的完整接入信息。上线后，可复制中继连接码。");
                if let Some(r) = &self.snapshot.relay_registration {
                    let ready = r.code.is_some();
                    let copy = match r.copy_result {
                        Some(true) => "已复制",
                        Some(false) => "复制失败 · 重试",
                        None => "复制中继连接码",
                    };
                    ui.horizontal_wrapped(|ui| {
                        self.apple_button(ui, copy, Action::CopyRelayCode, ready, true);
                        self.apple_button(
                            ui,
                            "更换中继连接码",
                            Action::RenewRelayCode,
                            ready,
                            false,
                        );
                        self.apple_button(ui, "解除接入", Action::RegistrationToggle, true, false);
                    });
                } else {
                    self.apple_button(ui, "接入中继", Action::RegistrationToggle, true, true);
                }
                notice(ui, &self.snapshot.relay_registration_status);
                notice(ui, &self.snapshot.relay_registration_notice);
                if let Some(line) = &self.snapshot.relay_node_line {
                    notice(ui, line);
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_device_lists_open_an_existing_window_when_its_directory_entry_disappears() {
        use crate::gui::{session, state::Snapshot};
        use rcremote::proto::{Frame, MsgType};
        use std::time::{Duration, Instant};

        let (mut session, mut peer, _relay) = session::tests::live_relay_session();
        peer.send(&Frame::new(MsgType::Disconnect, 0, Vec::new()))
            .unwrap();
        let ctx = Context::default();
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.connected() {
            session.poll(&ctx);
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(session.opened() && session.retry());
        let sessions =
            std::collections::BTreeMap::from([(Target::Organization("desk".into()), session)]);
        let hub = crate::hub::Agent::isolated();
        assert!(hub.state.devices.is_empty());
        let rows = super::super::super::listed_devices(&hub.state.devices, &sessions);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].session, organization::DeviceSession::Recovering);

        for apple in [true, false] {
            let ctx = Context::default();
            theme::load_fonts(&ctx);
            ctx.enable_accesskit();
            let mut action = None;
            let mut draw = |events| {
                let input = egui::RawInput {
                    events,
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        vec2(980.0, 610.0),
                    )),
                    ..Default::default()
                };
                ctx.run(input, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        if apple {
                            action = Controller::device_list(ui, &hub.state, &sessions);
                        } else if let Some(Org::OpenDevice(id)) = organization::dashboard(
                            ui,
                            &Snapshot::default(),
                            &hub.state,
                            &mut String::new(),
                            &rows,
                        ) {
                            action = Some(id);
                        }
                    });
                })
            };
            draw(vec![]);
            let output = draw(vec![]);
            let label = if apple {
                "打开pc的会话"
            } else {
                "打开会话"
            };
            let tree = output.platform_output.accesskit_update.unwrap();
            let (_, button) = tree
                .nodes
                .iter()
                .find(|(_, n)| n.label() == Some(label))
                .expect(label);
            assert!(!button.is_disabled());
            let bounds = button.bounds().unwrap();
            let pos = egui::pos2(
                (bounds.x0 + bounds.x1) as f32 / 2.,
                (bounds.y0 + bounds.y1) as f32 / 2.,
            );
            for pressed in [true, false] {
                draw(vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ]);
            }
            assert_eq!(action.as_deref(), Some("desk"));
        }
    }

    #[test]
    fn device_buttons_name_the_target_and_keep_recovering_windows_actionable() {
        use organization::{DeviceSession, ListedDevice};
        let ctx = Context::default();
        ctx.enable_accesskit();
        let output = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                for (name, session, available) in [
                    ("书房", DeviceSession::Idle, true),
                    ("会议室", DeviceSession::Connecting, true),
                    ("办公室", DeviceSession::Connected, true),
                    ("实验室", DeviceSession::Recovering, false),
                ] {
                    let row = ListedDevice {
                        id: name,
                        name,
                        device: None,
                        session,
                    };
                    device_button(ui, &row, available);
                }
            });
        });
        let tree = output.platform_output.accesskit_update.unwrap();
        for (label, enabled) in [
            ("连接书房", true),
            ("连接会议室", false),
            ("打开办公室的会话", true),
            ("打开实验室的会话", true),
        ] {
            let (_, button) = tree
                .nodes
                .iter()
                .find(|(_, n)| {
                    n.role() == egui::accesskit::Role::Button && n.label() == Some(label)
                })
                .expect(label);
            assert_eq!(!button.is_disabled(), enabled, "{label}");
        }
    }
}
