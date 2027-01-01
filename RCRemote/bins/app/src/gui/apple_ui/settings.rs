use super::*;
use crate::gui::diagnostic_settings;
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
        #[cfg(windows)]
        if windows {
            use crate::gui::secure_desktop_settings;
            ui.horizontal_wrapped(|ui| {
                ui.strong(tr!("管理员窗口与 UAC", "Elevated Windows & UAC"));
                ui.label(
                    RichText::new(secure_desktop_settings::status())
                        .color(theme::color(theme::palette().ink2)),
                );
            });
        }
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
                    hardware_encoder_settings::show(ui);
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
                UpdateStatus::Installing(_) => (status.label(), Action::CheckUpdate, check),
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
            ui.strong(tr!("颜色模式", "Color Mode"));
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
