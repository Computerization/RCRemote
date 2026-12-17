use super::state::Snapshot;
#[path = "copy_route.rs"]
pub(super) mod copy_route;
use super::theme::{self, Face};
use crate::account::{Account, Identity, VERIFY_URL};
use crate::hub::{Agent, Settings, State};
use crate::tr;
use eframe::egui::{self, Color32, RichText, Ui};
use rcremote::hub::Device;
use std::borrow::Cow;
use std::io::Read;
use std::sync::mpsc;
use std::time::Duration;

const AVATAR_SIZE: f32 = 23.0;
const ACCOUNT_PADDING: f32 = 11.0;
const ACCOUNT_AVATAR_GAP: f32 = 8.0;
const ACCOUNT_NAME_OFFSET: f32 = ACCOUNT_PADDING + AVATAR_SIZE + ACCOUNT_AVATAR_GAP;
const ACCOUNT_CARET_SPACE: f32 = 18.0;
const TOUCH: f32 = super::layout::TOUCH as f32;

fn apple() -> bool {
    theme::theme_style() == theme::ThemeStyle::Apple
}

pub enum Action {
    Back,
    Settings,
    Join,
    Login,
    Logout(SignOut),
    Connect,
    Cancel,
    OpenDevice(String),
    UpdateDevice(String),
    CopyHost,
    CopyStandalone,
    CopyOrganization,
    #[cfg(target_os = "macos")]
    MacHost,
    #[cfg(target_os = "macos")]
    ToggleMacOrganizationHost,
}

#[derive(Clone, Copy)]
pub enum SignOut {
    Account,
    Organization,
}

#[derive(Default)]
pub struct Page {
    code: String,
    pending_account_join: bool,
    avatar_id: u64,
    avatar_result: Option<mpsc::Receiver<Option<egui::ColorImage>>>,
    avatar: Option<egui::TextureHandle>,
    device_settings: Option<(Settings, Settings)>,
    sign_out: Option<SignOut>,
}

impl Page {
    fn popup_id() -> egui::Id {
        egui::Id::new("title-bar-account-menu")
    }

    pub(super) fn menu_open(ctx: &egui::Context) -> bool {
        ctx.memory(|memory| memory.is_popup_open(Self::popup_id()))
    }

    pub fn prefill(&mut self, code: &str) {
        self.code = code.chars().filter(|c| !c.is_whitespace()).collect();
    }

    pub fn account_width(
        ctx: &egui::Context,
        state: &State,
        identity: Option<&Identity>,
        limit: f32,
    ) -> f32 {
        let anonymous_width = 64.0 + 6.0 + 56.0;
        account_label(state, identity).map_or(anonymous_width, |(name, _, _)| {
            let text = ctx.fonts(|fonts| {
                fonts.layout_no_wrap(name.into(), Face::Bold.id(15), Color32::WHITE)
            });
            let caret = if apple() { 0.0 } else { ACCOUNT_CARET_SPACE };
            (text.size().x.ceil() + ACCOUNT_NAME_OFFSET + ACCOUNT_PADDING + caret)
                .min(limit.max(106.0))
        })
    }

