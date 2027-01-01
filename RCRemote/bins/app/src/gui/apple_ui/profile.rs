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
        let can_manage = organization::management_origin(state).is_some();
        let mut manage = false;
        group(ui, tr!("当前组织", "Current Organization"), |ui| {
            organization::profile_status(ui, state);
            ui.strong(if state.display_name.is_empty() {
                format!("@{}", state.account)
            } else {
                state.display_name.clone()
            });
            if !state.display_name.is_empty() {
                ui.label(format!("@{}", state.account));
            }
            ui.label(RichText::new(&state.settings.url).color(theme::color(theme::palette().ink2)));
            if !state.service_version.is_empty() {
                let version = &state.service_version;
                ui.label(tr!(
                    format!("服务版本  v{version}"),
                    format!("Service Version  v{version}")
                ));
            }
            if can_manage {
                manage =
                    button(ui, tr!("组织管理", "Organization Management"), true, false).clicked();
            }
        });
        if manage {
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
                let id = ui.id().with(id);
                widgets::text_field(
                    ui,
                    label,
                    egui::TextEdit::singleline(value).id(id).char_limit(limit),
                    enabled,
                );
            }
            #[cfg(windows)]
            if draft.edited.can_host {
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
        ui.add_space(4.0);
        let leave = button(
            ui,
            tr!("退出组织服务", "Leave Organization"),
            !self.organization.state.busy,
            false,
        );
        if leave.clicked() {
            self.apple_navigation.leave_opener = Some(leave.id);
            self.apple_navigation.leave_organization = true;
        }
    }

    pub(super) fn apple_leave_alert(&mut self, ctx: &Context) {
        let modal = widgets::dialog(ctx, "apple-leave-organization", |ui| {
            ui.heading(tr!("退出组织服务？", "Leave this organization?"));
            ui.label(tr!(
                "本机立即退出，个人 GitHub 登录保留。",
                "This device leaves immediately. Your personal GitHub sign-in stays active."
            ));
            ui.horizontal_wrapped(|ui| {
                let cancel = button(ui, tr!("取消", "Cancel"), true, false).clicked();
                let leave = button(ui, tr!("确认退出", "Leave"), true, false).clicked();
                (cancel, leave)
            })
            .inner
        });
        let (cancel, leave) = modal.inner;
        if cancel || leave || modal.should_close() {
            self.apple_navigation.leave_organization = false;
            if let Some(opener) = self.apple_navigation.leave_opener.take().filter(|_| !leave) {
                ctx.memory_mut(|memory| memory.request_focus(opener));
            }
        }
        if leave {
            self.organization_action(
                ctx,
                organization::Action::Logout(organization::SignOut::Organization),
            );
        }
    }
}
