use super::{tr, Agent, Duration};
use crate::gui::admin_panel::material::{self, Action, DialogFocus};
use eframe::egui;
use rcremote::hub::DeviceDetails;
use std::sync::mpsc::{Receiver, TryRecvError};

pub(in crate::gui) struct Dialog {
    pub(in crate::gui) id: String,
    owner: u64,
    origin: String,
    details: Option<DeviceDetails>,
    pending: Option<Receiver<crate::hub::ManagementResult>>,
    confirm: bool,
    error: Option<String>,
    focus: DialogFocus,
}

impl Dialog {
    pub(in crate::gui) fn new(agent: &Agent, id: String, confirm: bool) -> Self {
        Self {
            pending: Some(agent.manage_device(id.clone(), false, false)),
            owner: agent.state.github_id,
            origin: agent.state.settings.url.clone(),
            id,
            details: None,
            confirm,
            error: None,
            focus: DialogFocus::default(),
        }
    }

    pub(in crate::gui) fn show(&mut self, ctx: &egui::Context, agent: &Agent) -> Option<bool> {
        let state = &agent.state;
        if !state.signed_in || state.github_id != self.owner || state.settings.url != self.origin {
            self.focus.restore(ctx);
            return Some(false);
        }
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok(Ok(None)) => {
                    self.focus.restore(ctx);
                    return Some(true);
                }
                Ok(Ok(Some(details))) => {
                    self.details = Some(details);
                    self.pending = None;
                }
                Err(TryRecvError::Empty) => ctx.request_repaint_after(Duration::from_millis(200)),
                result => {
                    self.error = Some(match result {
                        Ok(Err(e)) => e,
                        _ => tr!("请求中断，请重试。", "Request interrupted. Try again.").into(),
                    });
                    self.pending = None;
                }
            }
        }
        let initial_focus = self.focus.open(ctx);
        let busy = self.pending.is_some();
        let removing = busy && self.confirm && self.details.is_some();
        let modal = material::modal("manage-device".into()).show(ctx, |ui| {
            material::configure(ui);
            let width = material::modal_width(ctx, 520.0);
            ui.set_width(width);
            material::heading(
                ui,
                if self.confirm {
                    tr!("删除设备", "Remove device")
                } else {
                    tr!("设备信息", "Device info")
                },
                23.0,
            );
            ui.add_space(4.0);
            let reserved_height = if width < 264.0 { 180.0 } else { 140.0 };
            egui::ScrollArea::vertical()
                .id_salt((&self.id, self.confirm))
                .max_height((ctx.screen_rect().height() - reserved_height).clamp(36.0, 490.0))
                .show(ui, |ui| {
                    if let Some(error) = &self.error {
                        material::notice(ui, error, true);
                    } else if let Some(details) = &self.details {
                        device_details(ui, details, &state.account, self.confirm);
                    }
                    if busy {
                        ui.horizontal_wrapped(|ui| {
                            ui.spinner();
                            ui.label(if removing {
                                tr!("正在撤销授权…", "Revoking access…")
                            } else {
                                tr!("正在读取设备信息…", "Loading device details…")
                            });
                        });
                    } else if !state.online {
                        material::supporting(
                            ui,
                            tr!(
                                "组织服务离线，恢复连接后可继续操作。",
                                "Reconnect to the organization service to continue."
                            ),
                        );
                    }
                });
            ui.add_space(4.0);
            ui.separator();
            material::dialog_actions(ui, |ui| {
                if !busy {
                    if self.error.is_some() || !self.confirm {
                        let label = if self.error.is_some() {
                            tr!("重新读取", "Retry")
                        } else {
                            tr!("刷新", "Refresh")
                        };
                        if material::button(ui, label, Action::Text, state.online).clicked() {
                            self.pending = Some(agent.manage_device(self.id.clone(), false, false));
                            self.details = None;
                            self.error = None;
                        }
                    } else if let Some(details) = &self.details {
                        if material::button(
                            ui,
                            tr!("确认删除并退登", "Remove and sign out"),
                            Action::Danger,
                            state.online,
                        )
                        .clicked()
                        {
                            self.pending =
                                Some(agent.manage_device(self.id.clone(), details.online, true));
                        }
                    }
                }
                let dismiss_label = if self.confirm {
                    tr!("取消", "Cancel")
                } else {
                    tr!("关闭", "Close")
                };
                let dismiss = material::button(ui, dismiss_label, Action::Text, !removing);
                if initial_focus {
                    dismiss.request_focus();
                }
                dismiss.clicked()
            })
        });
        if !removing && (modal.inner || modal.should_close()) {
            self.focus.restore(ctx);
            return Some(false);
        }
        None
    }
}

