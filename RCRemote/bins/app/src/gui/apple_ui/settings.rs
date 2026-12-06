use super::*;
use crate::gui::layout::Layout;
use crate::gui::state::{CloseChoice, SettingsPlatform, Startup, UpdateStatus};

impl Controller {
    pub(super) fn apple_settings(&mut self, ui: &mut Ui) {
        let windows = self.snapshot.settings_platform == SettingsPlatform::Windows;
        group(ui, "外观", |ui| {
            ui.label("颜色模式");
            ui.horizontal_wrapped(|ui| {
                for appearance in [
                    theme::Appearance::System,
                    theme::Appearance::Light,
                    theme::Appearance::Dark,
                ] {
                    let r = ui.radio(self.snapshot.appearance == appearance, appearance.label());
                    widgets::feedback(ui, &r);
                    if r.clicked() {
                        self.run_choice(ui.ctx(), Action::Appearance, appearance.index(), None);
                    }
                }
            });
            ui.separator();
            if let Err(error) = style_row(ui) {
                self.status = format!("无法保存界面风格 / {error}");
            }
        });
        group(ui, "启动与关闭", |ui| {
            if windows {
                let mut enabled = self.snapshot.startup == Startup::ThisCopy;
                let r = ui.checkbox(&mut enabled, "登录 Windows 时自动启动");
                widgets::feedback(ui, &r);
                if r.changed() {
                    self.run(ui.ctx(), Action::ToggleStartup, None);
                }
                if self.snapshot.startup == Startup::OtherCopy {
                    notice(ui, "开机自启当前指向另一份 RCRemote");
                }
                ui.separator();
                ui.label("关闭主窗口时");
                ui.horizontal_wrapped(|ui| {
                    for (index, choice) in [CloseChoice::Ask, CloseChoice::Tray, CloseChoice::Quit]
                        .into_iter()
                        .enumerate()
                    {
                        let r = ui.radio(self.snapshot.close_behavior == choice, choice.label());
                        widgets::feedback(ui, &r);
                        if r.clicked() {
                            self.run_choice(ui.ctx(), Action::CloseBehavior, index as u8, None);
                        }
                    }
                });
            } else {
                ui.label("手动启动应用，关闭主窗口时退出。");
            }
        });
        group(ui, "软件更新", |ui| {
            ui.label(format!("当前版本  {}", rcremote::VERSION_STR));
            let status = &self.snapshot.update_status;
            let (message, action, label) = match status {
                UpdateStatus::Unsupported => {
                    ui.label("请从 RCRemote 的 GitHub Releases 下载更新。");
                    if button(ui, "打开发行页", true, false).clicked() {
                        ui.ctx().open_url(egui::OpenUrl::new_tab(
                            "https://github.com/Computerization/RCRemote/releases",
                        ));
                    }
                    return;
                }
                UpdateStatus::Idle => ("尚未检查".into(), Action::CheckUpdate, "检查更新"),
                UpdateStatus::Checking => ("正在检查更新".into(), Action::CheckUpdate, "检查更新"),
                UpdateStatus::Current => ("已是最新版本".into(), Action::CheckUpdate, "检查更新"),
                UpdateStatus::Failed => ("更新失败".into(), Action::CheckUpdate, "重新检查"),
                UpdateStatus::Available(v) => (
                    format!("发现新版本 {v}"),
                    Action::InstallUpdate,
                    "查看新版本",
                ),
                UpdateStatus::Downloading(v) => {
                    (format!("正在下载 {v}"), Action::CheckUpdate, "检查更新")
                }
                UpdateStatus::Ready(v) => (
                    format!("{v} 已准备安装"),
                    Action::InstallUpdate,
                    "安装并重启",
                ),
            };
            let available = status.can_check() || action == Action::InstallUpdate;
            let mut auto = self.snapshot.auto_update;
            let r = ui
                .checkbox(&mut auto, "自动检查更新")
                .on_hover_text("启动时及运行期间定期检查新版本。");
            widgets::feedback(ui, &r);
            if r.changed() {
                self.run(ui.ctx(), Action::ToggleAutoUpdate, None);
            }
            ui.separator();
            notice(ui, &message);
            self.apple_button(ui, label, action, available, false);
        });
        group(ui, "中继节点", |ui| {
            if windows {
                ui.label(if self.snapshot.relay_node_running {
                    "本机节点运行中"
                } else {
                    "本机节点未启动"
                });
                self.apple_button(ui, "管理中继节点", Action::RelayNodePage, true, false);
            } else {
                self.apple_button(ui, "中继节点说明", Action::RelayNodePage, true, false);
            }
        });
    }
}

// The shared style picker owns both persistence and live switching. Its public
// entry point takes a canvas row. Adapt just that row to the form's allocated
// rectangle; the surrounding Apple form uses egui flow layout.
fn style_row(ui: &mut Ui) -> std::io::Result<()> {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), TOUCH), egui::Sense::hover());
    let window = theme::rc(0, 0, r.right().ceil() as i32, r.bottom().round() as i32);
    let mut slot = Layout::new(window, 96, &Default::default());
    // The scroll area already measures in logical points at the current zoom.
    slot.dpi = 96;
    slot.settings_rows[5] = theme::rc(
        r.left().round() as i32 - 20,
        0,
        r.right().round() as i32 + 20,
        r.top().round() as i32 - 8,
    );
    theme::style_picker(ui, &slot, false)
}
