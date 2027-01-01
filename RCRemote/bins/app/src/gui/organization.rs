use super::dropdown::{self, Icon};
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
const TOUCH: f32 = super::layout::TOUCH as f32;

pub enum Action {
    Back,
    Settings,
    Join,
    Manage,
    Login,
    Logout(SignOut),
    Connect,
    Cancel,
    OpenDevice(String),
    UpdateDevice(String),
    ManageDevice(String, bool),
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
        let anonymous_width = 64.0 + 6.0 + TOUCH;
        account_label(state, identity).map_or(anonymous_width, |(name, _, _)| {
            let text = ctx.fonts(|fonts| {
                fonts.layout_no_wrap(name.into(), Face::Bold.id(15), Color32::WHITE)
            });
            (text.size().x.ceil() + ACCOUNT_NAME_OFFSET + ACCOUNT_PADDING).min(limit.max(106.0))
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
            return ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
                self.account_menu(ui, state, identity, width)
            }).inner;
        }
        self.account_menu(ui, state, identity, width)
    }

    fn account_menu(&mut self, ui: &mut Ui, state: &State, identity: Option<&Identity>, width: f32) -> Option<Action> {
        let identity_label = account_label(state, identity);
        self.update_avatar(ui.ctx(), identity_label.map_or(0, |(_, _, id)| id));
        let response = if let Some((name, username, _)) = identity_label {
            control(ui, name, width, false, true, true, Some((self.avatar.as_ref(), username)))
        } else {
            let (login, menu) = ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let login = control(ui, tr!("登录", "Sign In"), 64.0, false, !Self::menu_open(ui.ctx()), true, None);
                let menu_label = tr!("组织服务和设置", "Organization and Settings");
                let menu = control(ui, "⋯", TOUCH, false, true, true, None)
                    .on_hover_text(menu_label);
                menu.widget_info(|| egui::WidgetInfo::labeled(
                    egui::WidgetType::Button, ui.is_enabled(), menu_label,
                ));
                (login, menu)
            }).inner;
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
        if response.clicked() {
            response.request_focus();
            ui.memory_mut(|memory| memory.toggle_popup(popup));
        }
        if Self::menu_open(ui.ctx())
            && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            ui.memory_mut(|memory| memory.close_popup());
            response.request_focus();
            return None;
        }
        let mut anchor = response.clone();
        anchor.rect.min.x = anchor.rect.right() - width.max(256.0);
        let action = dropdown::popup(
            ui,
            popup,
            &anchor,
            egui::AboveOrBelow::Below,
            |ui| {
                let mut action = None;
                if let Some((_, username, id)) = identity_label {
                    ui.add(egui::Label::new(text(format!("@{username}"), 15, true)).truncate());
                    if state.signed_in && state.github_id != id {
                        let account = &state.account;
                        let label = tr!(
                            format!("组织账号 @{account}"),
                            format!("Organization account @{account}")
                        );
                        ui.add(egui::Label::new(text(label, 15, false)).truncate());
                    }
                    ui.separator();
                }
                let label = if state.signed_in {
                    tr!("组织服务", "Organization")
                } else {
                    tr!("接入组织服务", "Join Organization")
                };
                if dropdown::item(ui, Icon::Network, label, true, false).clicked() {
                    action = Some(Action::Join);
                }
                if management_origin(state).is_some()
                    && dropdown::item(
                        ui,
                        Icon::People,
                        tr!("组织管理", "Organization Management"),
                        true,
                        false,
                    )
                    .clicked()
                {
                    action = Some(Action::Manage);
                }
                if dropdown::item(ui, Icon::Settings, tr!("设置", "Settings"), true, false).clicked() {
                    action = Some(Action::Settings);
                }
                if identity_label.is_some()
                    && dropdown::item(
                        ui,
                        Icon::SignOut,
                        tr!("退出登录", "Sign Out"),
                        !state.busy,
                        true,
                    )
                    .clicked()
                {
                    self.sign_out = Some(SignOut::Account);
                }
                action
            },
        )
        .flatten();
        if action.is_some() || self.sign_out.is_some() {
            ui.memory_mut(|memory| memory.close_popup());
            if self.sign_out.is_none() {
                response.request_focus();
            }
        }
        action
    }

    pub fn draw_login(&mut self, ui: &mut Ui, account: &mut Account) -> Option<Action> {
        configure(ui);
        let mut action = None;
        egui::ScrollArea::vertical()
            .id_salt("github-login")
            .show(ui, |ui| {
                if page_heading(ui, tr!("GitHub 登录", "GitHub Sign-In"), 474.0) {
                    action = Some(Action::Back);
                }
                if !account.status.is_empty() {
                    status(ui, &account.status);
                }
                if account.code.is_some() || !account.busy() {
                    surface(16).show(ui, |ui| {
                        ui.set_width(ui.available_width().min(440.0));
                        if let Some(code) = account.code.as_deref() {
                            if device_code(ui, code) {
                                action = Some(Action::Back);
                            }
                        } else if button(
                            ui,
                            tr!("使用 GitHub 登录", "Sign In with GitHub"),
                            ui.available_width(),
                            true,
                            true,
                        ) {
                            account.start(ui.ctx());
                        }
                    });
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
        let frame = surface(20).corner_radius(20);
        let modal = egui::Modal::new(egui::Id::new("confirm-sign-out"))
            .frame(frame)
            .show(ctx, |ui| {
                configure(ui);
                ui.set_width(360.0_f32.min(ctx.screen_rect().width() - 64.0).max(0.0));
                ui.label(text(title, 20, true));
                if matches!(scope, SignOut::Organization) {
                    ui.label(text(tr!("本机立即退出，个人 GitHub 登录保留。", "This device leaves immediately. Your personal GitHub sign-in stays active."), 15, false));
                } else if joined {
                    ui.label(text(tr!("本机将从组织设备列表下线。", "This device will go offline in the organization’s device list."), 15, false));
                }
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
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

    pub fn draw(
        &mut self,
        ui: &mut Ui,
        agent: &mut Agent,
        account: &mut Account,
    ) -> Option<Action> {
        configure(ui);
        let mut action = None;
        egui::ScrollArea::vertical()
            .id_salt("organization-join")
            .show(ui, |ui| {
                if page_heading(ui, tr!("组织服务", "Organization"), 554.0) {
                    action = Some(Action::Back);
                }
                profile_status(ui, &agent.state);
                if agent.state.signed_in {
                    self.code.clear();
                    surface(16).show(ui, |ui| {
                        ui.set_width(ui.available_width().min(520.0));
                        ui.label(text(account_name(&agent.state), 20, true));
                        ui.add(
                            egui::Label::new(text(&agent.state.settings.url, 15, false))
                                .wrap()
                                .selectable(true),
                        );
                        let connection = if agent.state.online {
                            tr!("已连接组织服务", "Connected to organization")
                        } else if agent.state.connection_failed {
                            tr!("组织服务连接失败", "Organization service unreachable")
                        } else {
                            tr!("等待组织服务", "Waiting for organization")
                        };
                        ui.label(
                            text(connection, 15, false).color(theme::color(theme::palette().ink2)),
                        );
                        if !agent.state.service_version.is_empty() {
                            let version = &agent.state.service_version;
                            ui.label(
                                text(
                                    tr!(
                                        format!("服务版本 v{version}"),
                                        format!("Service Version v{version}")
                                    ),
                                    15,
                                    false,
                                )
                                .color(theme::color(theme::palette().ink2)),
                            );
                        }
                        if management_origin(&agent.state).is_some()
                            && button(
                                ui,
                                tr!("组织管理", "Organization Management"),
                                220.0,
                                false,
                                true,
                            )
                        {
                            action = Some(Action::Manage);
                        }
                    });
                    surface(16).show(ui, |ui| {
                        ui.set_width(ui.available_width().min(520.0));
                        self.device_profile(ui, agent);
                    });
                    if button(
                        ui,
                        tr!("退出组织服务", "Leave Organization"),
                        168.0,
                        false,
                        !agent.state.busy,
                    ) {
                        self.sign_out = Some(SignOut::Organization);
                    }
                } else if let Some(challenge) = agent.state.challenge.as_ref() {
                    self.device_settings = None;
                    if device_code(ui, &challenge.user_code) {
                        agent.cancel_login();
                    }
                } else if self.pending_account_join {
                    status(ui, &account.status);
                    if let Some(code) = account.code.as_deref() {
                        if device_code(ui, code) {
                            self.cancel_account_join(account);
                        }
                    } else if button(ui, tr!("取消", "Cancel"), 92.0, false, true) {
                        self.cancel_account_join(account);
                    }
                } else {
                    surface(16).show(ui, |ui| {
                        ui.set_width(ui.available_width().min(520.0));
                        self.join_form(ui, agent, account);
                    });
                }
            });
        action
    }

    fn join_form(&mut self, ui: &mut Ui, agent: &mut Agent, account: &mut Account) {
        let caption = ui.horizontal_wrapped(|ui| {
                    let caption = ui.label(text(tr!("组织接入码", "Organization Join Code"), 16, true));
                    help(ui, tr!("可使用管理员发给你的 RCU 组织码或 RCRemote 接入码。GitHub 登录后，同一账号的设备会自动出现在首页。", "Use the shared RCU or RCRemote join code from your administrator. Devices signed in with the same GitHub account appear on the home page."));
                    caption
                }).inner;
        let width = ui.available_width().min(520.0);
        let field = paste_field(
            ui,
            "join-code",
            &mut self.code,
            width,
            !agent.state.busy,
        )
        .labelled_by(caption.id);
        let ready =
            !agent.state.busy && (!self.code.is_empty() || !agent.state.settings.url.is_empty());
        if !account.status.is_empty() && !account.busy() {
            status(ui, &account.status);
        }
        if button(
            ui,
            tr!("接入组织服务", "Join Organization"),
            width,
            true,
            ready,
        ) || ready && submitted(ui, &field)
        {
            let session = account
                .session()
                .zip(account.identity.as_ref().map(|id| id.id));
            let origin = if self.code.trim().is_empty() {
                Some(agent.state.settings.url.clone())
            } else {
                rcremote::hub::parse_join_code(&self.code)
                    .ok()
                    .map(|(origin, _)| origin)
                    .or_else(|| {
                        rcremote::hub::parse_rcu_organization_code(&self.code)
                            .ok()
                            .map(|(origin, _)| origin)
                    })
            };
            if session.is_none()
                && account.can_renew()
                && origin.is_some_and(|origin| origin.starts_with("https://"))
            {
                account.start(ui.ctx());
                self.pending_account_join = account.busy();
            } else {
                agent.login(&self.code, session);
            }
        }
        if agent.state.legacy_login
            && ready
            && button(
                ui,
                tr!("为旧版组织单独授权", "Authorize Legacy Organization"),
                264.0,
                false,
                true,
            )
        {
            agent.login(&self.code, None);
        }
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
                    (
                        "profile-name",
                        tr!("设备名称", "Device Name"),
                        &mut draft.name,
                        64,
                    ),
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
                            .margin(egui::Margin::symmetric(12, 0))
                            .vertical_align(egui::Align::Center)
                            .min_size(egui::vec2(0.0, TOUCH))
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
                    176.0,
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

pub(super) fn management_origin(state: &State) -> Option<String> {
    (state.signed_in && state.online && state.administrator)
        .then(|| rcremote::hub::service_url(&state.settings.url).ok())
        .flatten()
}

pub(super) fn service_error(ui: &mut Ui, state: &State) {
    if state.connection_failed {
        status(ui, crate::hub::service_unresponsive());
    }
}

pub(super) fn profile_status(ui: &mut Ui, state: &State) {
    if state.connection_failed {
        service_error(ui, state);
    } else if !matches!(state.status.as_str(), "" | "已接入组织服务" | "Connected to the organization service") {
        status(ui, &state.status);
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
        "组织服务连接未响应" => "Organization service is not responding",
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
    Waiting,
    Connecting,
    Connected,
    Recovering,
}

impl DeviceSession {
    pub fn from_session(session: Option<&super::session::Session>) -> Self {
        match session {
            None => Self::Idle,
            Some(s) if s.lock().waiting_for_desktop() => Self::Waiting,
            Some(s) if !s.opened() => Self::Connecting,
            Some(s) if s.connected() => Self::Connected,
            Some(_) => Self::Recovering,
        }
    }

    pub fn status(self) -> Option<&'static str> {
        match self {
            Self::Idle => None,
            Self::Waiting => Some(tr!("正在等待桌面就绪", "Waiting for desktop")),
            Self::Connecting => Some(tr!("正在建立远程连接", "Connecting to device")),
            Self::Connected => Some(tr!("已建立远程连接", "Connected")),
            Self::Recovering => Some(tr!("正在恢复远程连接", "Reconnecting to device")),
        }
    }

    pub fn can_focus(self) -> bool {
        matches!(self, Self::Recovering | Self::Waiting)
    }
}

pub struct ListedDevice<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub device: Option<&'a Device>,
    pub waiting_for_login: bool,
    pub offline: bool,
    pub session: DeviceSession,
}

impl ListedDevice<'_> {
    pub fn availability(&self, online: bool) -> (&'static str, bool) {
        if self.offline {
            return (tr!("设备离线", "Device offline"), false);
        }
        match self.device {
            None if self.waiting_for_login && online => (tr!("系统在线，等待 Windows 登录", "System online, waiting for Windows sign-in"), false),
            None => (tr!("等待设备同步", "Waiting for device sync"), false),
            Some(device) if device.protocol != rcremote::quic::VERSION => (tr!("协议不兼容", "Incompatible protocol"), false),
            Some(device) if !device.can_host => (tr!("仅主控", "Control only"), false),
            Some(_) if !online => (tr!("等待组织服务", "Waiting for organization"), false),
            Some(_) => (tr!("在线", "Online"), true),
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
    let mut action = None;
    let compact = ui.available_height() < 380.0;
    ui.horizontal(|ui| {
        ui.set_height(TOUCH);
        ui.label(text(tr!("我的设备", "My Devices"), if compact { 23 } else { 30 }, true));
        #[cfg(windows)]
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let width = tr!(178.0_f32, 208.0_f32).min(ui.available_width());
            ui.allocate_ui_with_layout(egui::vec2(width, TOUCH), egui::Layout::top_down(egui::Align::Min), |ui| {
                action = dashboard_share(ui, snapshot, state);
            });
        });
    });
    #[cfg(not(windows))]
    { action = dashboard_share(ui, snapshot, state); }
    if !compact { ui.add_space(4.0); }
    let footer = if ui.available_width() < 610.0 { 100.0 } else { 76.0 } + snapshot.preview.len() as f32 * 28.0;
    let shelf_height = (ui.available_height() - footer).max(64.0);
    let shelf = egui::ScrollArea::vertical()
        .id_salt("organization-devices")
        .max_height(shelf_height)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            service_error(ui, state);
            if devices.is_empty() && state.online {
                ui.label(text(tr!(
                    "使用同一 GitHub 账号接入的其他设备会显示在这里。",
                    "Other devices signed in with the same GitHub account appear here."
                ), 15, false).color(theme::color(theme::palette().ink2)));
            }
            let columns = if ui.available_width() < 450.0 { 1 } else { 2 };
            let gap = if compact { 14.0 } else { 24.0 };
            let width = ((ui.available_width() - gap * (columns - 1) as f32) / columns as f32).min(502.0);
            let mut selected = None;
            for pair in devices.chunks(columns) {
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    for row in pair {
                        let result = ui.allocate_ui_with_layout(
                            egui::vec2(width, 0.0), egui::Layout::top_down(egui::Align::Min),
                            |ui| ui.push_id(row.id, |ui| device_row(ui, row, state)).inner,
                        );
                        if result.inner.is_some() { selected = result.inner; }
                    }
                });
            }
            selected
        });
    let extra = (shelf_height - shelf.inner_rect.height()).clamp(0.0, 22.0);
    if extra > 0.0 { ui.add_space(extra); }
    ui.separator();
    let connect = dashboard_connect(ui, snapshot, code);
    action.or(shelf.inner).or(connect)
}

fn dashboard_share(ui: &mut Ui, snapshot: &Snapshot, state: &State) -> Option<Action> {
    control_banner(ui, snapshot);
    let mut action = None;
    if cfg!(windows) {
        let response = copy_route::trigger(ui);
        action = copy_route::picker(ui, response, snapshot, state);
    } else {
        if !snapshot.host_status.is_empty() {
            ui.label(text(&snapshot.host_status, 15, false));
        }
        #[cfg(target_os = "macos")]
        if snapshot.macos_host {
            let organization = mac_organization_host_labels(state);
            ui.horizontal_wrapped(|ui| {
                if button(ui, tr!("共享 Mac", "Share Mac"), 150.0, false, true) {
                    action = Some(Action::MacHost);
                }
                if let Some((label, _)) = organization {
                    if button(ui, label, 250.0, false, !state.busy) {
                        action = Some(Action::ToggleMacOrganizationHost);
                    }
                }
            });
            if let Some((_, status)) = organization {
                ui.label(text(status, 15, false));
            }
        }
    }
    action
}

fn dashboard_connect(ui: &mut Ui, snapshot: &Snapshot, code: &mut String) -> Option<Action> {
    let mut action = None;
    let inline = ui.available_width() >= 610.0;
    let title = tr!("连接其他设备", "Connect to Device");
    let heading = (!inline).then(|| ui.label(text(title, 16, true)));
    let join = code.trim().starts_with(rcremote::hub::JOIN_PREFIX) || rcremote::relay::is_invitation(code.trim());
    ui.horizontal(|ui| {
        let label = heading.unwrap_or_else(|| ui.label(text(title, 18, true)));
        let button_width = if snapshot.connecting { 156.0 } else { 92.0 };
        let width = ui.available_width().min(520.0);
        let spare = (ui.available_width() - width - ui.spacing().item_spacing.x).max(0.0);
        if spare > 0.0 { ui.add_space(spare); }
        let field = paste_field(ui, "dashboard-code", code, width - button_width - ui.spacing().item_spacing.x, !snapshot.connecting)
            .labelled_by(label.id);
        if snapshot.connecting {
            if button(ui, tr!("取消连接", "Cancel Connection"), button_width, false, true) {
                action = Some(Action::Cancel);
            }
        } else {
            let ready = !code.trim().is_empty();
            let caption = if join { tr!("接入", "Join") } else { tr!("连接", "Connect") };
            if button(ui, caption, button_width, true, ready) || ready && submitted(ui, &field) {
                action = Some(Action::Connect);
            }
        }
    });
    let trimmed = code.trim();
    let input_type = if trimmed.starts_with(rcremote::hub::JOIN_PREFIX) {
        Some(tr!("组织接入码", "Organization Join Code"))
    } else if rcremote::relay::is_invitation(trimmed) {
        Some(tr!("中继接入码", "Relay Join Code"))
    } else {
        None
    };
    if let Some(label) = input_type {
        ui.label(text(label, 15, true));
    } else {
        for line in &snapshot.preview {
            ui.label(text(line, 15, true));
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

#[path = "device_card.rs"]
pub(super) mod device_card;
#[path = "device_management.rs"]
pub(super) mod device_management;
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
    fn compact_dashboard_keeps_targets_and_hides_device_metadata() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        theme::load_fonts(&ctx);
        let mut hub = Agent::isolated();
        hub.state.online = true;
        let device = Device {
            host_epoch: None,
            id: "desk".into(),
            name: "上海设计教室  三楼主机  长设备名称".into(),
            account: "long-organization-account-name".into(),
            version: "1.8.1-rc.12".into(),
            protocol: rcremote::quic::VERSION,
            can_host: true,
        };
        let row = ListedDevice {
            id: &device.id, name: &device.name, device: Some(&device), session: DeviceSession::Idle,
            waiting_for_login: false,
            offline: false,
        };
        let screen = theme::rc(0, 0, 560, 400);
        let snapshot = Snapshot::default();
        let layout = super::super::layout::Layout::for_style(screen, 96, &snapshot, theme::ThemeStyle::Endfield);
        let body = theme::rc(28, layout.header.bottom + theme::STRIP_H + 24, 532, 382).rect();
        let frame = |time, events| ctx.run(egui::RawInput {
            screen_rect: Some(screen.rect()), time: Some(time), events, ..Default::default()
        }, |ctx| {
            egui::CentralPanel::default().frame(egui::Frame::NONE).show(ctx, |ui| {
                ui.scope_builder(egui::UiBuilder::new().max_rect(body), |ui| {
                    dashboard(ui, &snapshot, &hub.state, &mut "test".into(), std::slice::from_ref(&row));
                });
            });
        });
        frame(0.0, vec![]);
        let out = frame(0.1, vec![]);
        let tree = out.platform_output.accesskit_update.as_ref().unwrap();
        let field = tree
            .nodes
            .iter()
            .find(|(_, node)| node.role() == egui::accesskit::Role::PasswordInput)
            .and_then(|(_, node)| node.bounds())
            .expect("connection code field");
        let paste = tree
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some(tr!("粘贴", "Paste")))
            .and_then(|(_, node)| node.bounds())
            .expect("paste button");
        assert!(
            (field.y0 - paste.y0).abs() <= 0.5 && (field.y1 - paste.y1).abs() <= 0.5,
            "connection code field {field:?} and paste button {paste:?} must share a row"
        );
        assert!(field.x1 <= paste.x0);
        let mut targets = Vec::new();
        for (_, node) in &tree.nodes {
            if node.role() == egui::accesskit::Role::Button {
                let bounds = node.bounds().unwrap();
                let rect = egui::Rect::from_min_max(
                    egui::pos2(bounds.x0 as f32, bounds.y0 as f32),
                    egui::pos2(bounds.x1 as f32, bounds.y1 as f32),
                );
                assert!(rect.height() >= TOUCH && body.contains_rect(rect), "{:?} {rect:?}", node.label());
                assert!(targets.iter().all(|other| !rect.intersect(*other).is_positive()));
                targets.push(rect);
            }
        }
        assert!(targets.len() >= 3, "device, paste and code-connect actions");
        assert!(!out.shapes.iter().any(|s| matches!(&s.shape,
            egui::Shape::Text(t) if t.galley.text().contains(&device.version) || t.galley.text().contains(&device.account))));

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
        let menu = label_clip(&output, "⋯").unwrap();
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
            assert!(short < 70.0);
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
            connection_failed: false,
            busy: false,
            connecting: false,
            challenge: None,
            legacy_login: false,
            devices: Vec::new(),
            offline_devices: Vec::new(),
            desktop_previews: Default::default(),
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
                    assert_eq!(management_origin(&state).is_some(),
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
    ui.label(text(
        tr!(
            "在 GitHub 粘贴验证码",
            "Paste the verification code on GitHub"
        ),
        16,
        true,
    ));
    egui::Frame::new()
        .inner_margin(12)
        .corner_radius(12)
        .fill(dropdown::tonal_surface(theme::palette()))
        .show(ui, |ui| {
            ui.label(RichText::new(code).font(egui::FontId::monospace(26.0)));
        });
    ui.horizontal_wrapped(|ui| {
        if button(ui, tr!("打开 GitHub", "Open GitHub"), 140.0, true, true) {
            open_github(ui.ctx(), code);
        }
        if button(ui, tr!("复制验证码", "Copy Code"), 130.0, false, true) {
            ui.ctx().copy_text(code.to_owned());
        }
        button(ui, tr!("取消登录", "Cancel Sign-In"), 116.0, false, true)
    })
    .inner
}

fn configure(ui: &mut Ui) {
    let p = theme::palette();
    ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);
    ui.spacing_mut().interact_size.y = TOUCH;
    let ink = theme::color(p.ink);
    let accent = theme::color(p.accent);
    let panel = theme::color(p.panel);
    let rule = theme::color(p.rule);
    let tonal = dropdown::tonal_surface(p);
    let visuals = ui.visuals_mut();
    visuals.override_text_color = Some(ink);
    visuals.extreme_bg_color = panel;
    visuals.selection.bg_fill = tonal;
    visuals.selection.stroke = egui::Stroke::new(2.0_f32, accent);
    visuals.text_cursor.stroke.color = accent;
    visuals.widgets.noninteractive.bg_stroke.color = rule;
    visuals.widgets.noninteractive.fg_stroke.color = theme::color(p.ink2);
    visuals.widgets.noninteractive.corner_radius = 12.into();
    visuals.widgets.noninteractive.expansion = 0.0;
    for (visual, fill, border) in [
        (&mut visuals.widgets.inactive, panel, rule),
        (&mut visuals.widgets.hovered, tonal, rule),
        (&mut visuals.widgets.active, tonal, accent),
        (&mut visuals.widgets.open, tonal, rule),
    ] {
        visual.bg_fill = fill;
        visual.weak_bg_fill = fill;
        visual.fg_stroke.color = ink;
        visual.bg_stroke = egui::Stroke::new(1.0_f32, border);
        visual.corner_radius = 12.into();
        visual.expansion = 0.0;
    }
}

fn text(value: impl Into<String>, size: i32, bold: bool) -> RichText {
    RichText::new(value).font(if bold { Face::Bold } else { Face::Body }.id(size))
}

fn page_heading(ui: &mut Ui, label: &str, width: f32) -> bool {
    ui.set_max_width(width.min(ui.available_width()));
    ui.spacing_mut().item_spacing.y = 12.0;
    ui.horizontal(|ui| {
        let back = button(ui, tr!("返回", "Back"), 84.0, false, true);
        ui.label(text(label, 23, true));
        back
    }).inner
}

fn surface(inset: i8) -> egui::Frame {
    let p = theme::palette();
    egui::Frame::new()
        .inner_margin(inset)
        .corner_radius(18)
        .fill(theme::color(p.panel))
        .stroke(egui::Stroke::new(1.0_f32, theme::color(p.rule)))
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
    let p = theme::palette();
    let active = r.hovered() || r.has_focus() || r.is_pointer_button_down_on();
    if active {
        let focus = if r.has_focus() {
            egui::Stroke::new(2.0_f32, theme::color(p.accent))
        } else {
            egui::Stroke::NONE
        };
        ui.painter().rect(
            rect,
            14,
            dropdown::tonal_surface(p),
            focus,
            egui::StrokeKind::Inside,
        );
    }
    dropdown::paint_icon(ui.painter(), Icon::Info, rect.center(), theme::color(p.ink));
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

fn status(ui: &Ui, message: &str) {
    super::toast::notice(ui.ctx(), &localize_status(message));
}

fn code_field(
    ui: &mut Ui,
    id: &'static str,
    code: &mut String,
    width: f32,
    enabled: bool,
) -> egui::Response {
    let size = egui::vec2(width, TOUCH);
    let edit = egui::TextEdit::singleline(code)
        .id(ui.id().with(id))
        .hint_text(if id == "dashboard-code" { tr!("输入或粘贴连接码", "Enter or paste code") } else { "" })
        .font(Face::Body.id(16))
        .password(true)
        .char_limit(768)
        .min_size(size)
        .margin(egui::Margin::symmetric(12, 0))
        .vertical_align(egui::Align::Center)
        .interactive(enabled && ui.is_enabled());
    ui.add_sized(size, edit)
}

fn paste_field(
    ui: &mut Ui,
    id: &'static str,
    code: &mut String,
    width: f32,
    enabled: bool,
) -> egui::Response {
    let paste_width = if width < 230.0 { 60.0 } else { 72.0 };
    let button_space = paste_width + ui.spacing().item_spacing.x;
    let (layout, field_width, height) = if width < 88.0 + button_space {
        (
            egui::Layout::top_down(egui::Align::Min),
            width,
            TOUCH * 2.0 + ui.spacing().item_spacing.y,
        )
    } else {
        (
            egui::Layout::left_to_right(egui::Align::Center),
            width - button_space,
            TOUCH,
        )
    };
    ui.allocate_ui_with_layout(egui::vec2(width, height), layout, |ui| {
        let field = code_field(ui, id, code, field_width, enabled);
        if button(ui, tr!("粘贴", "Paste"), paste_width, false, enabled) {
            field.request_focus();
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::RequestPaste);
        }
        field
    })
    .inner
}

fn submitted(ui: &Ui, field: &egui::Response) -> bool {
    ui.is_enabled() && field.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter))
}