    pub fn account(
        &mut self,
        ui: &mut Ui,
        state: &State,
        identity: Option<&Identity>,
        width: f32,
    ) -> Option<Action> {
        // The shared title bar may supply the original 37-point-high slot.
        // Centre a real 44-point target in that slot, including its clip area.
        let slot = ui.max_rect();
        if slot.height() < TOUCH {
            let rect = egui::Rect::from_center_size(slot.center(), egui::vec2(slot.width(), TOUCH));
            return ui
                .scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
                    ui.set_clip_rect(ui.clip_rect().intersect(rect));
                    self.account_menu(ui, state, identity, width)
                })
                .inner;
        }
        self.account_menu(ui, state, identity, width)
    }

    fn account_menu(
        &mut self,
        ui: &mut Ui,
        state: &State,
        identity: Option<&Identity>,
        width: f32,
    ) -> Option<Action> {
        let pal = theme::palette();
        let identity_label = account_label(state, identity);
        self.update_avatar(ui.ctx(), identity_label.map_or(0, |(_, _, id)| id));
        let response = if let Some((name, username, _)) = identity_label {
            control(
                ui,
                name,
                width,
                false,
                true,
                true,
                Some((self.avatar.as_ref(), username)),
            )
        } else {
            let (login, menu) = ui
                .horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let login = control(
                        ui,
                        tr!("登录", "Sign In"),
                        64.0,
                        !apple(),
                        !Self::menu_open(ui.ctx()),
                        true,
                        None,
                    );
                    let menu_label = tr!("组织服务和设置", "Organization and Settings");
                    let menu = control(ui, tr!("菜单", "Menu"), 56.0, false, true, true, None)
                        .on_hover_text(menu_label);
                    menu.widget_info(|| {
                        egui::WidgetInfo::labeled(
                            egui::WidgetType::Button,
                            ui.is_enabled(),
                            menu_label,
                        )
                    });
                    (login, menu)
                })
                .inner;
            if login.clicked() {
                ui.memory_mut(|memory| memory.close_popup());
                return Some(Action::Login);
            }
            menu
        };
        let popup = Self::popup_id();
        if !ui.is_enabled() {
            if Self::menu_open(ui.ctx()) {
                ui.memory_mut(|memory| memory.close_popup());
            }
            return None;
        }
        let was_open = Self::menu_open(ui.ctx());
        if response.clicked() {
            ui.memory_mut(|memory| memory.toggle_popup(popup));
        }
        let opened = !was_open && Self::menu_open(ui.ctx());
        let style = ui.style().clone();
        configure_popup(ui, pal);
        if !apple() {
            ui.visuals_mut().window_stroke.color = theme::color(pal.ink);
        }
        let frame_width = egui::Frame::popup(ui.style()).total_margin().sum().x;
        let menu_width = if apple() {
            width.max(192.0)
        } else {
            width
                .max(224.0)
                .min((ui.ctx().screen_rect().width() - frame_width).max(0.0))
        };
        let mut anchor = response.clone();
        anchor.rect.min.x = anchor.rect.right() - menu_width - frame_width;
        if !apple() {
            anchor.rect.max.y += 4.0;
        }
        let action = egui::popup_below_widget(
            ui,
            popup,
            &anchor,
            egui::PopupCloseBehavior::CloseOnClickOutside,
            |ui| {
                let mut action = None;
                configure(ui);
                ui.spacing_mut().interact_size.y = TOUCH;
                ui.set_width(menu_width);
                if let Some((name, username, id)) = identity_label {
                    let details = |ui: &mut Ui| {
                        if !apple() && name != username {
                            ui.add(egui::Label::new(text(name, 19, true)).wrap());
                        }
                        ui.add(egui::Label::new(text(format!("@{username}"), 15, true)).wrap());
                        if state.signed_in && state.github_id != id {
                            let account = &state.account;
                            ui.label(text(
                                tr!(
                                    format!("组织账号 @{account}"),
                                    format!("Organization account @{account}")
                                ),
                                15,
                                false,
                            ));
                        }
                    };
                    if apple() {
                        details(ui);
                    } else {
                        egui::ScrollArea::vertical()
                            .max_height(88.0)
                            .show(ui, details);
                    }
                    ui.separator();
                }
                let label = if state.signed_in {
                    tr!("组织服务", "Organization")
                } else {
                    tr!("接入组织服务", "Join Organization")
                };
                let join = control(ui, label, menu_width, !state.signed_in, true, false, None);
                if opened && !apple() {
                    join.request_focus();
                }
                if join.clicked() {
                    action = Some(Action::Join);
                }
                if button(ui, tr!("设置", "Settings"), menu_width, false, true) {
                    action = Some(Action::Settings);
                }
                if identity_label.is_some() {
                    if !apple() {
                        ui.separator();
                    }
                    if button(
                        ui,
                        tr!("退出登录", "Sign Out"),
                        menu_width,
                        false,
                        !state.busy,
                    ) {
                        self.sign_out = Some(SignOut::Account);
                    }
                }
                action
            },
        )
        .flatten();
        ui.set_style(style);
        if action.is_some() || self.sign_out.is_some() {
            ui.memory_mut(|memory| memory.close_popup());
        } else if !apple() && was_open && !Self::menu_open(ui.ctx()) {
            response.request_focus();
        }
        if !apple() && identity_label.is_some() {
            let center = response.rect.right_center() - egui::vec2(ACCOUNT_PADDING + 5.0, 0.0);
            let direction = if Self::menu_open(ui.ctx()) { -1.0 } else { 1.0 };
            let ink = theme::color(
                if response.is_pointer_button_down_on() && response.contains_pointer() {
                    pal.bar_chip
                } else {
                    pal.bar_ink
                },
            );
            ui.painter().add(egui::Shape::line(
                vec![
                    center + egui::vec2(-4.0, -2.0 * direction),
                    center + egui::vec2(0.0, 2.0 * direction),
                    center + egui::vec2(4.0, -2.0 * direction),
                ],
                egui::Stroke::new(1.5_f32, ink),
            ));
        }
        action
    }

    pub fn draw_login(&mut self, ui: &mut Ui, account: &mut Account) -> Option<Action> {
        configure(ui);
        let mut action = None;
        egui::ScrollArea::vertical().id_salt("github-login").show(ui, |ui| {
            if button(ui, tr!("返回", "Back"), 84.0, false, true) {
                action = Some(Action::Back);
            }
            ui.add_space(12.0);
            title(ui, tr!("GitHub 登录", "GitHub Sign-In"));
            if !account.status.is_empty() {
                status(ui, &account.status, !account.busy());
            }
            if let Some(code) = account.code.as_deref() {
                if device_code(ui, code) {
                    action = Some(Action::Back);
                }
            } else if !account.busy() && button(ui, tr!("使用 GitHub 登录", "Sign In with GitHub"), 190.0, true, true) {
                account.start(ui.ctx());
            }
        });
        action
    }

    pub fn confirm_logout(&mut self, ctx: &egui::Context, joined: bool) -> Option<Action> {
        let scope = self.sign_out?;
        let title = match scope {
            SignOut::Account => tr!("退出登录？", "Sign out?"),
            SignOut::Organization => tr!("退出组织服务？", "Leave this organization?"),
        };
        let pal = theme::palette();
        let frame = egui::Frame::new()
            .inner_margin(14)
            .fill(theme::color(pal.panel))
            .stroke(egui::Stroke::new(
                1.0_f32,
                theme::color(if apple() { pal.rule } else { pal.ink }),
            ));
        let frame = if apple() {
            frame
                .corner_radius(16)
                .shadow(ctx.style().visuals.window_shadow)
        } else {
            frame
        };
        let modal = egui::Modal::new(egui::Id::new("confirm-sign-out"))
            .frame(frame)
            .show(ctx, |ui| {
                configure(ui);
                ui.label(text(title, 20, true));
                if matches!(scope, SignOut::Organization) {
                    ui.label(text(tr!("本机立即退出，个人 GitHub 登录保留。", "This device leaves immediately. Your personal GitHub sign-in stays active."), 15, false));
                } else if joined {
                    ui.label(text(tr!("本机将从组织设备列表下线。", "This device will go offline in the organization’s device list."), 15, false));
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let cancel = button(ui, tr!("取消", "Cancel"), 84.0, false, true);
                    let label = match scope {
                        SignOut::Account => tr!("确认退出", "Sign Out"),
                        SignOut::Organization => tr!("确认退出", "Leave"),
                    };
                    let confirm = button(ui, label, 112.0, true, true);
                    (cancel, confirm)
                }).inner
            });
        let (cancel, confirm) = modal.inner;
        if confirm || cancel || modal.should_close() {
            self.sign_out = None;
        }
        confirm.then_some(Action::Logout(scope))
    }

    pub fn confirming_logout(&self) -> bool {
        self.sign_out.is_some()
    }

    pub fn poll_account_join(&mut self, agent: &mut Agent, account: &Account) {
        if self.pending_account_join && !account.busy() {
            self.pending_account_join = false;
            if let Some(session) = account.session().zip(account.identity.as_ref().map(|id| id.id)) {
                agent.login(&self.code, Some(session));
            }
        }
    }

    pub fn cancel_account_join(&mut self, account: &mut Account) {
        if std::mem::take(&mut self.pending_account_join) {
            account.cancel();
        }
    }

    pub fn draw(&mut self, ui: &mut Ui, agent: &mut Agent, account: &mut Account) -> Option<Action> {
        configure(ui);
        let mut action = None;
        egui::ScrollArea::vertical().id_salt("organization-join").show(ui, |ui| {
            if button(ui, tr!("返回", "Back"), 84.0, false, true) {
                action = Some(Action::Back);
            }
            ui.add_space(12.0);
            title(ui, tr!("组织服务", "Organization"));
            if !agent.state.status.is_empty() {
                status(ui, &agent.state.status, !agent.state.online);
            }
            if agent.state.signed_in {
                self.code.clear();
                ui.label(text(account_name(&agent.state), 20, true));
                ui.label(text(&agent.state.settings.url, 15, false));
                if !agent.state.service_version.is_empty() {
                    let version = &agent.state.service_version;
                    ui.label(text(
                        tr!(format!("服务版本 v{version}"), format!("Service Version v{version}")),
                        15,
                        false,
                    ));
                }
                ui.separator();
                if let Some(origin) = management_console_origin(&agent.state) {
                    if button(ui, tr!("打开管理面板", "Open Management Console"), 190.0, false, true) {
                        ui.ctx().open_url(egui::OpenUrl::new_tab(format!(
                            "{origin}/api/v1/admin/console"
                        )));
                    }
                    help(ui, tr!(
                        "在浏览器中使用组织管理员的 GitHub 账号登录。管理权限由服务端验证。",
                        "Sign in with an organization administrator's GitHub account in your browser. The service verifies management permissions."
                    ));
                }
                self.device_profile(ui, agent);
                if button(ui, tr!("退出组织服务", "Leave Organization"), 144.0, false, !agent.state.busy) {
                    self.sign_out = Some(SignOut::Organization);
                }
            } else if let Some(challenge) = agent.state.challenge.as_ref() {
                self.device_settings = None;
                if device_code(ui, &challenge.user_code) {
                    agent.cancel_login();
                }
            } else if self.pending_account_join {
                status(ui, &account.status, false);
                if let Some(code) = account.code.as_deref() {
                    if device_code(ui, code) {
                        self.cancel_account_join(account);
                    }
                } else if button(ui, tr!("取消", "Cancel"), 92.0, false, true) {
                    self.cancel_account_join(account);
                }
            } else {
                ui.horizontal(|ui| {
                    ui.label(text(tr!("组织接入码", "Organization Join Code"), 16, true));
                    help(ui, tr!("接入码由组织管理员提供。GitHub 登录后，同一账号的设备会自动出现在首页。", "Get a join code from your organization administrator. Devices signed in with the same GitHub account appear on the home page."));
                });
                let width = ui.available_width().min(520.0);
                let field = paste_field(ui, "join-code", &mut self.code, tr!("粘贴组织接入码", "Paste the organization join code"), width, !agent.state.busy);
                let ready = !agent.state.busy && (!self.code.is_empty() || !agent.state.settings.url.is_empty());
                if !account.status.is_empty() && !account.busy() {
                    status(ui, &account.status, true);
                }
                if button(ui, tr!("接入组织服务", "Join Organization"), 190.0, true, ready)
                    || ready && submitted(ui, &field)
                {
                    let session = account.session().zip(account.identity.as_ref().map(|id| id.id));
                    let origin = if self.code.trim().is_empty() {
                        Some(agent.state.settings.url.clone())
                    } else {
                        rcremote::hub::parse_join_code(&self.code).ok().map(|(origin, _)| origin)
                    };
                    if session.is_none() && account.can_renew()
                        && origin.is_some_and(|origin| origin.starts_with("https://"))
                    {
                        account.start(ui.ctx());
                        self.pending_account_join = account.busy();
                    } else {
                        agent.login(&self.code, session);
                    }
                }
                if agent.state.legacy_login && ready
                    && button(ui, tr!("为旧版组织单独授权", "Authorize Legacy Organization"), 216.0, false, true)
                {
                    agent.login(&self.code, None);
                }
            }
        });
        action
    }

    fn device_profile(&mut self, ui: &mut Ui, agent: &mut Agent) {
        let settings = &agent.state.settings;
        let (original, draft) = self
            .device_settings
            .get_or_insert_with(|| (settings.clone(), settings.clone()));
        if original != settings {
            *original = settings.clone();
            *draft = settings.clone();
        }
        egui::CollapsingHeader::new(text(tr!("本机资料", "This Device’s Profile"), 17, true))
            .id_salt("device-profile")
            .show(ui, |ui| {
                for (id, label, field, limit) in [
                    ("profile-name", tr!("设备名称", "Device Name"), &mut draft.name, 64),
                    (
                        "profile-region",
                        tr!("设备地区（可选）", "Device Region (Optional)"),
                        &mut draft.region,
                        32,
                    ),
                ] {
                    let caption = ui.label(text(label, 15, true));
                    let id = ui.id().with(id);
                    ui.add(
                        egui::TextEdit::singleline(field)
                            .id(id)
                            .font(Face::Body.id(16))
                            .char_limit(limit)
                            .desired_width(ui.available_width().min(390.0)),
                    )
                    .labelled_by(caption.id);
                }
                #[cfg(windows)]
                if draft.can_host {
                    ui.checkbox(
                        &mut draft.allow_cross_account,
                        tr!(
                            "允许管理员授权的其他账号访问",
                            "Allow access from other accounts authorized by an administrator"
                        ),
                    );
                }
                if button(
                    ui,
                    tr!("保存本机资料", "Save Device Profile"),
                    140.0,
                    true,
                    draft != original && !agent.state.busy,
                ) {
                    agent.apply(draft.clone());
                }
            });
    }

    fn update_avatar(&mut self, ctx: &egui::Context, id: u64) {
        if self.avatar_id != id {
            self.avatar_id = id;
            self.avatar = None;
            self.avatar_result = (id != 0).then(|| {
                let (tx, rx) = mpsc::channel();
                let ctx = ctx.clone();
                std::thread::spawn(move || {
                    let _ = tx.send(fetch_avatar(id));
                    ctx.request_repaint();
                });
                rx
            });
        }
        if let Some(Ok(image)) = self.avatar_result.as_ref().map(mpsc::Receiver::try_recv) {
            self.avatar = image.map(|image| {
                ctx.load_texture("github-avatar", image, egui::TextureOptions::LINEAR)
            });
            self.avatar_result = None;
        }
    }
}

