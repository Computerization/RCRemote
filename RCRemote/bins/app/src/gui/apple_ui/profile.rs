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
        group(ui, tr!("当前组织", "Current Organization"), |ui| {
            organization::profile_status(ui, state);
            ui.label(format!("@{}", state.account));
            if !state.display_name.is_empty() {
                ui.label(&state.display_name);
            }
            ui.label(&state.settings.url);
            if !state.service_version.is_empty() {
                let version = &state.service_version;
                ui.label(tr!(
                    format!("服务版本  v{version}"),
                    format!("Service Version  v{version}")
                ));
            }
        });
        if organization::management_origin(state).is_some()
            && button(ui, tr!("组织管理", "Organization Management"), true, false).clicked()
        {
            self.organization_action(ui.ctx(), organization::Action::Manage);
        }
        group(ui, tr!("本机资料", "This Device’s Profile"), |ui| {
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
            for (id, label, value, limit) in [
                (
                    "profile-name",
                    tr!("设备名称", "Device Name"),
                    &mut draft.edited.name,
                    64,
                ),
                (
                    "profile-region",
                    tr!("设备地区（可选）", "Device Region (Optional)"),
                    &mut draft.edited.region,
                    32,
                ),
            ] {
                let caption = ui.label(label);
                let width = ui.available_width();
                let id = ui.id().with(id);
                ui.add_enabled(
                    enabled,
                    egui::TextEdit::singleline(value)
                        .id(id)
                        .char_limit(limit)
                        .interactive(enabled)
                        .desired_width(width)
                        .min_size(vec2(width, TOUCH))
                        .vertical_align(Align::Center)
                        .margin(egui::Margin::symmetric(12, 0)),
                )
                .labelled_by(caption.id);
            }
            #[cfg(windows)]
            if draft.edited.can_host {
                let preview = ui.add_enabled(enabled, egui::Checkbox::new(
                    &mut draft.edited.share_desktop_preview,
                    organization::desktop_preview_setting(),
                ));
                widgets::feedback(ui, &preview);
                let r = ui.add_enabled(
                    enabled,
                    egui::Checkbox::new(
                        &mut draft.edited.allow_cross_account,
                        tr!(
                            "允许管理员授权的其他账号访问",
                            "Allow access from other accounts authorized by an administrator"
                        ),
                    ),
                );
                widgets::feedback(ui, &r);
            }
            if button(
                ui,
                tr!("保存本机资料", "Save Device Profile"),
                enabled && draft.edited != draft.original,
                true,
            )
            .clicked()
            {
                self.organization.apply(draft.edited.clone());
            }
        });
        if button(
            ui,
            tr!("退出组织服务", "Leave Organization"),
            !self.organization.state.busy,
            false,
        )
        .clicked()
        {
            self.apple_navigation.leave_organization = true;
        }
    }

    pub(super) fn apple_leave_alert(&mut self, ctx: &Context) {
        let modal = egui::Modal::new("apple-leave-organization".into()).show(ctx, |ui| {
            ui.set_max_width(320.0);
            ui.heading(tr!("退出组织服务？", "Leave this organization?"));
            ui.label(tr!(
                "本机立即退出，个人 GitHub 登录保留。",
                "This device leaves immediately. Your personal GitHub sign-in stays active."
            ));
            ui.horizontal(|ui| {
                let cancel = button(ui, tr!("取消", "Cancel"), true, false).clicked();
                let leave = button(ui, tr!("确认退出", "Leave"), true, false).clicked();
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
