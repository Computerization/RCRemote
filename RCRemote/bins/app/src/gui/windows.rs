//! Windows services behind the shared interface.
//!
//! Everything here is Windows-only: the host service, the relay pages, the
//! tray, the update flow and the registry-backed preferences. The shared
//! controller asks through [`Backend`] and never sees any of it.

use crate::tr;
use super::app::{Backend, FIELD_INVITATION, FIELD_NODE_ADDRESS, FIELD_NODE_PORT};
use super::layout::Action;
use super::state::{
    CloseChoice, RelayRegistration, Snapshot, Startup, UpdateStatus,
    HOST_KIND_LISTEN,
};
use crate::connection::Preview;
use crate::hostsvc::{self, HostState};
use crate::preferences;
use crate::relayui::{Profile, RelayUi};
use crate::tray::Tray;
use crate::updater::{self, Release, Update, UpdateEvent};
use eframe::egui::{self, Context};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::net::SocketAddrV4;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use windows::Win32::Foundation::HWND;

mod update_checks;
mod update_failure;
mod remote_updates;

pub struct WindowsBackend {
    host: Arc<Mutex<HostState>>,
    relay: RelayUi,
    node_preview: Preview,
    startup: Startup,
    auto_update: bool,
    close_behavior: CloseChoice,
    update_status: UpdateStatus,
    notice: String,
    owner: Option<HWND>,
    tray: Option<Tray>,
    close_prompt: bool,
    closing: bool,
    update_checks: Option<update_checks::Checks>,
    downloads: Option<Receiver<UpdateEvent>>,
    available_update: Option<Release>,
    ready_update: Option<Update>,
    install_result: Option<Receiver<Result<(), String>>>,
    unattended_install: bool,
    update_prompt: bool,
    deferred_update: String,
    remote_updates: remote_updates::RemoteUpdates,
}

impl WindowsBackend {
    #[cfg(test)]
    pub(super) fn without_services() -> Self {
        Self {
            host: Default::default(),
            node_preview: Preview::default(),
            relay: RelayUi::default(),
            startup: Startup::Off,
            auto_update: false,
            close_behavior: CloseChoice::Ask,
            update_status: UpdateStatus::Idle,
            notice: String::new(),
            owner: None,
            tray: None,
            close_prompt: false,
            closing: false,
            update_checks: None,
            downloads: None,
            available_update: None,
            ready_update: None,
            install_result: None,
            unattended_install: false,
            update_prompt: false,
            deferred_update: String::new(),
            remote_updates: Default::default(),
        }
    }

    pub fn new(token: String, cc: &eframe::CreationContext<'_>) -> Self {
        let owner = match cc.window_handle().map(|value| value.as_raw()) {
            Ok(RawWindowHandle::Win32(raw)) => Some(HWND(raw.hwnd.get() as *mut _)),
            _ => None,
        };
        let tray = owner.and_then(|owner| Tray::attach(owner, cc.egui_ctx.clone()));
        let host = Arc::new(Mutex::new(HostState::default()));
        // Binding may briefly wait for the pre-login host to release its port;
        // keep that wait off the window-creation thread.
        let host_start = host.clone();
        std::thread::spawn(move || hostsvc::start(host_start, token));
        let mut notice = String::new();
        let profile = Profile::load().unwrap_or_else(|error| {
            notice = tr!(format!("无法读取中继配置 / {error}"), format!("Could not read relay settings / {error}"));
            Profile::default()
        });
        let startup = preferences::startup()
            .map(Startup::from)
            .unwrap_or_else(|error| {
                notice = tr!(format!("无法读取自启设置 / {error}"), format!("Could not read startup settings / {error}"));
                Startup::Off
            });
        let auto_update = preferences::auto_update().unwrap_or(false);
        let supported_updates = cfg!(target_arch = "x86_64");
        let failed_install = update_failure::after_restart();
        if let Some(message) = failed_install {
            notice = message.into();
        }
        Self {
            host,
            node_preview: Preview::default(),
            relay: RelayUi::restore(profile),
            startup,
            auto_update,
            close_behavior: preferences::CloseChoice::load(),
            update_status: if failed_install.is_some() {
                UpdateStatus::Failed
            } else if supported_updates {
                UpdateStatus::Idle
            } else {
                UpdateStatus::Unsupported
            },
            notice,
            owner,
            tray,
            close_prompt: false,
            closing: false,
            update_checks: supported_updates
                .then(|| update_checks::Checks::start(auto_update, failed_install.is_some())),
            downloads: None,
            available_update: None,
            ready_update: None,
            install_result: None,
            unattended_install: false,
            update_prompt: false,
            deferred_update: std::fs::read_to_string(update_reminder_path()).unwrap_or_default(),
            remote_updates: remote_updates::RemoteUpdates::after_restart(),
        }
    }