fn management_console_origin(state: &State) -> Option<String> {
    (state.signed_in && state.online && state.administrator)
        .then(|| rcremote::hub::service_url(&state.settings.url).ok())
        .flatten()
}

pub(super) fn connection_status(online: bool) -> &'static str {
    if online {
        tr!("组织服务在线", "Organization online")
    } else {
        tr!("正在重新连接组织服务", "Reconnecting to the organization")
    }
}

/// Account and organization events are queued as strings. Translate known
/// messages when drawn so a language change also updates notices already visible.
pub(super) fn localize_status(message: &str) -> Cow<'_, str> {
    if crate::locale::language() == crate::locale::Language::Chinese {
        return Cow::Borrowed(message);
    }
    let translated = match message {
        "无法读取本机 GitHub 账号，请重新登录" => "Could not read the saved GitHub account. Sign in again.",
        "此版本的 GitHub 登录尚未配置" => "GitHub sign-in is unavailable in this build.",
        "正在向 GitHub 请求验证码" => "Requesting a verification code from GitHub",
        "验证码已复制，等待 GitHub 授权" => "Verification code copied. Waiting for GitHub authorization.",
        "无法保存本机 GitHub 账号" => "Could not save the GitHub account on this device.",
        "GitHub 登录已中断，请重试" => "GitHub sign-in was interrupted. Try again.",
        "无法清除本机 GitHub 登录记录" => "Could not clear the saved GitHub sign-in.",
        "无法完成 GitHub 请求，请检查网络后重试" => "Could not reach GitHub. Check your connection and try again.",
        "GitHub 验证码已过期，请重新登录" => "The GitHub verification code expired. Sign in again.",
        "GitHub 返回了无效的验证码" => "GitHub returned an invalid verification code.",
        "GitHub 返回了无效的账号信息" => "GitHub returned invalid account details.",
        "已拒绝 GitHub 授权" => "GitHub authorization was denied.",
        "GitHub 登录失败，请重新尝试" => "GitHub sign-in failed. Try again.",
        "正在连接组织服务" => "Connecting to the organization",
        "无法初始化组织服务的 HTTPS 客户端" => "Could not initialize HTTPS for the organization service.",
        "正在连接设备" => "Connecting to device",
        "组织接入设置已保存" => "Organization settings saved",
        "已开启组织被控" => "Organization hosting enabled",
        "已关闭组织被控" => "Organization hosting disabled",
        "已取消登录" => "Sign-in canceled",
        "已退出组织服务" => "Left the organization",
        "已取消连接" => "Connection canceled",
        "已接入组织服务" => "Joined the organization",
        "设备离线或访问权限已撤销" => "Device offline or access revoked",
        "已断开远程会话" => "Remote session disconnected",
        "组织服务尚未连接" => "The organization service is disconnected.",
        "原连接已结束" => "The previous connection has ended.",
        "当前组织服务版本仅支持一个远程会话" => "This version of the organization service supports one remote session.",
        "远程会话数已达到上限" => "The remote session limit has been reached.",
        "更换组织服务前请先退出当前账号" | "切换组织服务前请先退出当前账号" => "Sign out before switching organizations.",
        "请输入管理员提供的组织接入码" => "Enter the join code provided by your organization administrator.",
        "无法连接组织服务，请核对组织接入码" => "Could not reach the organization service. Check the join code.",
        "组织接入码已失效或不匹配，请向管理员获取新码" => "The organization join code is invalid. Ask your administrator for a new one.",
        "组织服务返回了无效的 GitHub 登录地址" => "The organization service returned an invalid GitHub sign-in URL.",
        "等待 GitHub 授权" => "Waiting for GitHub authorization",
        "已登录，正在同步设备" => "Signed in. Syncing devices.",
        "登录已失效，请重新登录" => "The sign-in expired. Sign in again.",
        "无法连接组织服务" => "Could not connect to the organization service.",
        "连接超时" | "设备连接超时" => "Connection timed out",
        "设备授权已到期或已被撤销" => "Device authorization expired or was revoked.",
        "组织服务暂不可达，正在重试" => "Organization service unavailable. Retrying…",
        "组织服务失去连接" => "Connection to the organization service was lost.",
        "当前组织服务版本不支持切换连接方式" => "This version of the organization service does not support switching connection methods.",
        "组织服务已切换至仅支持单会话的版本" => "The organization service switched to a version that supports a single session.",
        "组织服务返回的线路与所选连接方式不符" => "The organization service returned a different connection method.",
        "组织服务返回的中继节点与所选节点不符" => "The organization service returned a different relay node.",
        "组织连接已结束" => "The organization connection has ended.",
        "无法连接组织服务，请核对地址和 HTTPS 证书" => "Could not reach the organization service. Check its address and HTTPS certificate.",
        "组织服务返回了无效响应，请核对客户端和服务端版本" => "The organization service returned an invalid response. Check the app and server versions.",
        "此 GitHub 账号没有组织接入权限" => "This GitHub account cannot join the organization.",
        "登录请求过多，请稍后重试" => "Too many sign-in requests. Try again later.",
        "组织服务暂时无法完成 GitHub 授权" => "The organization service could not complete GitHub authorization. Try again later.",
        _ => {
            if let Some((summary, detail)) = message.split_once(" / ") {
                let heading = match summary {
                    "无法读取组织接入配置" => "Could not read the organization settings",
                    "无法保存组织设置" => "Could not save organization settings",
                    "无法保存登录凭据" => "Could not save sign-in credentials",
                    "无法更新本机登录记录" => "Could not update the saved sign-in",
                    "组织服务请求失败" => "Organization service request failed",
                    _ => return Cow::Borrowed(message),
                };
                return Cow::Owned(format!("{heading} / {detail}"));
            }
            return Cow::Borrowed(message);
        }
    };
    Cow::Borrowed(translated)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeviceSession {
    Idle,
    Connecting,
    Connected,
    Recovering,
}

