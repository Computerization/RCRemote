//! Windows services behind the shared interface.
//!
//! Everything here is Windows-only: the host service, the relay pages, the
//! tray, the update flow and the registry-backed preferences. The shared
//! controller asks through [`Backend`] and never sees any of it.

use super::app::{Backend, Command, MenuItem, FIELD_CODE, FIELD_INVITATION, FIELD_NODE_ADDRESS, FIELD_NODE_PORT};
use super::layout::Action;
use super::state::{
    CloseChoice, RelayRegistration, Snapshot, Startup, UpdateStatus,
    HOST_KIND_LISTEN,
};
use super::theme;
use crate::connection::Preview;
use crate::devices::{self, Device};
use crate::hostsvc::{self, HostState};
use crate::preferences;
use crate::relayui::{Profile, RelayUi};
use crate::tray::Tray;
use crate::updater::{self, Update, UpdateEvent};
use eframe::egui::{self, Context};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::net::SocketAddrV4;
use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use windows::Win32::Foundation::HWND;

pub struct WindowsBackend {
    host: Arc<Mutex<HostState>>,
    relay: RelayUi,
    node_preview: Preview,
    devices: Vec<Device>,
    device_result: Option<Receiver<(String, Result<[u8; 6], String>)>>,
    startup: Startup,
    auto_update: bool,
    close_behavior: CloseChoice,
    update_status: UpdateStatus,
    notice: String,
    owner: Option<HWND>,
    tray: Option<Tray>,
    close_prompt: bool,
    closing: bool,
    updates: Option<Receiver<UpdateEvent>>,
    ready_update: Option<Update>,
    /// A saved device was chosen, so the controller should connect.
    pub pending_connect: bool,
    /// The layout of the last frame, so a segmented control knows which
    /// segment was pressed.
    layout: super::layout::Layout,
}

impl WindowsBackend {
    pub fn new(token: String, cc: &eframe::CreationContext<'_>) -> Self {
        let owner = match cc.window_handle().map(|value| value.as_raw()) {
            Ok(RawWindowHandle::Win32(raw)) => Some(HWND(raw.hwnd.get() as *mut _)),
            _ => None,
        };
        let tray = owner.and_then(|owner| Tray::attach(owner, cc.egui_ctx.clone()));
        let host = Arc::new(Mutex::new(HostState::default()));
        hostsvc::start(host.clone(), token);
        let mut notice = String::new();
        let profile = Profile::load().unwrap_or_else(|error| {
            notice = format!("无法读取中继配置 / {error}");
            Profile::default()
        });
        let devices = devices::load().unwrap_or_else(|error| {
            notice = format!("无法读取收藏设备 / {error}");
            Vec::new()
        });
        let startup = preferences::startup()
            .map(Startup::from)
            .unwrap_or_else(|error| {
                notice = format!("无法读取自启设置 / {error}");
                Startup::Off
            });
        let auto_update = preferences::auto_update().unwrap_or(false);
        let mut backend = Self {
            host,
            node_preview: Preview::default(),
            relay: RelayUi::restore(profile),
            devices,
            device_result: None,
            startup,
            auto_update,
            close_behavior: preferences::CloseChoice::load(),
            update_status: if cfg!(target_arch = "x86_64") {
                UpdateStatus::Idle
            } else {
                UpdateStatus::Unsupported
            },
            notice,
            owner,
            tray,
            close_prompt: false,
            closing: false,
            updates: None,
            ready_update: None,
            pending_connect: false,
            layout: super::layout::Layout::new(
                theme::rc(0, 0, 980, 610),
                96,
                &Snapshot::default(),
            ),
        };
        if auto_update {
            backend.check_update();
        }
        backend
    }

    fn check_update(&mut self) {
        if self.update_status.can_check() {
            self.update_status = UpdateStatus::Checking;
            self.updates = Some(updater::check_in_background());
        }
    }

    fn poll_updates(&mut self) {
        while let Some(event) = self.updates.as_ref().and_then(|rx| rx.try_recv().ok()) {
            match event {
                UpdateEvent::Status(status) => self.update_status = status,
                UpdateEvent::Ready(update) => {
                    self.update_status = UpdateStatus::Ready(update.version.clone());
                    self.ready_update = Some(update);
                }
            }
        }
    }