    fn check_update(&mut self) {
        if let Some(checks) = self.update_checks.as_ref().filter(|_| self.update_status.can_check()) {
            self.update_status = UpdateStatus::Checking;
            checks.check_now();
        }
    }

    fn poll_updates(&mut self) {
        while let Some((automatic, event)) = self.update_checks.as_ref().and_then(|checks| checks.events.try_recv().ok()) {
            if (automatic && !self.auto_update) || self.downloads.is_some()
                || self.ready_update.is_some() || self.install_result.is_some() || self.remote_updates.active()
            {
                continue;
            }
            match event {
                UpdateEvent::Available(update) => {
                    if automatic && crate::paths::is_machine_install() && !updater::migration_pending() {
                        self.update_prompt = false;
                        self.available_update = None;
                        self.unattended_install = true;
                        self.update_status = UpdateStatus::Downloading(update.version.clone());
                        self.downloads = Some(updater::download_in_background(update));
                        continue;
                    }
                    let unchanged = self.available_update.as_ref().is_some_and(|current| current.version == update.version);
                    self.update_prompt = (unchanged && self.update_prompt)
                        || !automatic || update.version != self.deferred_update;
                    if automatic && !unchanged && self.update_prompt {
                        if let Some(tray) = &self.tray {
                            tray.notify_update(&update.version);
                        }
                    }
                    self.update_status = UpdateStatus::Available(update.version.clone());
                    self.available_update = Some(update);
                }
                UpdateEvent::Status(UpdateStatus::Current) => {
                    self.update_status = UpdateStatus::Current;
                    self.available_update = None;
                    self.update_prompt = false;
                }
                UpdateEvent::Status(status) if self.available_update.is_none() => self.update_status = status,
                _ => {}
            }
        }
        self.poll_remote_check(updater::download_in_background);
        if let Some(event) = self.downloads.as_ref().and_then(|rx| match rx.try_recv() {
            Ok(event) => Some(event),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(UpdateEvent::Status(UpdateStatus::Failed)),
        }) {
            self.downloads = None;
            match event {
                UpdateEvent::Ready(update) => {
                    self.update_status = UpdateStatus::Ready(update.version.clone());
                    self.ready_update = Some(update);
                }
                _ => {
                    self.unattended_install = false;
                    self.update_status = UpdateStatus::Failed;
                    self.remote_updates.finish("failed");
                }
            }
        }
    }

    fn confirm_update(&mut self) {
        if self.update_prompt {
            if let Some(update) = self.available_update.take() {
                self.update_prompt = false;
                self.unattended_install = false;
                self.update_status = UpdateStatus::Downloading(update.version.clone());
                self.downloads = Some(updater::download_in_background(update));
            }
        }
    }

    fn defer_update(&mut self) {
        self.update_prompt = false;
        if let Some(update) = &self.available_update {
            self.deferred_update.clone_from(&update.version);
            if let Err(error) = std::fs::write(update_reminder_path(), &self.deferred_update) {
                rcremote::warn2!("[update] could not save reminder preference: {error}");
            }
        }
    }

    fn save_close_behavior(&mut self, behavior: CloseChoice) {
        match behavior.save() {
            Ok(()) => self.close_behavior = behavior,
            Err(error) => self.notice = tr!(format!("无法保存关窗设置 / {error}"), format!("Could not save close-window settings / {error}")),
        }
    }