impl DeviceSession {
    pub fn from_session(session: Option<&super::session::Session>) -> Self {
        match session {
            None => Self::Idle,
            Some(s) if !s.opened() => Self::Connecting,
            Some(s) if s.connected() => Self::Connected,
            Some(_) => Self::Recovering,
        }
    }

    pub fn status(self) -> Option<&'static str> {
        match self {
            Self::Idle => None,
            Self::Connecting => Some(tr!("正在建立远程连接", "Connecting to device")),
            Self::Connected => Some(tr!("已建立远程连接", "Connected")),
            Self::Recovering => Some(tr!("正在恢复远程连接", "Reconnecting to device")),
        }
    }

    pub fn can_focus(self) -> bool {
        matches!(self, Self::Recovering)
    }
}

pub struct ListedDevice<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub device: Option<&'a Device>,
    pub waiting_for_login: bool,
    pub session: DeviceSession,
}

impl ListedDevice<'_> {
    pub fn availability(&self, online: bool) -> (&'static str, bool) {
        match self.device {
            None if self.waiting_for_login && online => (tr!("系统在线，等待 Windows 登录", "System online, waiting for Windows sign-in"), false),
            None => (tr!("等待设备同步", "Waiting for device sync"), false),
            Some(device) if device.protocol != rcremote::quic::VERSION => (tr!("协议不兼容", "Incompatible protocol"), false),
            Some(device) if !device.can_host => (tr!("仅主控", "Control only"), false),
            Some(_) if !online => (tr!("等待组织服务", "Waiting for organization"), false),
            Some(_) => (tr!("在线", "Online"), true),
        }
    }

    pub fn details(&self, status: &str) -> String {
        match self.device {
            Some(d) => format!("{status} · @{} · v{}", d.account, d.version),
            None => status.to_owned(),
        }
    }
}

