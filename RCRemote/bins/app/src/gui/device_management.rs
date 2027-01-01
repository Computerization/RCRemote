use super::{button, text, tr, Agent, Duration};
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
        }
    }

    pub(in crate::gui) fn show(&mut self, ctx: &egui::Context, agent: &Agent) -> Option<bool> {
        let state = &agent.state;
        if !state.signed_in || state.github_id != self.owner || state.settings.url != self.origin {
            return Some(false);
        }
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok(Ok(None)) => return Some(true),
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
        let mut close = false;
        let mut refresh = false;
        let pal = super::theme::palette();
        let ink = super::theme::color(pal.ink);
        let area = egui::Modal::default_area("manage-device".into()).fade_in(false);
        let modal = egui::Modal::new("manage-device".into()).area(area)
            .frame(egui::Frame::popup(&ctx.style()).fill(super::theme::color(pal.panel)).inner_margin(20).corner_radius(16))
            .show(ctx, |ui| {
                super::configure(ui);
                ui.set_width((ctx.screen_rect().width() - 64.0).clamp(180.0, 536.0));
                ui.style_mut().override_font_id = Some(super::Face::Body.id(16));
                ui.horizontal(|ui| {
                    ui.label(text(if self.confirm { tr!("删除设备", "Remove device") } else { tr!("设备信息", "Device info") }, 20, true));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        close = button(ui, tr!("关闭", "Close"), 76.0, false, true);
                    });
                });
                ui.separator();
                egui::ScrollArea::vertical().id_salt((&self.id, self.confirm)).auto_shrink([false, false]).max_height((ctx.screen_rect().height() - 136.0).clamp(96.0, if self.confirm { 340.0 } else { 510.0 })).show(ui, |ui| {
                    if let Some(error) = &self.error {
                        ui.label(error);
                        refresh = button(ui, tr!("重新读取", "Retry"), 100.0, false, state.online);
                    } else if self.pending.is_some() {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(if self.confirm && self.details.is_some() { tr!("正在撤销授权…", "Revoking access…") } else { tr!("正在读取配置…", "Loading device details…") });
                        });
                    } else if let Some(d) = &self.details {
                        ui.label(text(&d.name, 19, true));
                        ui.label(if d.online { tr!("在线", "Online") } else { tr!("离线，显示上次上报的配置", "Offline, last reported configuration") });
                        ui.add_space(6.0);
                        let mut field = |name: &str, value: &str| {
                            ui.horizontal_top(|ui| {
                                ui.allocate_ui(egui::vec2(98.0, 18.0), |ui| { ui.label(text(name,16,true).color(ink)); });
                                ui.add(egui::Label::new(text(value,16,false).color(ink)).wrap().selectable(true));
                            });
                        };
                        field(tr!("所属账号", "Account"), &format!("@{}", state.account));
                        field(tr!("设备标识", "Device ID"), &d.id);
                        if !self.confirm {
                            if let Some(at) = d.last_seen { field(tr!("最近在线", "Last seen"), &age(at)); }
                            if !d.version.is_empty() { field("RCRemote", &format!("v{}", d.version)); }
                            if let Some(protocol) = d.protocol { field(tr!("协议版本", "Protocol"), &protocol.to_string()); }
                            if let Some(enabled) = d.can_host {
                                field(tr!("允许被控", "Hosting"), if enabled { tr!("是", "Yes") } else { tr!("否", "No") });
                            }
                            if let Some(h) = &d.hardware {
                                let unknown = tr!("未上报", "Unavailable");
                                for (key, value) in [(tr!("操作系统", "System"), &h.platform), ("CPU", &h.cpu),
                                    ("GPU", &h.gpu), (tr!("显示模式", "Display"), &h.display)] {
                                    field(key, if value.is_empty() { unknown } else { value });
                                }
                                if h.memory_mib > 0 { field(tr!("内存", "RAM"), &format!("{:.1} GiB", h.memory_mib as f64 / 1024.0)); }
                            } else {
                                ui.label(tr!("暂无硬件信息，请将设备更新到 v1.9.19 或更高版本后联网同步。", "Hardware details require an online sync from v1.9.19 or later."));
                            }
                        }
                        ui.add_space(8.0);
                        ui.separator();
                        if self.confirm {
                            ui.label(text(tr!("删除这台设备并强制退登？", "Remove this device and sign it out?"), 16, true));
                            ui.label(tr!("将撤销授权并结束组织连接。新版客户端会退出对应的 RCRemote 账号，离线设备下次联网时生效。不会删除电脑上的文件。", "Revokes organization access and sessions. Updated clients sign out of the matching RCRemote account on their next sync. Local files stay intact."));
                        }
                        ui.horizontal_wrapped(|ui| {
                            if self.confirm {
                                close |= button(ui, tr!("取消", "Cancel"), 88.0, false, true);
                            } else {
                                refresh = button(ui, tr!("刷新", "Refresh"), 88.0, false, state.online);
                                return;
                            }
                            let label = tr!("确认删除并退登", "Remove and sign out");
                            let danger = egui::Button::new(egui::RichText::new(label).color(egui::Color32::WHITE))
                                .fill(egui::Color32::from_rgb(177, 43, 53)).min_size(egui::vec2(136.0, 36.0)).corner_radius(8);
                            if ui.add_enabled(state.online, danger).clicked() {
                                self.pending = Some(agent.manage_device(self.id.clone(), d.online, true));
                            }
                        });
                    }
                });
            });
        if refresh {
            *self = Self::new(agent, self.id.clone(), self.confirm);
        }
        (close || modal.should_close()).then_some(false)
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
        for label in ["设备信息", "Office", "@owner", "v1.9.20"] {
            assert!(out.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Text(t)
                if t.galley.text()==label && s.clip_rect.contains_rect(t.visual_bounding_rect()) && t.fallback_color.a()==255)), "{label}");
        }
        assert!(!out
            .shapes
            .iter()
            .any(|s| matches!(&s.shape, egui::Shape::Text(t) if t.galley.text().contains("删除"))));
    }
}