    fn quit(&mut self, ctx: &Context) {
        self.closing = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn install_update(&mut self, ctx: &Context) {
        if let Some(update) = self.ready_update.take() {
            let request = self.remote_updates.id().map(str::to_owned);
            let unattended = std::mem::take(&mut self.unattended_install);
            self.update_status = UpdateStatus::Installing(update.version.clone());
            let (tx, rx) = mpsc::channel();
            self.install_result = Some(rx);
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let version = update.version.clone();
                rcremote::info!("[update] handoff_start version={version}");
                // Give active authenticated streams a chance to announce the restart
                // before Setup can close the process. Never block on a slow peer.
                crate::push::INSTALLING.store(true, std::sync::atomic::Ordering::Release);
                std::thread::sleep(std::time::Duration::from_millis(300));
                let result = match request.as_deref() {
                    Some(id) => update.install_for_request(id),
                    None if unattended => update.install_unattended(),
                    None => update.install(),
                };
                let result = result.and_then(|handoff| {
                    rcremote::info!("[update] handoff_ready version={version}");
                    if let updater::InstallHandoff::Background(mut helper) = handoff {
                        // Setup closes the desktop after verifying its payload.
                        // If it fails earlier, the helper exits and the desktop stays open.
                        let status = helper.wait().map_err(|e| e.to_string())?;
                        if !status.success() {
                            return Err(tr!("后台安装未完成，可以重新检查更新。", "Background installation did not finish. Check for updates to retry.").into());
                        }
                    }
                    Ok(())
                });
                if let Err(error) = &result {
                    rcremote::warn2!("[update] handoff_failed version={version} error={error}");
                }
                let _ = tx.send(result);
                ctx.request_repaint();
            });
        }
        if let Some(result) = self.install_result.as_ref().and_then(|rx| match rx.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err("Update worker stopped unexpectedly".into())),
        }) {
            self.install_result = None;
            if let Err(error) = result {
                crate::push::INSTALLING.store(false, std::sync::atomic::Ordering::Release);
                self.update_status = UpdateStatus::Failed;
                self.remote_updates.finish("failed");
                self.notice = error;
            } else {
                self.remote_updates.handed_off();
                self.quit(ctx);
            }
        }
    }

    fn hide(&mut self) -> bool {
        let tray_hide_notice = tr!("无法缩到系统托盘", "Could not minimize to the system tray");
        let hidden = self.tray.as_ref().map(Tray::hide).unwrap_or_else(|| {
            rcremote::warn2!("[tray] no tray attached to the main window");
            false
        });
        if !hidden {
            self.notice = tray_hide_notice.into();
        } else if self.notice == tray_hide_notice {
            self.notice.clear();
        }
        hidden
    }
}

impl Backend for WindowsBackend {
    fn request_remote_update(&mut self, id: String) {
        if self.remote_updates.id() == Some(id.as_str()) {
            return;
        }
        if !updater::valid_request_id(&id) {
            self.remote_updates.report(id, "failed");
            return;
        }
        match updater::previous_remote_update(&id) {
            Ok(Some(status)) => {
                self.remote_updates.report(id, status);
                return;
            }
            Ok(None) => {}
            Err(error) => {
                rcremote::warn2!("[update] could not read remote attempt: {error}");
                self.remote_updates.report(id, "failed");
                return;
            }
        }
        let Some(checks) = self.update_checks.as_ref().filter(|_| {
            !self.closing && !self.remote_updates.active()
                && self.downloads.is_none() && self.ready_update.is_none() && self.install_result.is_none()
        }) else {
            self.remote_updates.report(id, "failed");
            return;
        };
        self.available_update = None;
        self.update_prompt = false;
        self.update_status = UpdateStatus::Checking;
        self.remote_updates.begin(id, checks.check_remote());
    }

    fn take_remote_update_report(&mut self) -> Option<(String, &'static str)> {
        self.remote_updates.take_report()
    }

    fn cancel_remote_update(&mut self) {
        if self.remote_updates.active() && self.install_result.is_none() {
            self.remote_updates = Default::default();
            self.downloads = None;
            self.ready_update = None;
            self.update_status = UpdateStatus::Idle;
        }
    }

    fn organization_host(&self) -> crate::hub::PlatformHost {
        let state = self.host.lock().unwrap();
        crate::hub::PlatformHost {
            grants: state.organization_grants.clone(),
            controllers: state.controllers.clone(),
        }
    }