pub fn dashboard(
    ui: &mut Ui,
    snapshot: &Snapshot,
    state: &State,
    code: &mut String,
    devices: &[ListedDevice<'_>],
) -> Option<Action> {
    configure(ui);
    ui.spacing_mut().interact_size.y = TOUCH;
    let bounds = ui.max_rect();
    if !apple() && bounds.width() < 450.0 {
        return column(ui, bounds, "organization-compact", |ui| {
            let device_action = dashboard_devices(ui, devices, state);
            ui.add_space(14.0);
            dashboard_access(ui, snapshot, state, code).or(device_action)
        });
    }
    let gap = if apple() { 28.0 } else { 24.0 };
    let usable = bounds.width() - gap;
    let device_width = if apple() {
        usable * 0.48
    } else {
        (usable * 0.57).min(usable - 214.0)
    };
    let split = bounds.left() + device_width;
    let left = egui::Rect::from_min_max(bounds.min, egui::pos2(split, bounds.bottom()));
    let right = egui::Rect::from_min_max(egui::pos2(split + gap, bounds.top()), bounds.max);
    ui.painter().vline(
        split + gap / 2.0,
        bounds.y_range(),
        egui::Stroke::new(1.0_f32, theme::color(theme::palette().rule)),
    );
    let device_action = column(ui, left, "organization-devices", |ui| {
        dashboard_devices(ui, devices, state)
    });
    column(ui, right, "organization-connect", |ui| {
        dashboard_access(ui, snapshot, state, code)
    })
    .or(device_action)
}

fn dashboard_devices(ui: &mut Ui, devices: &[ListedDevice<'_>], state: &State) -> Option<Action> {
    if apple() {
        dashboard_title(ui, tr!("我的设备", "My Devices"));
        status(ui, connection_status(state.online), !state.online);
    } else {
        title(ui, tr!("我的设备", "My Devices"));
        let fill = if state.online { theme::MINT } else { theme::AMBER };
        status_badge(ui, connection_status(state.online), fill, theme::INK);
    }
    if devices.is_empty() && state.online {
        ui.label(text(
            tr!(
                "使用同一 GitHub 账号接入的其他设备会显示在这里。",
                "Other devices signed in with the same GitHub account appear here."
            ),
            15,
            false,
        ));
    }
    let mut action = None;
    for row in devices {
        if let Some(next) = ui
            .push_id(row.id, |ui| {
                device_card::dashboard_device_row(ui, row, state)
            })
            .inner
        {
            action = Some(next);
        }
    }
    action
}

fn dashboard_access(
    ui: &mut Ui,
    snapshot: &Snapshot,
    state: &State,
    code: &mut String,
) -> Option<Action> {
    let mut action = None;
    let local_title = if apple() {
        tr!("本机远程访问", "This Device’s Remote Access")
    } else {
        tr!("本机远程访问", "Access This Device")
    };
    dashboard_title(ui, local_title);
    device_card::dashboard_control_banner(ui, snapshot);
    let width = ui.available_width();
    if cfg!(windows) {
        let response = control(
            ui,
            tr!("复制连接码", "Copy Code"),
            width,
            apple(),
            true,
            false,
            None,
        );
        if let Some(next) = copy_route::picker(ui, response, snapshot, state) {
            action = Some(next);
        }
    } else {
        if apple() || !snapshot.host_status.is_empty() {
            ui.label(text(&snapshot.host_status, 15, false));
        }
        #[cfg(target_os = "macos")]
        if snapshot.macos_host {
            let organization = mac_organization_host_labels(state);
            ui.horizontal_wrapped(|ui| {
                if button(
                    ui,
                    tr!("共享 Mac", "Share Mac"),
                    width.min(150.0),
                    false,
                    true,
                ) {
                    action = Some(Action::MacHost);
                }
                if let Some((label, _)) = organization {
                    if button(ui, label, width.min(250.0), false, !state.busy) {
                        action = Some(Action::ToggleMacOrganizationHost);
                    }
                }
            });
            if let Some((_, status)) = organization {
                ui.label(text(status, 14, false));
            }
        }
    }
    ui.add_space(12.0);
    ui.separator();
    dashboard_title(ui, tr!("通过连接码连接", "Connect with a Code"));
    let field = paste_field(
        ui,
        "dashboard-code",
        code,
        if apple() {
            tr!("粘贴设备连接码", "Paste a device connection code")
        } else {
            tr!("设备连接码", "Connection code")
        },
        width,
        !snapshot.connecting,
    );
    let mut input_type = None;
    let trimmed = code.trim();
    if trimmed.starts_with(rcremote::hub::JOIN_PREFIX) {
        input_type = Some(tr!("组织接入码", "Organization Join Code"));
    } else if rcremote::relay::is_invitation(trimmed) {
        input_type = Some(tr!("中继接入码", "Relay Join Code"));
    }
    if let Some(label) = input_type {
        ui.label(text(label, 15, true));
    } else if !snapshot.connecting {
        for line in &snapshot.preview {
            ui.label(text(line, 15, true));
        }
    }
    if snapshot.connecting {
        let width = if apple() { 125.0 } else { width };
        if button(ui, tr!("取消连接", "Cancel Connection"), width, true, true) {
            action = Some(Action::Cancel);
        }
    } else {
        let label = if input_type.is_some() {
            tr!("接入", "Join")
        } else {
            tr!("连接", "Connect")
        };
        let ready = !trimmed.is_empty();
        if button(ui, label, if apple() { 92.0 } else { width }, true, ready)
            || ready && submitted(ui, &field)
        {
            action = Some(Action::Connect);
        }
    }
    action
}

#[cfg(target_os = "macos")]
pub(super) fn mac_organization_host_labels(state: &State) -> Option<(&'static str, &'static str)> {
    if !state.signed_in {
        return None;
    }
    let enabled = state.settings.can_host;
    let status = if state.mac_host_active {
        tr!("正在接受组织设备控制", "An organization device is connected")
    } else if enabled && !state.mac_host_available {
        tr!("等待 macOS 共享权限", "Waiting for macOS sharing permissions")
    } else if !enabled {
        tr!("开启后，同一 GitHub 账号的设备可以连接这台 Mac。", "Enable hosting to let devices signed in to the same GitHub account connect to this Mac.")
    } else {
        tr!("同一 GitHub 账号的设备可以连接这台 Mac。", "Devices signed in to the same GitHub account can connect to this Mac.")
    };
    let label = if enabled {
        tr!("关闭组织被控", "Stop Organization Hosting")
    } else {
        tr!("开启组织被控", "Enable Organization Hosting")
    };
    Some((label, status))
}

fn column<R>(
    ui: &mut Ui,
    rect: egui::Rect,
    id: &'static str,
    draw: impl FnOnce(&mut Ui) -> R,
) -> R {
    ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
        ui.set_clip_rect(ui.clip_rect().intersect(rect));
        egui::ScrollArea::vertical()
            .id_salt(id)
            .show(ui, draw)
            .inner
    })
    .inner
}

fn dashboard_title(ui: &mut Ui, heading: &str) {
    if apple() && ui.available_width() >= 300.0 {
        title(ui, heading);
    } else {
        ui.label(text(heading, 22, true));
    }
}

#[path = "device_card.rs"]
pub(super) mod device_card;
pub(super) use device_card::{control_banner, device_row, UpdateConfirmation};

fn account_name(state: &State) -> &str {
    if !state.display_name.is_empty() {
        &state.display_name
    } else if !state.account.is_empty() {
        &state.account
    } else {
        tr!("GitHub 账号", "GitHub Account")
    }
}

fn account_label<'a>(state: &'a State, personal: Option<&'a Identity>) -> Option<(&'a str, &'a str, u64)> {
    if let Some(account) = personal {
        Some((account.display_name(), &account.login, account.id))
    } else {
        state.signed_in.then(|| (account_name(state), state.account.as_str(), state.github_id))
    }
}

