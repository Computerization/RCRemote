use crate::secure_desktop::{self, ServiceStatus};
use crate::tr;
use eframe::egui;
use std::time::Duration;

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
    if crate::paths::legacy_migration_pending() {
        ui.label(tr!(
            "等待完成计算机级迁移。Windows 批准迁移后，安装程序会自动配置安全桌面桥接。",
            "Waiting for machine-wide migration. After Windows approves the migration, Setup will configure the secure desktop bridge automatically.",
        ));
        return;
    }
    if !crate::paths::is_machine_install() {
        ui.label(tr!(
            "当前从按用户或便携目录运行。安全桌面桥接由计算机级安装程序自动配置。",
            "Running from a per-user or portable installation. Machine-wide Setup configures the secure desktop bridge automatically.",
        ));
        return;
    }

    let status = secure_desktop::service_status();
    let enrolled = status != ServiceStatus::NotInstalled && secure_desktop::enrolled_here();
    let status_text = match status {
        ServiceStatus::NotInstalled => tr!("未安装", "Not installed"),
        ServiceStatus::Stopped => tr!("已安装 · 未运行", "Installed · not running"),
        ServiceStatus::Running => tr!("运行中", "Running"),
    };
    ui.label(tr!(
        format!("桥接服务：{status_text}"),
        format!("Bridge service: {status_text}")
    ));
    if status == ServiceStatus::Running && enrolled {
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
    if status == ServiceStatus::Running && !enrolled {
        ui.label(tr!(
            "当前 Windows 账户未登记桥接。",
            "The current Windows account is not enrolled for the bridge.",
        ));
    } else if status != ServiceStatus::Running {
        ui.label(tr!(
            "桥接服务由 RCRemote 安装程序配置和修复。",
            "RCRemote Setup configures and repairs the bridge service.",
        ));
    }
    ui.ctx().request_repaint_after(Duration::from_secs(1));
}