    fn snapshot(&mut self, out: &mut Snapshot) {
        self.poll_updates();
        let (code, status, notice, address, public_status, public_address, controllers) = {
            let mut host = self.host.lock().unwrap();
            (
                host.host_code.clone(),
                host.host_status.clone(),
                host.host_notice.take(),
                host.address(),
                host.public_status.clone(),
                host.public_route
                    .as_ref()
                    .map(|route| SocketAddrV4::new(route.address, route.external_port)),
                host.controllers.status(),
            )
        };
        out.host_code = code;
        out.host_status = status;
        out.host_notice = notice;
        out.host_kind = if out.host_code.is_empty() {
            super::state::HOST_KIND_IDLE
        } else {
            HOST_KIND_LISTEN
        };
        out.host_address = address;
        out.controller = controllers;
        out.public_status = public_status;
        out.public_address = public_address;

        out.relay_node_running = self.relay.node.is_some();
        out.relay_node_status = self.relay.node_status.clone();
        out.relay_registration = self.relay.registration.as_ref().map(|registration| {
            RelayRegistration {
                target: registration.target().into(),
                code: registration.code().map(str::to_owned),
                copy_result: registration.copy_result,
            }
        });
        out.relay_registration_status = self
            .relay
            .registration
            .as_ref()
            .map(|registration| registration.status())
            .unwrap_or_default();
        out.relay_registration_notice = self.relay.registration_notice.clone();
        out.relay_node_line = match &self.relay.registration {
            Some(registration) => registration.node_status(),
            None => self.node_preview.lines().into_iter().next(),
        };

        out.startup = self.startup;
        out.auto_update = self.auto_update;
        out.update_status = self.update_status.clone();
        out.update_migration = updater::migration_pending();
        out.update_prompt = self.available_update.as_ref().filter(|_| self.update_prompt && !self.close_prompt)
            .map(|update| update.version.clone());
        out.close_behavior = self.close_behavior;
        if !self.notice.is_empty() {
            out.status = self.notice.clone();
        }
    }

