use super::*;
use crate::hub::Settings;

/// An unsaved form. The agent remains the owner of the accepted device profile.
pub(super) struct Draft {
    original: Settings,
    edited: Settings,
}

impl Controller {
    pub(super) fn apple_profile(&mut self, ui: &mut Ui) {
        let state = &self.organization.state;
        group(ui, "当前组织", |ui| {
            notice(ui, &state.status);
            ui.label(format!("@{}", state.account));
            if !state.display_name.is_empty() {
                ui.label(&state.display_name);
            }
            ui.label(&state.settings.url);
            if !state.service_version.is_empty() {
                ui.label(format!("服务版本  v{}", state.service_version));
            }
        });
        group(ui, "本机资料", |ui| {
            let settings = &self.organization.state.settings;
            let draft = self.apple_navigation.profile.get_or_insert_with(|| Draft {
                original: settings.clone(),
                edited: settings.clone(),
            });
            if &draft.original != settings {
                draft.original.clone_from(settings);
                draft.edited.clone_from(settings);
            }
            let enabled = ui.is_enabled() && !self.organization.state.busy;
            for (label, value, limit) in [
                ("设备名称", &mut draft.edited.name, 64),
                ("设备地区（可选）", &mut draft.edited.region, 32),
            ] {
                let caption = ui.label(label);
                let width = ui.available_width();
                ui.add_enabled(
                    enabled,
                    egui::TextEdit::singleline(value)
                        .char_limit(limit)
                        .interactive(enabled)
                        .desired_width(width)
                        .min_size(vec2(width, TOUCH))
                        .vertical_align(Align::Center)
                        .margin(egui::Margin::symmetric(12, 0)),
                )
                .labelled_by(caption.id);
            }
            if draft.edited.can_host {
                let r = ui.add_enabled(
                    enabled,
                    egui::Checkbox::new(
                        &mut draft.edited.allow_cross_account,
                        "允许管理员授权的其他账号访问",
                    ),
                );
                widgets::feedback(ui, &r);
            }
            if button(
                ui,
                "保存本机资料",
                enabled && draft.edited != draft.original,
                true,
            )
            .clicked()
            {
                self.organization.apply(draft.edited.clone());
            }
        });
        if button(ui, "退出组织服务", !self.organization.state.busy, false).clicked() {
            self.apple_navigation.leave_organization = true;
        }
    }

    pub(super) fn apple_leave_alert(&mut self, ctx: &Context) {
        let modal = egui::Modal::new("apple-leave-organization".into()).show(ctx, |ui| {
            ui.heading("退出组织服务？");
            ui.label("本机将从组织设备列表下线。");
            ui.horizontal(|ui| {
                let cancel = button(ui, "取消", true, false).clicked();
                let leave = button(ui, "确认退出", true, false).clicked();
                (cancel, leave)
            })
            .inner
        });
        let (cancel, leave) = modal.inner;
        if cancel || leave || modal.should_close() {
            self.apple_navigation.leave_organization = false;
        }
        if leave {
            self.organization_action(
                ctx,
                organization::Action::Logout(organization::SignOut::Organization),
            );
        }
    }
}
