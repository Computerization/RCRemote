use super::*;
use crate::gui::diagnostic_settings;
use crate::gui::layout::Layout;
use crate::gui::state::{CloseChoice, SettingsPlatform, Startup, UpdateStatus};
use crate::locale::{language, Language};

impl Controller {
    pub(super) fn apple_settings(&mut self, ui: &mut Ui) {
        let windows = self.snapshot.settings_platform == SettingsPlatform::Windows;
        group(ui, tr!("启动与关闭", "Startup & Closing"), |ui| {
            if windows {
                let mut enabled = self.snapshot.startup == Startup::ThisCopy;
                let r = ui.checkbox(
                    &mut enabled,
                    tr!("登录 Windows 时自动启动", "Start at Windows sign-in"),
                );
                widgets::feedback(ui, &r);
                if r.changed() {
                    self.run(ui.ctx(), Action::ToggleStartup, None);
                }
                if self.snapshot.startup == Startup::OtherCopy {
                    notice(
                        ui,
                        tr!(
                            "开机自启当前指向另一份 RCRemote",
                            "A different copy of RCRemote is set to start at sign-in."
                        ),
                    );
                }
                ui.separator();
                ui.label(tr!("关闭主窗口时", "When closing the main window"));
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
                ui.label(tr!(
                    "手动启动应用，关闭主窗口时退出。",
                    "Start the app manually. Closing the main window quits the app."
                ));
            }
        });
        group(ui, tr!("软件更新", "Software Update"), |ui| {
            let version = rcremote::VERSION_STR;
            ui.label(tr!(
                format!("当前版本  {version}"),
                format!("Current Version  {version}")
            ));
            #[cfg(windows)]
            if windows {
                use crate::gui::hardware_encoder_settings;
                ui.collapsing(hardware_encoder_settings::title(), |ui| {
                    ui.label(hardware_encoder_settings::details());
                });
            }
            let status = &self.snapshot.update_status;
            let check = tr!("检查更新", "Check for Updates");
            let (message, action, label) = match status {
                UpdateStatus::Unsupported => {
                    ui.label(tr!(
                        "请从 RCRemote 的 GitHub Releases 下载更新。",
                        "Download updates from RCRemote Releases on GitHub."
                    ));
                    if button(ui, tr!("打开发行页", "Open Releases"), true, false).clicked() {
                        ui.ctx().open_url(egui::OpenUrl::new_tab(
                            "https://github.com/Computerization/RCRemote/releases",
                        ));
                    }
                    return;
                }
                UpdateStatus::Idle => (
                    tr!("尚未检查", "Updates have not been checked").into(),
                    Action::CheckUpdate,
                    check,
                ),
                UpdateStatus::Checking => (
                    tr!("正在检查更新", "Checking for updates").into(),
                    Action::CheckUpdate,
                    check,
                ),
                UpdateStatus::Current => (
                    tr!("已是最新版本", "You’re up to date").into(),
                    Action::CheckUpdate,
                    check,
                ),
                UpdateStatus::Failed => (
                    tr!("更新失败", "Update failed").into(),
                    Action::CheckUpdate,
                    tr!("重新检查", "Check Again"),
                ),
                UpdateStatus::Available(v) => (
                    tr!(
                        format!("发现新版本 {v}"),
                        format!("Version {v} is available")
                    ),
                    Action::InstallUpdate,
                    tr!("查看新版本", "View Update"),
                ),
                UpdateStatus::Downloading(v) => (
                    tr!(format!("正在下载 {v}"), format!("Downloading {v}")),
                    Action::CheckUpdate,
                    check,
                ),
                UpdateStatus::Ready(v) => (
                    tr!(
                        format!("{v} 已准备安装"),
                        format!("Version {v} is ready to install")
                    ),
                    Action::InstallUpdate,
                    tr!("安装并重启", "Install and Restart"),
                ),
            };
            let available = status.can_check() || action == Action::InstallUpdate;
            let mut auto = self.snapshot.auto_update;
            let r = ui
                .checkbox(
                    &mut auto,
                    tr!("自动检查更新", "Automatically Check for Updates"),
                )
                .on_hover_text(tr!(
                    "启动时及运行期间定期检查新版本。",
                    "Check at startup and periodically while the app is running."
                ));
            widgets::feedback(ui, &r);
            if r.changed() {
                self.run(ui.ctx(), Action::ToggleAutoUpdate, None);
            }
            ui.separator();
            notice(ui, &message);
            self.apple_button(ui, label, action, available, false);
        });
        group(ui, tr!("中继节点", "Relay Node"), |ui| {
            if windows {
                ui.label(if self.snapshot.relay_node_running {
                    tr!("本机节点运行中", "Local relay is running")
                } else {
                    tr!("本机节点未启动", "Local relay is stopped")
                });
                self.apple_button(
                    ui,
                    tr!("管理中继节点", "Manage Relay Node"),
                    Action::RelayNodePage,
                    true,
                    false,
                );
            } else {
                self.apple_button(
                    ui,
                    tr!("中继节点说明", "About Relay Nodes"),
                    Action::RelayNodePage,
                    true,
                    false,
                );
            }
        });
        group(ui, tr!("性能诊断", "Performance Diagnostics"), |ui| {
            ui.label(diagnostic_settings::status())
                .on_hover_text(diagnostic_settings::help());
            let mut opted_out = crate::telemetry::opted_out();
            let response = ui
                .checkbox(&mut opted_out, diagnostic_settings::label())
                .on_hover_text(diagnostic_settings::help());
            widgets::feedback(ui, &response);
            if response.changed() {
                self.run(ui.ctx(), Action::ToggleDiagnosticOptOut, None);
            }
        });
        let next_language = language_row(ui);
        group(ui, tr!("外观", "Appearance"), |ui| {
            ui.label(tr!("颜色模式", "Color Mode"));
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
                self.status = tr!(
                    format!("无法保存界面风格 / {error}"),
                    format!("Could not save interface style / {error}"),
                );
            }
        });
        if let Some(index) = next_language {
            self.run_choice(ui.ctx(), Action::Language, index, None);
        }
    }
}

pub(super) fn language_row(ui: &mut Ui) -> Option<u8> {
    let current = language();
    let mut choice = None;
    group(ui, tr!("语言", "Language"), |ui| {
        ui.horizontal_wrapped(|ui| {
            for (index, label) in [(0, "简体中文"), (1, "English")] {
                let selected = current == Language::from_index(index);
                let r = ui.radio(selected, label);
                widgets::feedback(ui, &r);
                if r.clicked() && !selected {
                    choice = Some(index);
                }
            }
        });
    });
    choice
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
    *slot.settings_rows.last_mut().expect("settings rows") = theme::rc(
        r.left().round() as i32 - 20,
        0,
        r.right().round() as i32 + 20,
        r.top().round() as i32 - 8,
    );
    theme::style_picker(ui, &slot, false)
}