    fn action(
        &mut self,
        ctx: &Context,
        action: Action,
        group: u8,
        fields: &mut [String; 4],
    ) -> bool {
        use Action::*;
        match action {
            Settings => {
                self.startup = preferences::startup().unwrap_or(self.startup);
                return false;
            }
            Back => {
                return false;
            }
            RelayHostPage => {
                return false;
            }
            RelayNodePage => {
                return false;
            }
            ToggleStartup => {
                let enabled = self.startup != Startup::ThisCopy;
                match preferences::set_startup(enabled) {
                    Ok(()) => self.startup = if enabled { Startup::ThisCopy } else { Startup::Off },
                    Err(error) => self.notice = tr!(format!("无法保存开机自启设置 / {error}"), format!("Could not save startup settings / {error}")),
                }
                return true;
            }
            ToggleAutoUpdate => {
                let enabled = !self.auto_update;
                match preferences::set_auto_update(enabled) {
                    Ok(()) => {
                        self.auto_update = enabled;
                        if let Some(checks) = &self.update_checks {
                            checks.set_automatic(enabled);
                        }
                    }
                    Err(error) => self.notice = tr!(format!("无法保存更新设置 / {error}"), format!("Could not save update settings / {error}")),
                }
                return true;
            }
            DownloadSetup => {
                if self.update_status == UpdateStatus::Failed {
                    ctx.open_url(egui::OpenUrl::new_tab(
                        "https://github.com/Computerization/RCRemote/releases/latest/download/rcr-windows-x64-machine-setup.exe",
                    ));
                }
                return true;
            }
            CheckUpdate => {
                self.check_update();
                return true;
            }
            InstallUpdate => {
                if self.available_update.is_some() {
                    self.update_prompt = true;
                    ctx.request_repaint();
                } else {
                    self.unattended_install = false;
                    self.install_update(ctx);
                }
                return true;
            }
            ConfirmUpdate => {
                self.confirm_update();
                return true;
            }
            DeferUpdate => {
                self.defer_update();
                return true;
            }
            Action::CloseBehavior => {
                let behavior = match group {
                    0 => CloseChoice::Ask,
                    1 => CloseChoice::Tray,
                    _ => CloseChoice::Quit,
                };
                if self.close_behavior != behavior {
                    self.save_close_behavior(behavior);
                }
                return true;
            }
            Copy => {
                let code = self.host.lock().unwrap().host_code.clone();
                if !code.is_empty() {
                    let copied = rcremote::clipboard::set_text(&code);
                    self.host.lock().unwrap().host_notice = Some(if copied {
                        tr!("已复制局域网连接码", "LAN connection code copied")
                    } else {
                        tr!("无法访问剪贴板", "Could not access the clipboard")
                    });
                    self.notice.clear();
                }
                return true;
            }
            Renew => {
                hostsvc::regenerate(&self.host);
                return true;
            }
            PublicRoute => {
                let open = self.host.lock().unwrap().public_route.is_none();
                if open {
                    hostsvc::open_public_route(self.host.clone());
                } else {
                    hostsvc::close_public_route(&self.host);
                }
                return true;
            }
            CopyPublicCode => {
                let code = self
                    .host
                    .lock()
                    .unwrap()
                    .public_route
                    .as_ref()
                    .map(|route| route.code.clone());
                if let Some(code) = code {
                    let copied = rcremote::clipboard::set_text(&code);
                    self.host.lock().unwrap().host_notice = Some(if copied {
                        tr!("已复制公网连接码", "Public connection code copied")
                    } else {
                        tr!("无法访问剪贴板", "Could not access the clipboard")
                    });
                }
                return true;
            }
            NodeToggle => {
                let result = if self.relay.node.is_some() {
                    self.relay.stop_node()
                } else {
                    self.relay.start_node(&fields[FIELD_NODE_PORT], &fields[FIELD_NODE_ADDRESS])
                };
                if let Err(error) = result {
                    self.relay.node_status = error;
                }
                return true;
            }
            CopyInvitation => {
                if self.relay.node.is_some() {
                    self.relay.node_status = if rcremote::clipboard::set_text(&self.relay.invitation()) {
                        let port = self.relay.profile.port;
                        tr!(format!("已复制接入信息 · UDP {port}"), format!("Relay node code copied · UDP {port}"))
                    } else {
                        tr!("无法访问剪贴板", "Could not access the clipboard").into()
                    };
                }
                return true;
            }
            RegistrationToggle => {
                self.relay.registration_notice.clear();
                let result = if self.relay.registration.is_some() {
                    self.relay.stop_registration()
                } else {
                    self.relay.start_registration(&fields[FIELD_INVITATION])
                };
                if let Err(error) = result {
                    self.relay.registration_notice = error;
                }
                return true;
            }
            CopyRelayCode => {
                self.relay.registration_notice.clear();
                if let Some(registration) = &mut self.relay.registration {
                    let copied = registration.code().is_some_and(rcremote::clipboard::set_text);
                    registration.copy_result = Some(copied);
                }
                return true;
            }
            RenewRelayCode => {
                self.relay.registration_notice = match self.relay.renew_registration_code() {
                    Ok(()) => tr!("已更换中继连接码，旧码已失效", "Relay code replaced. The previous code has expired.").into(),
                    Err(error) => {
                        rcremote::warn2!("[relay] renew_access_failed error={error}");
                        tr!("无法保存新码，已保留原中继连接码", "Could not save the relay code. The previous code is still active.").into()
                    }
                };
                return true;
            }
            _ => {}
        }
        false
    }

    fn seed_fields(&mut self, fields: &mut [String; 4]) {
        fields[FIELD_NODE_PORT] = self.relay.profile.port.to_string();
        fields[FIELD_NODE_ADDRESS] = self.relay.profile.address.clone();
        fields[FIELD_INVITATION] = self.relay.profile.invitation.clone();
    }

    fn field_changed(&mut self, index: usize, text: &str, ctx: &Context) {
        if index != FIELD_INVITATION {
            return;
        }
        let local = crate::relayui::parse_invitation(text)
            .ok()
            .and_then(|(address, key)| self.relay.local_node(&address, &key));
        self.node_preview
            .set_target(crate::connection::PreviewTarget::invitation(text, local));
        self.relay.registration_notice.clear();
        if self.node_preview.pending() {
            ctx.request_repaint_after(crate::connection::POLL_INTERVAL);
        }
    }