pub fn open_github(ctx: &egui::Context, code: &str) {
    ctx.copy_text(code.to_owned());
    ctx.open_url(egui::OpenUrl::new_tab(VERIFY_URL));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_dashboard_keeps_targets_and_device_version_visible() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        theme::load_fonts(&ctx);
        let mut hub = Agent::isolated();
        hub.state.online = true;
        let device = Device {
            host_epoch: None,
            id: "desk".into(),
            name: "上海设计教室 · 三楼主机 · 长设备名称".into(),
            account: "long-organization-account-name".into(),
            version: "1.8.1-rc.12".into(),
            protocol: rcremote::quic::VERSION,
            can_host: true,
        };
        let row = ListedDevice {
            id: &device.id,
            name: &device.name,
            device: Some(&device),
            session: DeviceSession::Idle,
            waiting_for_login: false,
        };
        let screen = theme::rc(0, 0, 560, 400);
        let snapshot = Snapshot::default();
        let layout = super::super::layout::Layout::for_style(
            screen,
            96,
            &snapshot,
            theme::ThemeStyle::Endfield,
        );
        let body = theme::rc(28, layout.header.bottom + theme::STRIP_H + 24, 532, 382).rect();
        let frame = |time, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen.rect()),
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ctx, |ui| {
                            ui.scope_builder(egui::UiBuilder::new().max_rect(body), |ui| {
                                dashboard(
                                    ui,
                                    &snapshot,
                                    &hub.state,
                                    &mut "test".into(),
                                    std::slice::from_ref(&row),
                                );
                            });
                        });
                },
            )
        };
        frame(0.0, vec![]);
        let out = frame(0.1, vec![]);
        let tree = out.platform_output.accesskit_update.as_ref().unwrap();
        let mut targets = Vec::new();
        for (_, node) in &tree.nodes {
            if node.role() == egui::accesskit::Role::Button {
                let bounds = node.bounds().unwrap();
                let rect = egui::Rect::from_min_max(
                    egui::pos2(bounds.x0 as f32, bounds.y0 as f32),
                    egui::pos2(bounds.x1 as f32, bounds.y1 as f32),
                );
                assert!(
                    rect.height() >= TOUCH && body.contains_rect(rect),
                    "{:?} {rect:?}",
                    node.label()
                );
                assert!(targets
                    .iter()
                    .all(|other| !rect.intersect(*other).is_positive()));
                targets.push(rect);
            }
        }
        assert!(targets.len() >= 3, "device, paste and code-connect actions");
        for label in ["在线 · v1.8.1-rc.12", "@long-organization-account-name"] {
            assert!(
                out.shapes.iter().any(|s| matches!(&s.shape,
                egui::Shape::Text(t) if t.galley.text() == label && !t.galley.elided
                    && s.clip_rect.contains_rect(t.visual_bounding_rect())
                    && body.contains_rect(t.visual_bounding_rect()))),
                "{label}"
            );
        }
    }

    #[test]
    fn anonymous_title_bar_opens_the_menu_from_its_edge_at_minimum_size() {
        let ctx = egui::Context::default();
        theme::load_fonts(&ctx);
        let agent = Agent::isolated();
        let state = &agent.state;
        let mut page = Page::default();
        let mut styles = theme::NativeStyles::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(560.0, 400.0));
        let mut frame = |events| {
            let mut action = None;
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    styles.sync(ctx);
                    let w = Page::account_width(ctx, state, None, 160.0);
                    let header =
                        super::super::layout::Layout::new(theme::rc(0, 0, 560, 400), 96, &Snapshot::default())
                            .header;
                    let slot = egui::Rect::from_min_size(
                        egui::pos2(533.0 - w, (header.bottom as f32 - 37.0) / 2.0),
                        egui::vec2(w, 37.0),
                    );
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ctx, |ui| {
                            ui.scope_builder(egui::UiBuilder::new().max_rect(slot), |ui| {
                                action = page.account(ui, state, None, w);
                            });
                        });
                },
            );
            (output, action)
        };
        let (output, _) = frame(vec![]);
        let label_clip = |output: &egui::FullOutput, label: &str| {
            output.shapes.iter().find_map(|shape| match &shape.shape {
                egui::Shape::Text(t) if t.galley.text() == label => Some(shape.clip_rect),
                _ => None,
            })
        };
        let menu = label_clip(&output, "菜单").unwrap();
        let login = label_clip(&output, "登录").unwrap();
        assert!(login.right() < menu.left());
        assert_eq!(menu.height(), TOUCH);
        assert_eq!(login.height(), TOUCH);
        assert!(screen.contains_rect(menu) && screen.contains_rect(login));
        let at = egui::pos2(menu.right() - 1.0, menu.top() + 1.0);
        let click = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        assert!(frame(vec![egui::Event::PointerMoved(at), click(true)])
            .1
            .is_none());
        assert!(frame(vec![click(false)]).1.is_none());
        let (menu, _) = frame(vec![]);
        let join = label_clip(&menu, "接入组织服务").expect("menu opened");
        let settings = label_clip(&menu, "设置").unwrap();
        assert!(join.bottom() <= settings.top() && screen.contains_rect(settings));
        assert!(join.height() >= TOUCH && settings.height() >= TOUCH);
    }

    #[test]
    fn account_chip_fits_short_names_and_truncates_long_names() {
        let ctx = egui::Context::default();
        theme::load_fonts(&ctx);
        let mut agent = Agent::new(Default::default());
        agent.state.signed_in = false;
        let mut identity = Identity { id: 0, login: "A".into(), name: None };
        let _ = ctx.run(Default::default(), |ctx| {
            let short = Page::account_width(ctx, &agent.state, Some(&identity), 160.0);
            assert!(short < 90.0);
            identity.name = Some("A very long GitHub display name for a narrow window".into());
            let long = Page::account_width(ctx, &agent.state, Some(&identity), 160.0);
            assert_eq!(long, 160.0);
            egui::CentralPanel::default().show(ctx, |ui| {
                let response = control(ui, identity.display_name(), long, false, true, true, Some((None, "A")));
                assert_eq!(response.rect.width(), long);
            });
        });
        let output = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                control(ui, identity.display_name(), 160.0, false, true, true, Some((None, "A")));
            });
        });
        assert!(output.shapes.iter().any(|shape| {
            matches!(&shape.shape, egui::Shape::Text(text) if text.galley.elided)
        }));
    }

    #[test]
    fn account_menu_offers_sign_in_only_without_a_github_identity() {
        let mut state = State {
            settings: Settings {
                url: String::new(),
                name: String::new(),
                region: String::new(),
                can_host: false,
                allow_cross_account: false,
            },
            #[cfg(target_os = "macos")]
            mac_host_available: false,
            #[cfg(target_os = "macos")]
            mac_host_active: false,
            signed_in: false,
            administrator: false,
            account: "org-user".into(),
            display_name: "Organization User".into(),
            github_id: 0,
            service_version: String::new(),
            local_device_id: None,
            online: false,
            busy: false,
            connecting: false,
            challenge: None,
            legacy_login: false,
            devices: Vec::new(),
            boot_devices: Vec::new(),
            controlled_devices: vec![], update_devices: vec![], update_status: Default::default(),
            relay_presets: None,
            multi_session: false,
            status: String::new(),
        };
        state.settings.url = "https://organization.example".into();
        for signed_in in [false, true] {
            for online in [false, true] {
                for administrator in [false, true] {
                    state.signed_in = signed_in;
                    state.online = online;
                    state.administrator = administrator;
                    assert_eq!(management_console_origin(&state).is_some(),
                        signed_in && online && administrator);
                }
            }
        }
        state.online = false;
        state.administrator = false;
        state.settings.url.clear();
        let personal = Identity {
            id: 0,
            login: "personal-user".into(),
            name: None,
        };

        for (joined, identity) in [
            (false, None),
            (true, None),
            (false, Some(&personal)),
            (true, Some(&personal)),
        ] {
            state.signed_in = joined;
            let signed_in = joined || identity.is_some();
            let ctx = egui::Context::default();
            theme::load_fonts(&ctx);
            let mut page = Page::default();
            let mut render = |seconds| {
                let input = egui::RawInput {
                    time: Some(seconds),
                    ..Default::default()
                };
                ctx.run(input, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        if signed_in {
                            ui.memory_mut(|memory| memory.open_popup(Page::popup_id()));
                        }
                        assert!(page.account(ui, &state, identity, 220.0).is_none());
                    });
                })
            };
            let _ = render(0.0);
            let output = render(1.0);
            let shows = |label: &str| {
                output.shapes.iter().any(|shape| {
                    matches!(&shape.shape, egui::Shape::Text(text) if text.galley.text() == label)
                })
            };
            assert_eq!(shows("登录"), !signed_in);
            assert!(!shows("登录个人 GitHub 账号"));
            assert_eq!(shows("退出登录"), signed_in);
            if signed_in {
                assert!(shows(if joined { "组织服务" } else { "接入组织服务" }));
            }
        }
    }

    #[test]
    fn github_code_is_copied_before_opening_the_authorization_page() {
        let ctx = egui::Context::default();
        let output = ctx.run(Default::default(), |ctx| open_github(ctx, "WXYZ-1234"));
        assert!(matches!(
            output.platform_output.commands.as_slice(),
            [egui::OutputCommand::CopyText(code), egui::OutputCommand::OpenUrl(page)]
                if code == "WXYZ-1234" && page.url == VERIFY_URL
        ));
    }

    #[test]
    fn closing_sign_out_confirmation_does_not_log_out() {
        let ctx = egui::Context::default();
        theme::load_fonts(&ctx);
        let mut page = Page { sign_out: Some(SignOut::Account), ..Default::default() };
        let _ = ctx.run(Default::default(), |ctx| {
            assert!(page.confirm_logout(ctx, true).is_none());
        });
        assert!(page.confirming_logout());
        let input = egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| assert!(page.confirm_logout(ctx, true).is_none()));
        assert!(!page.confirming_logout());
    }
}