fn device_details(ui: &mut egui::Ui, details: &DeviceDetails, account: &str, confirm: bool) {
    ui.horizontal_top(|ui| {
        material::monitor_icon(ui);
        ui.vertical(|ui| {
            let name = if details.name.is_empty() {
                &details.id
            } else {
                &details.name
            };
            material::heading(ui, name.as_str(), 19.0);
            material::supporting(
                ui,
                if details.online {
                    tr!("在线", "Online")
                } else {
                    tr!(
                        "离线，显示上次上报的配置",
                        "Offline, last reported configuration"
                    )
                },
            );
        });
    });
    ui.add_space(6.0);
    material::detail(ui, tr!("所属账号", "Account"), &format!("@{account}"));
    material::detail(ui, tr!("设备标识", "Device ID"), &details.id);
    if confirm {
        ui.add_space(10.0);
        material::heading(
            ui,
            tr!(
                "删除这台设备并强制退登？",
                "Remove this device and sign it out?"
            ),
            17.0,
        );
        ui.label(tr!(
            "将撤销授权并结束组织连接。新版客户端会退出对应的 RCRemote 账号，离线设备下次联网时生效。不会删除电脑上的文件。",
            "Revokes organization access and sessions. Updated clients sign out of the matching RCRemote account on their next sync. Local files stay intact."
        ));
        return;
    }
    if let Some(at) = details.last_seen {
        material::detail(ui, tr!("最近在线", "Last seen"), &age(at));
    }
    if !details.version.is_empty() {
        material::detail(ui, "RCRemote", &format!("v{}", details.version));
    }
    if let Some(version) = details.protocol {
        material::detail(ui, tr!("协议版本", "Protocol"), &version.to_string());
    }
    if let Some(enabled) = details.can_host {
        material::detail(
            ui,
            tr!("允许被控", "Hosting"),
            if enabled {
                tr!("是", "Yes")
            } else {
                tr!("否", "No")
            },
        );
    }
    ui.add_space(10.0);
    material::heading(ui, tr!("硬件", "Hardware"), 17.0);
    if let Some(hardware) = &details.hardware {
        let unknown = tr!("未上报", "Unavailable");
        for (label, value) in [
            (tr!("操作系统", "System"), &hardware.platform),
            ("CPU", &hardware.cpu),
            ("GPU", &hardware.gpu),
            (tr!("显示模式", "Display"), &hardware.display),
        ] {
            material::detail(ui, label, if value.is_empty() { unknown } else { value });
        }
        if hardware.memory_mib > 0 {
            material::detail(
                ui,
                tr!("内存", "RAM"),
                &format!("{:.1} GiB", hardware.memory_mib as f64 / 1024.0),
            );
        }
    } else {
        material::supporting(
            ui,
            tr!(
                "暂无硬件信息，请将设备更新到 v1.9.19 或更高版本后联网同步。",
                "Hardware details require an online sync from v1.9.19 or later."
            ),
        );
    }
}

fn age(at: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let minutes = now.saturating_sub(at) / 60;
    match minutes {
        0 => tr!("刚刚", "Just now").into(),
        1..=59 => format!("{minutes} {}", tr!("分钟前", "min ago")),
        60..=1439 => format!("{} {}", minutes / 60, tr!("小时前", "h ago")),
        _ => format!("{} {}", minutes / 1440, tr!("天前", "days ago")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_info_is_opaque_and_shows_account_and_version_without_deletion() {
        let ctx = egui::Context::default();
        super::super::theme::load_fonts(&ctx);
        let mut agent = Agent::isolated();
        agent.state.online = true;
        agent.state.signed_in = true;
        agent.state.github_id = 5;
        agent.state.account = "owner".into();
        let mut dialog = Dialog {
            id: "desk".into(),
            owner: 5,
            origin: agent.state.settings.url.clone(),
            pending: None,
            error: None,
            confirm: false,
            focus: DialogFocus::default(),
            details: Some(DeviceDetails {
                id: "desk".into(),
                name: "Office".into(),
                last_seen: None,
                online: true,
                version: "1.9.20".into(),
                protocol: Some(2),
                can_host: Some(true),
                hardware: None,
            }),
        };
        let mut draw = || {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(560.0, 400.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    assert!(dialog.show(ctx, &agent).is_none());
                },
            )
        };
        draw();
        draw();
        let out = draw();
        for label in ["设备信息", "Office", "@owner", "v1.9.20", "关闭", "刷新"] {
            assert!(out.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Text(t)
                if t.galley.text()==label && s.clip_rect.contains_rect(t.visual_bounding_rect()) && t.fallback_color.a()==255)), "{label}");
        }
        assert!(!out
            .shapes
            .iter()
            .any(|s| matches!(&s.shape, egui::Shape::Text(t) if t.galley.text().contains("删除"))));
    }
}
