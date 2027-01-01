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
    pub(in crate::gui) fn new(agent: &Agent, id: String) -> Self {
        Self {
            pending: Some(agent.manage_device(id.clone(), false, false)),
            owner: agent.state.github_id,
            origin: agent.state.settings.url.clone(),
            id, details: None, confirm: false, error: None,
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
                Ok(Ok(Some(details))) => { self.details = Some(details); self.pending = None; }
                Err(TryRecvError::Empty) => ctx.request_repaint_after(Duration::from_millis(200)),
                result => {
                    self.error = Some(match result {
                        Ok(Err(e)) => e,
                        _ => tr!("请求中断，请重试。", "Request interrupted. Try again.").into(),
                    });
                    self.pending = None;
                    self.confirm = false;
                }
            }
        }
        let mut close = false;
        let mut refresh = false;
        let modal = egui::Modal::new("manage-device".into())
            .frame(egui::Frame::popup(&ctx.style()).inner_margin(20).corner_radius(16))
            .show(ctx, |ui| {
                ui.set_width((ctx.screen_rect().width() - 64.0).clamp(180.0, 424.0));
                ui.horizontal(|ui| {
                    ui.label(text(tr!("设备管理", "Manage device"), 20, true));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        close = ui.button(tr!("关闭", "Close")).clicked();
                    });
                });
                ui.separator();
                egui::ScrollArea::vertical().max_height((ctx.screen_rect().height() - 130.0).max(100.0)).show(ui, |ui| {
                    if let Some(error) = &self.error {
                        ui.label(error);
                        refresh = button(ui, tr!("重新读取", "Retry"), 100.0, false, state.online);
                    } else if self.pending.is_some() {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(if self.confirm { tr!("正在撤销授权…", "Revoking access…") } else { tr!("正在读取配置…", "Loading device details…") });
                        });
                    } else if let Some(d) = &self.details {
                        ui.label(text(&d.name, 19, true));
                        ui.label(if d.online { tr!("在线", "Online") } else { tr!("离线 · 上次上报的配置", "Offline · last reported configuration") });
                        ui.add_space(6.0);
                        let mut field = |name: &str, value: &str| {
                            ui.horizontal_top(|ui| {
                                ui.allocate_ui(egui::vec2(98.0, 18.0), |ui| { ui.weak(name); });
                                ui.add(egui::Label::new(value).wrap().selectable(true));
                            });
                        };
                        field(tr!("设备标识", "Device ID"), &d.id);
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
                            ui.weak(tr!("暂无硬件信息。请将该设备更新到 v1.9.19 后联网同步。", "Hardware details require an online sync from v1.9.19 or later."));
                        }
                        ui.add_space(8.0);
                        ui.separator();
                        if self.confirm {
                            ui.label(text(tr!("删除这台设备并强制退登？", "Remove this device and sign it out?"), 16, true));
                            ui.label(tr!("将撤销授权并结束组织连接。新版客户端会退出对应的 RCRemote 账号，离线设备下次联网时生效。不会删除电脑上的文件。", "Revokes organization access and sessions. Updated clients sign out of the matching RCRemote account on their next sync. Local files stay intact."));
                        }
                        ui.horizontal_wrapped(|ui| {
                            if self.confirm {
                                if button(ui, tr!("取消", "Cancel"), 88.0, false, true) { self.confirm = false; }
                            } else {
                                refresh = button(ui, tr!("刷新", "Refresh"), 88.0, false, state.online);
                            }
                            let label = if self.confirm { tr!("确认删除并退登", "Remove and sign out") } else { tr!("删除设备", "Remove device") };
                            let danger = egui::Button::new(egui::RichText::new(label).color(egui::Color32::WHITE))
                                .fill(egui::Color32::from_rgb(177, 43, 53)).min_size(egui::vec2(136.0, 36.0)).corner_radius(8);
                            if ui.add_enabled(state.online, danger).clicked() {
                                if self.confirm {
                                    self.pending = Some(agent.manage_device(self.id.clone(), d.online, true));
                                } else { self.confirm = true; }
                            }
                        });
                    }
                });
            });
        if refresh { *self = Self::new(agent, self.id.clone()); }
        (close || modal.should_close()).then_some(false)
    }
}

fn age(at: u64) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
    let minutes = now.saturating_sub(at) / 60;
    match minutes {
        0 => tr!("刚刚", "Just now").into(),
        1..=59 => format!("{minutes} {}", tr!("分钟前", "min ago")),
        60..=1439 => format!("{} {}", minutes / 60, tr!("小时前", "h ago")),
        _ => format!("{} {}", minutes / 1440, tr!("天前", "days ago")),
    }
}
