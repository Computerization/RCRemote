use super::app::{Backend, FIELD_CODE};
use super::layout::Action;
use super::state::{RelayRegistration, Snapshot, UpdateStatus, HOST_KIND_LISTEN};
use crate::macos_host::{self, CaptureSize, Host, Permission};
use crate::tr;
use eframe::egui::{self, Context};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Route {
    #[default]
    Lan,
    Relay,
}

struct Sharing {
    route: Route,
    host: Host,
    stopping: bool,
}

#[derive(Default)]
pub(super) struct MacBackend {
    open: bool,
    route: Route,
    relay_address: String,
    capture_size: CaptureSize,
    sharing: Option<Sharing>,
    error: Option<String>,
    permission: Option<Permission>,
}

impl MacBackend {
    fn start(&mut self) {
        self.error = None;
        self.permission = macos_host::permissions(true).err();
        if self.permission.is_some() {
            return;
        }
        let host = match self.route {
            Route::Lan => Host::lan(self.capture_size),
            Route::Relay => Host::relay(self.relay_address.trim(), self.capture_size),
        };
        match host {
            Ok(host) => {
                self.sharing = Some(Sharing {
                    route: self.route,
                    host,
                    stopping: false,
                })
            }
            Err(error) => self.error = Some(error),
        }
    }

    fn label(&self) -> &'static str {
        let Some(sharing) = &self.sharing else {
            return tr!("共享未开启", "Sharing is off");
        };
        let status = sharing.host.status();
        if sharing.stopping {
            tr!("正在停止共享", "Stopping sharing…")
        } else if status.connected {
            tr!("远程主控已连接", "Remote controller connected")
        } else if status.code.is_some() {
            tr!("等待远程主控连接", "Waiting for a controller")
        } else {
            tr!("正在接入中继", "Connecting to relay…")
        }
    }
}

impl Backend for MacBackend {
    fn snapshot(&mut self, out: &mut Snapshot) {
        out.macos_host = true;
        if let Some(sharing) = &self.sharing {
            let status = sharing.host.status();
            if status.stopped {
                if !sharing.stopping {
                    self.error = status.error;
                }
                self.sharing = None;
            } else if !sharing.stopping {
                match sharing.route {
                    Route::Lan => {
                        out.host_kind = HOST_KIND_LISTEN;
                        out.host_address = status.address;
                        out.host_code = status.code.unwrap_or_default();
                    }
                    Route::Relay => {
                        out.relay_registration = Some(RelayRegistration {
                            target: status
                                .code
                                .as_deref()
                                .and_then(|code| code.rsplit_once('/'))
                                .map_or_else(String::new, |(target, _)| target.to_owned()),
                            code: status.code,
                            copy_result: None,
                        });
                    }
                }
            }
        }
        out.host_status = self.label().into();
        out.update_status = UpdateStatus::Unsupported;
    }

    fn action(&mut self, _: &Context, action: Action, _: u8, _: &mut [String; 4]) -> bool {
        match action {
            Action::MacHost | Action::RelayHostPage => {
                if self.sharing.is_none() {
                    self.route = if action == Action::MacHost {
                        Route::Lan
                    } else {
                        Route::Relay
                    };
                }
                self.open = true;
                true
            }
            _ => false,
        }
    }

    fn seed_fields(&mut self, _: &mut [String; 4]) {}
    fn field_changed(&mut self, _: usize, _: &str, _: &Context) {}
    fn field_read_only(&self, index: usize) -> bool {
        index != FIELD_CODE
    }
    fn pick_files(&mut self) -> Vec<std::path::PathBuf> {
        Vec::new()
    }

    fn handle_window(&mut self, ctx: &Context) -> bool {
        if !self.open {
            return false;
        }
        let mut open = self.open;
        egui::Window::new(tr!("共享这台 Mac", "Share This Mac"))
            .id(egui::Id::new("macos-host"))
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .resizable(false)
            .collapsible(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.set_width(390.0);
                ui.label(tr!(
                    "使用连接码查看主显示器并操作这台 Mac 的键盘和鼠标。",
                    "Use a connection code to view the primary display and control this Mac’s keyboard and mouse.",
                ));
                ui.label(self.label());
                if let Some(error) = &self.error { ui.label(error); }
                if let Some(permission) = self.permission {
                    ui.label(permission.message());
                    if permission != Permission::SystemVersion
                        && ui.button(tr!("打开系统设置", "Open System Settings")).clicked()
                    {
                        macos_host::privacy_settings(permission);
                    }
                }
                if let Some(sharing) = &mut self.sharing {
                    let status = sharing.host.status();
                    if let Some(addr) = status.address {
                        ui.label(format!("UDP {addr}"));
                    }
                    ui.horizontal(|ui| {
                        if !sharing.stopping {
                            if let Some(code) = status.code {
                                if ui.button(tr!("复制连接码", "Copy Connection Code")).clicked() {
                                    ctx.copy_text(code);
                                }
                            }
                            if ui.button(tr!("停止共享", "Stop Sharing")).clicked() {
                                sharing.stopping = true;
                                sharing.host.stop();
                            }
                        }
                    });
                } else {
                    ui.horizontal(|ui| {
                        ui.selectable_value(&mut self.route, Route::Lan, tr!("局域网", "LAN"));
                        ui.selectable_value(&mut self.route, Route::Relay, tr!("自建中继", "Self-Hosted Relay"));
                    });
                    if self.route == Route::Relay {
                        ui.add(egui::TextEdit::singleline(&mut self.relay_address)
                            .password(true)
                            .hint_text(tr!("中继地址:端口或节点接入码", "Relay host:port or node join code")));
                    }
                    ui.horizontal(|ui| {
                        ui.label(tr!("画面长边上限", "Max long edge"));
                        for size in [CaptureSize::Compact, CaptureSize::Balanced, CaptureSize::Detail] {
                            ui.selectable_value(&mut self.capture_size, size, format!("{} px", size.long_edge()));
                        }
                    });
                    let ready = self.route == Route::Lan || !self.relay_address.trim().is_empty();
                    if ui.add_enabled(ready, egui::Button::new(tr!("开始共享", "Start Sharing"))).clicked() {
                        self.start();
                    }
                }
            });
        self.open = open;
        true
    }
}
