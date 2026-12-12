//! UAC 安全桌面桥接的设置面板：服务状态 + 安装 / 卸载。
//!
//! 安装 / 卸载通过一次系统提权确认运行 `installer/secure-desktop.ps1`，
//! 脚本在提权进程里异步完成，这里定时刷新服务状态。

use crate::secure_desktop::{self, ServiceStatus};
use crate::tr;
use eframe::egui;
use std::sync::Mutex;
use std::time::Duration;

static MESSAGE: Mutex<Option<String>> = Mutex::new(None);

pub(super) fn title() -> &'static str {
    tr!("UAC 安全桌面远程授权", "UAC Secure Desktop Remote Consent")
}

pub(super) fn endfield_modal(ctx: &egui::Context) -> bool {
    let palette = super::theme::palette();
    let color = super::theme::color;
    let screen = ctx.screen_rect();
    let response = egui::Modal::new(egui::Id::new("secure-desktop-settings"))
        .frame(
            egui::Frame::new()
                .inner_margin(16)
                .fill(color(palette.panel))
                .stroke(egui::Stroke::new(1.0_f32, color(palette.rule))),
        )
        .show(ctx, |ui| {
            ui.set_width((screen.width() - 56.0).clamp(1.0, 440.0));
            ui.visuals_mut().override_text_color = Some(color(palette.ink));
            ui.heading(title());
            egui::ScrollArea::vertical()
                .max_height((screen.height() - 120.0).max(48.0))
                .show(ui, show);
            ui.button(tr!("关闭", "Close")).clicked()
        });
    response.inner || response.should_close()
}

pub(super) fn show(ui: &mut egui::Ui) {
    let status = secure_desktop::service_status();
    let status_text = match status {
        ServiceStatus::NotInstalled => tr!("未安装", "Not installed"),
        ServiceStatus::Stopped => tr!("已安装 · 未运行", "Installed · not running"),
        ServiceStatus::Running => tr!("运行中", "Running"),
    };
    ui.label(tr!(
        format!("桥接服务：{status_text}"),
        format!("Bridge service: {status_text}")
    ));
    if status == ServiceStatus::Running {
        let conn = if secure_desktop::secure_active() {
            tr!("正在回传安全桌面画面", "Streaming the secure desktop")
        } else if secure_desktop::connected() {
            tr!(
                "已连接 · 等待 UAC 弹窗",
                "Connected · waiting for a UAC prompt"
            )
        } else {
            tr!("正在连接桥接…", "Connecting to the bridge…")
        };
        ui.label(conn);
    }
    ui.label(tr!(
        "从管理员所有且普通用户不可写的 RCRemote 安装位置运行此程序。安装桥接需要本机 UAC 确认，成功后登记当前 Windows 账户。",
        "Run RCRemote from an administrator-owned installation that standard users cannot modify. Local UAC approval is required to install the bridge and register the current Windows account.",
    ));
    let per_user_install = std::env::var_os("LOCALAPPDATA").is_some_and(|base| {
        let base = std::path::PathBuf::from(base);
        std::env::current_exe().is_ok_and(|exe| {
            exe.ancestors()
                .any(|path| secure_desktop::same_path(path, &base))
        })
    });
    if per_user_install {
        ui.label(tr!(
            "当前的按用户安装无法启用桥接。此功能需要受保护的计算机级安装。",
            "This per-user installation cannot enable the bridge. The feature requires a protected machine-wide installation.",
        ));
    }
    ui.horizontal(|ui| {
        let install_label = match status {
            ServiceStatus::NotInstalled => tr!("安装", "Install"),
            _ => tr!("重新安装", "Reinstall"),
        };
        if ui
            .add_enabled(!per_user_install, egui::Button::new(install_label))
            .clicked()
        {
            let msg = match secure_desktop::install() {
                Ok(()) => tr!(
                    "已启动安装，请在系统弹窗中确认。",
                    "Installation started. Confirm in the system prompt."
                )
                .to_string(),
                Err(e) => e,
            };
            *MESSAGE.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg);
        }
        if status != ServiceStatus::NotInstalled && ui.button(tr!("卸载", "Uninstall")).clicked()
        {
            let msg = match secure_desktop::uninstall() {
                Ok(()) => tr!(
                    "已启动卸载，请在系统弹窗中确认。",
                    "Uninstall started. Confirm in the system prompt."
                )
                .to_string(),
                Err(e) => e,
            };
            *MESSAGE.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg);
        }
    });
    if let Some(msg) = MESSAGE.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        ui.label(msg.as_str());
    }
    // 安装 / 卸载在提权脚本里异步完成，定时刷新状态。
    ui.ctx().request_repaint_after(Duration::from_secs(1));
}