fn button(ui: &mut Ui, label: &str, width: f32, primary: bool, enabled: bool) -> bool {
    control(ui, label, width, primary, enabled, false, None).clicked()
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
    let p = theme::palette();
    let enabled = enabled && ui.is_enabled();
    let size = egui::vec2(width.min(ui.available_width()).max(0.0), TOUCH);
    let (rect, response) = ui.allocate_exact_size(
        size,
        if enabled {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        },
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));

    let filled = primary && enabled;
    let foreground = theme::color(if filled {
        p.on_accent
    } else if enabled {
        p.ink
    } else {
        p.ink2
    });
    let radius = if primary || bar { TOUCH / 2.0 } else { 14.0 };
    let focus = enabled && response.has_focus();
    let pressed = enabled && response.is_pointer_button_down_on();
    let hovered = enabled && response.hovered();
    let base = theme::color(if filled {
        p.accent
    } else if primary {
        p.chip
    } else {
        p.panel
    });
    let fill = if pressed {
        base.lerp_to_gamma(foreground, 0.12)
    } else if hovered && filled {
        base.lerp_to_gamma(foreground, 0.08)
    } else if hovered {
        dropdown::tonal_surface(p)
    } else {
        base
    };
    let stroke = if !filled {
        egui::Stroke::new(1.0_f32, theme::color(p.rule))
    } else {
        egui::Stroke::NONE
    };
    let painter = ui.painter().with_clip_rect(rect);
    painter.rect(rect, radius, fill, stroke, egui::StrokeKind::Inside);
    if focus {
        let ring = if filled { p.on_accent } else { p.accent };
        let inset = if filled { 2.0 } else { 0.0 };
        painter.rect_stroke(
            rect.shrink(inset),
            radius - inset,
            egui::Stroke::new(2.0_f32, theme::color(ring)),
            egui::StrokeKind::Inside,
        );
    }

    let text_pos = if let Some((texture, account)) = avatar {
        let at = egui::Rect::from_center_size(
            egui::pos2(
                rect.left() + ACCOUNT_PADDING + AVATAR_SIZE / 2.0,
                rect.center().y,
            ),
            egui::Vec2::splat(AVATAR_SIZE),
        );
        if let Some(texture) = texture {
            egui::Image::new((texture.id(), at.size()))
                .corner_radius(12)
                .paint_at(ui, at);
        } else {
            painter.circle_filled(at.center(), at.width() / 2.0, dropdown::tonal_surface(p));
            painter.text(
                at.center(),
                egui::Align2::CENTER_CENTER,
                account.chars().next().unwrap_or('G').to_ascii_uppercase(),
                Face::Bold.id(14),
                theme::color(p.ink),
            );
        }
        Some(rect.left() + ACCOUNT_NAME_OFFSET)
    } else {
        None
    };

    let right = if avatar.is_some() {
        ACCOUNT_PADDING
    } else {
        8.0
    };
    let left = text_pos.unwrap_or(rect.left() + right);
    let mut job =
        egui::text::LayoutJob::simple_singleline(label.into(), Face::Bold.id(15), foreground);
    job.wrap = egui::text::TextWrapping::truncate_at_width((rect.right() - right - left).max(0.0));
    let galley = painter.layout_job(job);
    let x = text_pos.unwrap_or(rect.center().x - galley.size().x / 2.0);
    let y = rect.center().y - galley.size().y / 2.0;
    let elided = galley.elided;
    let clip = if bar && avatar.is_none() {
        rect.shrink2(egui::vec2(4.0, 0.0))
    } else {
        rect
    };
    painter
        .with_clip_rect(clip)
        .galley(egui::pos2(x, y), galley, foreground);
    if elided {
        response.on_hover_text(label)
    } else {
        response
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