    fn save_close_behavior(&mut self, behavior: CloseChoice) {
        match behavior.save() {
            Ok(()) => self.close_behavior = behavior,
            Err(error) => self.notice = format!("无法保存关窗设置 / {error}"),
        }
    }

    fn quit(&mut self, ctx: &Context) {
        if let Some(update) = self.ready_update.take() {
            if let Err(error) = update.install_after_exit() {
                self.update_status = UpdateStatus::Failed;
                self.notice = format!("无法安装更新 / {error}");
                return;
            }
        }
        self.closing = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn hide(&mut self) {
        if !self.tray.as_ref().is_some_and(Tray::hide) {
            self.notice = "无法缩到系统托盘".into();
        }
    }
}

impl Backend for WindowsBackend {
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
            let host = self.host.lock().unwrap();
            (
                host.host_code.clone(),
                host.host_status.clone(),
                host.host_notice,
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
        out.relay_node_line = self
            .relay
            .registration
            .as_ref()
            .and_then(|registration| registration.node_status());

        out.saved_devices = self.devices.len();
        out.startup = self.startup;
        out.auto_update = self.auto_update;
        out.update_status = self.update_status.clone();
        out.close_behavior = self.close_behavior;
        out.appearance = theme::load_appearance();
        if !self.notice.is_empty() {
            out.status = self.notice.clone();
        }
    }

    fn action(
        &mut self,
        ctx: &Context,
        action: Action,
        at: Option<(i32, i32)>,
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
                    Err(error) => self.notice = format!("无法保存开机自启设置 / {error}"),
                }
                return true;
            }
            ToggleAutoUpdate => {
                let enabled = !self.auto_update;
                match preferences::set_auto_update(enabled) {
                    Ok(()) => self.auto_update = enabled,
                    Err(error) => self.notice = format!("无法保存更新设置 / {error}"),
                }
                return true;
            }
            CheckUpdate => {
                self.check_update();
                return true;
            }
            InstallUpdate => {
                self.quit(ctx);
                return true;
            }
            Appearance => {
                let segment = at.map_or(0, |point| self.layout.segment_of(action, point));
                let choice = theme::Appearance::of(segment);
                if let Err(error) = preferences::save_appearance(choice) {
                    self.notice = format!("无法保存外观设置 / {error}");
                }
                theme::set_appearance(choice);
                return true;
            }
            Action::CloseBehavior => {
                let segment = at.map_or(0, |point| self.layout.segment_of(action, point));
                let behavior = match segment {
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
                        "已复制局域网连接码"
                    } else {
                        "无法访问剪贴板"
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
                        "已复制公网连接码"
                    } else {
                        "无法访问剪贴板"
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
                        format!("已复制接入信息 · UDP {}", self.relay.profile.port)
                    } else {
                        "无法访问剪贴板".into()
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
                    Ok(()) => "已更换中继连接码，旧码已失效".into(),
                    Err(error) => {
                        rcremote::warn2!("[relay] renew_access_failed error={error}");
                        "无法保存新码，已保留原中继连接码".into()
                    }
                };
                return true;
            }
            _ => {}
        }
        let _ = (ctx, FIELD_CODE);
        false
    }

    fn menu(&mut self, action: Action) -> Option<Vec<MenuItem>> {
        if action != Action::Devices {
            return None;
        }
        let mut items = Vec::new();
        items.push(MenuItem::new(
            "收藏当前连接码",
            false,
            true,
            Command::Bookmark,
        ));
        for (index, device) in self.devices.iter().enumerate() {
            items.push(MenuItem::new(
                format!("连接 {}", device.label()),
                false,
                true,
                Command::ConnectDevice(index),
            ));
            if let Some(address) = device.lan_address() {
                let _ = address;
                items.push(MenuItem::new(
                    format!("识别网卡 {}", device.label()),
                    false,
                    self.device_result.is_none(),
                    Command::DiscoverDevice(index),
                ));
                if device.mac.is_some() {
                    items.push(MenuItem::new(
                        format!("唤醒 {}", device.label()),
                        false,
                        true,
                        Command::WakeDevice(index),
                    ));
                }
            }
            items.push(MenuItem::new(
                format!("移除 {}", device.label()),
                false,
                true,
                Command::RemoveDevice(index),
            ));
        }
        Some(items)
    }

    fn menu_command(&mut self, ctx: &Context, command: Command, fields: &mut [String; 4]) {
        match command {
            Command::Bookmark => {
                if let Ok(()) = devices::bookmark(&mut self.devices, &fields[FIELD_CODE]) {
                    self.notice = "已收藏设备".into();
                }
            }
            Command::ConnectDevice(index) => {
                if let Some(device) = self.devices.get(index) {
                    fields[FIELD_CODE] = device.input.clone();
                    self.notice.clear();
                    // The controller connects on its next frame.
                    self.pending_connect = true;
                }
            }
            Command::RemoveDevice(index) => {
                let mut updated = self.devices.clone();
                if index < updated.len() {
                    updated.remove(index);
                    if let Err(error) = devices::update(&mut self.devices, updated) {
                        self.notice = error;
                    }
                }
            }
            Command::DiscoverDevice(index) => {
                if let Some(device) = self.devices.get(index) {
                    if let Some(address) = device.lan_address() {
                        self.device_result = Some(discover(device, address));
                    }
                }
            }
            Command::WakeDevice(index) => {
                if let Some(device) = self.devices.get(index) {
                    if let (Some(address), Some(mac)) = (device.lan_address(), device.mac) {
                        match devices::wake(address, mac) {
                            Ok(()) => self.notice = "已发送局域网唤醒请求".into(),
                            Err(error) => self.notice = error,
                        }
                    }
                }
            }
            _ => {}
        }
        let _ = ctx;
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
            .and_then(|(address, key)| self.relay.local_node(address, key));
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

    fn finish(&mut self, ctx: &Context) {
        if let Some((address, outcome)) = self
            .device_result
            .as_ref()
            .and_then(|result| result.try_recv().ok())
        {
            self.device_result = None;
            let mut updated = self.devices.clone();
            self.notice = outcome
                .and_then(|mac| {
                    let device = updated
                        .iter_mut()
                        .find(|device| device.addr == address)
                        .ok_or("设备已移除")?;
                    device.mac = Some(mac);
                    devices::update(&mut self.devices, updated)
                })
                .map(|()| "已保存唤醒网卡".into())
                .unwrap_or_else(|error| error);
        }
        self.node_preview.poll();
        if self.closing {
            return;
        }
        if self.tray.as_ref().is_some_and(Tray::take_quit) {
            self.quit(ctx);
        } else if ctx.input(|input| input.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            match self.close_behavior {
                CloseChoice::Ask => self.close_prompt = true,
                CloseChoice::Tray => self.hide(),
                CloseChoice::Quit => self.quit(ctx),
            }
        }
        if self.close_prompt {
            self.close_prompt = self.draw_close_prompt(ctx);
        }
    }
}