fn device_code(ui: &mut Ui, code: &str) -> bool {
    ui.label(text(tr!("在 GitHub 粘贴验证码", "Paste the verification code on GitHub"), 16, true));
    ui.label(RichText::new(code).font(Face::Field.id(29)));
    ui.horizontal_wrapped(|ui| {
        if button(ui, tr!("打开 GitHub", "Open GitHub"), 140.0, true, true) {
            open_github(ui.ctx(), code);
        }
        if button(ui, tr!("复制验证码", "Copy Code"), 130.0, false, true) {
            ui.ctx().copy_text(code.to_owned());
        }
        button(ui, tr!("取消登录", "Cancel Sign-In"), 116.0, false, true)
    }).inner
}

fn configure(ui: &mut Ui) {
    let pal = theme::palette();
    ui.spacing_mut().item_spacing = egui::vec2(8.0, 9.0);
    ui.visuals_mut().override_text_color = Some(theme::color(pal.ink));
    ui.visuals_mut().extreme_bg_color = theme::color(pal.panel);
    ui.visuals_mut().selection.bg_fill = theme::color(pal.accent);
    ui.visuals_mut().selection.stroke.color = theme::color(pal.on_accent);
    ui.visuals_mut().widgets.noninteractive.bg_stroke.color = theme::color(pal.rule);
}

fn configure_popup(ui: &mut Ui, pal: theme::Palette) {
    let visuals = ui.visuals_mut();
    visuals.window_fill = theme::color(pal.panel);
    visuals.window_stroke = egui::Stroke::new(1.0_f32, theme::color(pal.rule));
    if !apple() {
        visuals.menu_corner_radius = egui::CornerRadius::ZERO;
        visuals.popup_shadow = egui::epaint::Shadow::NONE;
    }
}

fn text(value: impl Into<String>, size: i32, bold: bool) -> RichText {
    RichText::new(value).font(if bold { Face::Bold } else { Face::Body }.id(size))
}

fn title(ui: &mut Ui, title: &str) {
    ui.label(text(title, if apple() { 26 } else { 28 }, true));
    ui.add_space(4.0);
}

fn help(ui: &mut Ui, message: &str) {
    let (rect, r) = ui.allocate_exact_size(egui::Vec2::splat(TOUCH), egui::Sense::click());
    r.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            true,
            tr!("组织接入码说明", "About organization join codes"),
        )
    });
    let active = r.hovered() || r.has_focus();
    let t =
        ui.ctx()
            .animate_bool_with_time(r.id, active, ui.ctx().style().animation_time.min(0.12));
    theme::info_icon(
        ui.painter(),
        rect.center(),
        10.0 + t - f32::from(r.is_pointer_button_down_on()),
        active,
        theme::palette(),
    );
    if r.clicked() {
        r.request_focus();
    }
    if active || r.clicked() {
        r.show_tooltip_ui(|ui| {
            ui.set_max_width(300.0);
            ui.label(text(message, 15, false));
        });
    }
}

fn status_badge(ui: &mut Ui, message: &str, fill: u32, ink: u32) {
    egui::Frame::NONE
        .inner_margin(egui::Margin::symmetric(10, 5))
        .fill(theme::color(fill))
        .show(ui, |ui| {
            ui.label(text(message, 15, true).color(theme::color(ink)));
        });
}

fn status(ui: &mut Ui, message: &str, highlighted: bool) {
    let pal = theme::palette();
    let message = localize_status(message);
    if !apple() {
        let (fill, ink) = if highlighted { (theme::AMBER, theme::INK) } else { (pal.link_surface(), pal.link()) };
        status_badge(ui, &message, fill, ink);
        return;
    }
    egui::Frame::NONE
        .corner_radius(8)
        .fill(theme::color(if highlighted {
            pal.accent
        } else {
            pal.chip
        }))
        .inner_margin(8)
        .show(ui, |ui| {
            ui.label(text(message, 16, true).color(theme::color(if highlighted {
                pal.on_accent
            } else {
                pal.ink
            })));
        });
}

fn code_field(
    ui: &mut Ui,
    id: &'static str,
    code: &mut String,
    hint: &str,
    width: f32,
    enabled: bool,
) -> egui::Response {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 44.0), egui::Sense::hover());
    let pal = theme::palette();
    let radius = if apple() { 10.0 } else { 0.0 };
    ui.painter()
        .rect_filled(rect, radius, theme::color(pal.panel));
    let edit = egui::TextEdit::singleline(code)
        .id(ui.id().with(id))
        .font(Face::Body.id(16))
        .hint_text(hint)
        .password(true)
        .char_limit(768)
        .min_size(rect.size())
        .frame(false)
        .margin(egui::Margin::symmetric(10, 0))
        .vertical_align(egui::Align::Center)
        .interactive(enabled && ui.is_enabled());
    let response = ui.put(rect, edit);
    ui.painter().rect_stroke(
        rect,
        radius,
        egui::Stroke::new(
            if response.has_focus() { 2.0_f32 } else { 1.0 },
            theme::color(
                if apple()
                    && (response.has_focus()
                        || response.hovered()
                        || response.is_pointer_button_down_on())
                    && enabled
                {
                    pal.trace
                } else if response.has_focus() || !apple() && enabled {
                    pal.ink
                } else {
                    pal.rule
                },
            ),
        ),
        egui::StrokeKind::Inside,
    );
    response
}

fn paste_field(
    ui: &mut Ui,
    id: &'static str,
    code: &mut String,
    hint: &str,
    width: f32,
    enabled: bool,
) -> egui::Response {
    let paste_width = if apple() { 72.0 } else { 68.0 };
    let gap = ui.spacing().item_spacing.x;
    if !apple() && width < 150.0 {
        let field = code_field(ui, id, code, hint, width, enabled);
        paste_button(ui, &field, paste_width, enabled);
        return field;
    }
    ui.horizontal(|ui| {
        let field_width = if apple() {
            (width - 80.0).max(72.0)
        } else {
            width - paste_width - gap
        };
        let field = code_field(ui, id, code, hint, field_width, enabled);
        paste_button(ui, &field, paste_width, enabled);
        field
    })
    .inner
}

fn paste_button(ui: &mut Ui, field: &egui::Response, width: f32, enabled: bool) {
    if button(ui, tr!("粘贴", "Paste"), width, false, enabled) {
        field.request_focus();
        ui.ctx()
            .send_viewport_cmd(egui::ViewportCommand::RequestPaste);
    }
}

fn submitted(ui: &Ui, field: &egui::Response) -> bool {
    ui.is_enabled() && field.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter))
}

fn button(ui: &mut Ui, label: &str, width: f32, primary: bool, enabled: bool) -> bool {
    control(ui, label, width, primary, enabled, false, None).clicked()
}

fn cut_face(rect: egui::Rect, cut: f32, fill: Color32, stroke: egui::Stroke) -> egui::Shape {
    let cut = cut.min(rect.width() / 3.0).min(rect.height() / 3.0);
    egui::Shape::convex_polygon(
        vec![
            rect.left_top(),
            rect.right_top(),
            rect.right_bottom() - egui::vec2(0.0, cut),
            rect.right_bottom() - egui::vec2(cut, 0.0),
            rect.left_bottom(),
        ],
        fill,
        stroke,
    )
}