    fn field_read_only(&self, index: usize) -> bool {
        match index {
            FIELD_NODE_PORT | FIELD_NODE_ADDRESS => self.relay.node.is_some(),
            FIELD_INVITATION => self.relay.registration.is_some(),
            _ => false,
        }
    }

    fn pick_files(&mut self) -> Vec<PathBuf> {
        self.owner
            .map(super::file_picker::pick_files)
            .unwrap_or_default()
    }

    fn root_hidden(&self) -> bool {
        self.tray.as_ref().is_some_and(Tray::is_hidden)
    }

    fn handle_window(&mut self, ctx: &Context) -> bool {
        if self.node_preview.poll() {
            ctx.request_repaint();
        }
        if self.node_preview.pending() {
            ctx.request_repaint_after(crate::connection::POLL_INTERVAL);
        }
        if self.closing {
            return true;
        }
        if !self.unattended_install || (self.auto_update && crate::secure_desktop::machine_update_ready()) {
            self.install_update(ctx);
        } else if self.ready_update.is_some() && self.auto_update {
            ctx.request_repaint_after(std::time::Duration::from_secs(1));
        }
        if self.closing {
            return true;
        }
        if self.tray.as_ref().is_some_and(Tray::take_quit) {
            self.quit(ctx);
        } else if ctx.input(|input| input.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            match self.close_behavior {
                CloseChoice::Ask => {
                    if !self.close_prompt {
                        ctx.memory_mut(|memory| {
                            memory.stop_text_input();
                            memory.close_popup();
                        });
                        self.close_prompt = true;
                    }
                }
                CloseChoice::Tray => {
                    self.hide();
                }
                CloseChoice::Quit => self.quit(ctx),
            }
        }
        if self.close_prompt {
            self.close_prompt = self.draw_close_prompt(ctx);
            return true;
        }
        self.closing
    }
}

impl WindowsBackend {
    /// Asks once what the close button should do. Returns whether the prompt
    /// is still open.
    fn draw_close_prompt(&mut self, ctx: &Context) -> bool {
        let mut decision = None;
        let mut cancel = false;
        let modal = egui::Modal::new(egui::Id::new("window-close")).show(ctx, |ui| {
            ui.heading(tr!("关闭窗口时", "When closing the window"));
            ui.horizontal(|ui| {
                for behavior in [CloseChoice::Tray, CloseChoice::Quit] {
                    if ui.button(behavior.label()).clicked() {
                        decision = Some(behavior);
                    }
                }
                if ui.button(tr!("取消", "Cancel")).clicked() {
                    cancel = true;
                }
            });
        });
        if modal.should_close() || cancel {
            return false;
        }
        if let Some(behavior) = decision {
            match behavior {
                CloseChoice::Tray => {
                    if self.hide() {
                        self.save_close_behavior(behavior);
                    }
                }
                CloseChoice::Quit => {
                    self.save_close_behavior(behavior);
                    self.quit(ctx);
                }
                CloseChoice::Ask => {}
            }
            return false;
        }
        true
    }
}

impl Drop for WindowsBackend {
    fn drop(&mut self) {
        hostsvc::close_public_route(&self.host);
    }
}

fn update_reminder_path() -> PathBuf {
    crate::paths::data_root().join("deferred-update")
}

#[cfg(test)]
mod close_tests {
    use super::*;

    #[test]
    fn tray_failure_cancels_the_root_close_and_reports_the_error() {
        let ctx = Context::default();
        let mut backend = WindowsBackend::without_services();
        backend.close_behavior = CloseChoice::Tray;
        let mut input = egui::RawInput::default();
        input
            .viewports
            .get_mut(&egui::ViewportId::ROOT)
            .unwrap()
            .events
            .push(egui::ViewportEvent::Close);

        let output = ctx.run(input, |ctx| {
            assert!(!backend.handle_window(ctx));
        });
        let commands = &output.viewport_output[&egui::ViewportId::ROOT].commands;
        assert!(commands.contains(&egui::ViewportCommand::CancelClose));
        assert!(!commands.contains(&egui::ViewportCommand::Close));
        assert_eq!(backend.notice, tr!("无法缩到系统托盘", "Could not minimize to the system tray"));
    }
}