impl WindowsBackend {
    /// Asks once what the close button should do. Returns whether the prompt
    /// is still open.
    fn draw_close_prompt(&mut self, ctx: &Context) -> bool {
        let mut decision = None;
        let mut cancel = false;
        let modal = egui::Modal::new(egui::Id::new("window-close")).show(ctx, |ui| {
            ui.heading("关闭窗口时");
            ui.horizontal(|ui| {
                for behavior in [CloseChoice::Tray, CloseChoice::Quit] {
                    if ui.button(behavior.label()).clicked() {
                        decision = Some(behavior);
                    }
                }
                if ui.button("取消").clicked() {
                    cancel = true;
                }
            });
        });
        if modal.should_close() || cancel {
            return false;
        }
        if let Some(behavior) = decision {
            self.save_close_behavior(behavior);
            match behavior {
                CloseChoice::Tray => self.hide(),
                CloseChoice::Quit => self.quit(ctx),
                CloseChoice::Ask => {}
            }
            return false;
        }
        true
    }
}

fn discover(
    device: &Device,
    target: std::net::SocketAddrV4,
) -> Receiver<(String, Result<[u8; 6], String>)> {
    let (send, receive) = std::sync::mpsc::channel();
    let addr = device.addr.clone();
    std::thread::spawn(move || {
        let _ = send.send((addr, devices::discover(target)));
        super::wake();
    });
    receive
}

impl Drop for WindowsBackend {
    fn drop(&mut self) {
        hostsvc::close_public_route(&self.host);
    }
}