fn control(
    ui: &mut Ui,
    label: &str,
    width: f32,
    primary: bool,
    enabled: bool,
    bar: bool,
    avatar: Option<(Option<&egui::TextureHandle>, &str)>,
) -> egui::Response {
    let pal = theme::palette();
    let enabled = enabled && ui.is_enabled();
    let primary = primary && enabled;
    let apple = apple();
    let width = width
        .min(ui.available_width())
        .max(if apple { TOUCH } else { 0.0 });
    let inset = if width < 100.0 { 4.0 } else { 10.0 };
    let wrapping_label = (!apple && !bar).then(|| {
        ui.painter().layout(
            label.to_owned(),
            Face::Bold.id(15),
            Color32::PLACEHOLDER,
            (width - 2.0 * inset).max(1.0),
        )
    });
    let height = if apple || bar {
        TOUCH
    } else {
        ui.spacing().interact_size.y.max(36.0)
    };
    let height = wrapping_label
        .as_ref()
        .map_or(height, |label| height.max(label.size().y + 12.0));
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(width, height),
        if enabled {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        },
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
    let fill = theme::color(if primary {
        pal.accent
    } else if bar {
        pal.bar_chip
    } else if apple || !enabled {
        pal.chip
    } else {
        pal.link_surface()
    });
    let ink = theme::color(if primary {
        pal.on_accent
    } else if bar {
        pal.bar_ink
    } else if !enabled {
        pal.ink2
    } else if !apple {
        pal.link()
    } else {
        pal.ink
    });
    let (rect, ink) = if apple {
        let travel = ui.ctx().animate_bool_with_time(
            response.id.with("travel"),
            enabled && response.is_pointer_button_down_on(),
            ui.ctx().style().animation_time.min(0.075),
        );
        let rect = rect.shrink(1.2 * travel).translate(egui::vec2(0.0, travel));
        paint_apple_face(ui, &response, rect, fill, enabled, primary, pal);
        (rect, ink)
    } else {
        let pressed =
            enabled && response.is_pointer_button_down_on() && response.contains_pointer();
        let (surface, foreground) = if pressed { (ink, fill) } else { (fill, ink) };
        let edge = if primary || pressed {
            ink
        } else if enabled {
            fill.lerp_to_gamma(ink, 0.65)
        } else {
            theme::color(pal.rule)
        };
        ui.painter().add(cut_face(
            rect.shrink(0.5),
            8.0,
            surface,
            egui::Stroke::new(1.0_f32, edge),
        ));
        let progress = ui.ctx().animate_bool_with_time(
            response.id.with("hover-rule"),
            enabled && response.hovered(),
            ui.ctx().style().animation_time.min(0.10),
        );
        if enabled && response.has_focus() {
            ui.painter().add(cut_face(
                rect.shrink(3.0),
                6.0,
                Color32::TRANSPARENT,
                egui::Stroke::new(1.5_f32, foreground),
            ));
        } else if enabled && progress > 0.0 && rect.width() >= 24.0 {
            let x = rect.left() + 7.0;
            ui.painter().hline(
                x..=x + (rect.width() - 22.0) * progress,
                rect.bottom() - 4.0,
                egui::Stroke::new(2.0_f32, foreground),
            );
        }
        (rect, foreground)
    };
    if let Some((texture, account)) = avatar {
        let at = egui::Rect::from_center_size(
            egui::pos2(
                rect.left() + ACCOUNT_PADDING + AVATAR_SIZE / 2.0,
                rect.center().y,
            ),
            egui::Vec2::splat(AVATAR_SIZE),
        );
        if let Some(texture) = texture {
            if apple {
                egui::Image::new((texture.id(), at.size()))
                    .corner_radius(12)
                    .paint_at(ui, at);
            } else {
                ui.painter().image(
                    texture.id(),
                    at,
                    egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
        } else {
            let (background, letter) = if apple {
                (theme::color(pal.accent), theme::color(pal.on_accent))
            } else {
                (theme::color(pal.bar_ink), theme::color(pal.bar))
            };
            ui.painter()
                .rect_filled(at, if apple { 12.0 } else { 0.0 }, background);
            ui.painter().text(
                at.center(),
                egui::Align2::CENTER_CENTER,
                account.chars().next().unwrap_or('G').to_ascii_uppercase(),
                Face::Bold.id(14),
                letter,
            );
        }
        let caret = if apple { 0.0 } else { ACCOUNT_CARET_SPACE };
        let label_width = (rect.width() - ACCOUNT_NAME_OFFSET - ACCOUNT_PADDING - caret).max(0.0);
        let mut job =
            egui::text::LayoutJob::simple_singleline(label.into(), Face::Bold.id(15), ink);
        job.wrap = egui::text::TextWrapping::truncate_at_width(label_width);
        let name = ui.painter().layout_job(job);
        let elided = name.elided;
        let pos = egui::pos2(
            rect.left() + ACCOUNT_NAME_OFFSET,
            rect.center().y - name.size().y / 2.0,
        );
        ui.painter().with_clip_rect(rect).galley(pos, name, ink);
        return if elided {
            response.on_hover_text(label)
        } else {
            response
        };
    }
    let label_area = rect.shrink2(egui::vec2(inset, 0.0));
    let painter = ui.painter().with_clip_rect(label_area);
    if let Some(label) = wrapping_label {
        painter.galley(label_area.center() - label.size() / 2.0, label, ink);
    } else {
        painter.text(
            label_area.center(),
            egui::Align2::CENTER_CENTER,
            label,
            Face::Bold.id(15),
            ink,
        );
    }
    response
}

fn paint_apple_face(
    ui: &Ui,
    response: &egui::Response,
    rect: egui::Rect,
    fill: Color32,
    enabled: bool,
    primary: bool,
    pal: theme::Palette,
) {
    let pressed = enabled && response.is_pointer_button_down_on();
    let hover = enabled && response.hovered();
    let focus = enabled && response.has_focus();
    let face = rect.shrink(if pressed { 2.0 } else { 0.0 });
    let fill = if pressed {
        fill.lerp_to_gamma(theme::color(pal.ink), 0.15)
    } else if hover {
        fill.lerp_to_gamma(
            theme::color(if primary { pal.on_accent } else { pal.accent }),
            0.1,
        )
    } else {
        fill
    };
    ui.painter().rect(
        face,
        12,
        fill,
        egui::Stroke::new(
            1.0_f32,
            theme::color(if hover || focus {
                pal.trace
            } else if primary {
                pal.accent
            } else {
                pal.rule
            }),
        ),
        egui::StrokeKind::Inside,
    );
    if focus {
        ui.painter().rect_stroke(
            rect.shrink(1.0),
            12,
            egui::Stroke::new(2.0_f32, theme::color(pal.trace)),
            egui::StrokeKind::Inside,
        );
    }
}

fn fetch_avatar(id: u64) -> Option<egui::ColorImage> {
    let http = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()?;
    let response = http
        .get(format!("https://avatars.githubusercontent.com/u/{id}?s=64"))
        .send()
        .ok()?
        .error_for_status()
        .ok()?;
    let mut bytes = Vec::new();
    response.take(512 * 1024).read_to_end(&mut bytes).ok()?;
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(256);
    limits.max_image_height = Some(256);
    reader.limits(limits);
    let image = reader.decode().ok()?.to_rgba8();
    Some(egui::ColorImage::from_rgba_unmultiplied(
        [image.width() as usize, image.height() as usize],
        image.as_raw(),
    ))
}
