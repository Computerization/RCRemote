//! The shared controller: one implementation of every page for every desktop.
//!
//! It owns the session, turns pointer and keyboard input into actions, and
//! hands the drawing layer a snapshot each frame. Platform services (the host,
//! the relay, the tray, updates) live behind [`Backend`].

use super::layout::{scale, Action, Layout, Page};
use super::motion::Motion;
use super::organization;
use super::organization::copy_route;
use super::session::{self, Lifecycle, Session};
use super::state::Snapshot;
use super::theme::{self, Canvas, RECT};
use super::view;
use crate::account::Account;
use crate::client;
use crate::connection::{self, Preview, PreviewTarget, POLL_INTERVAL};
use crate::hub;
use crate::locale;
use crate::tr;
use eframe::egui::{self, Context};
use rcremote::transport::Endpoint;
use std::collections::BTreeMap;
use std::sync::mpsc;
use std::time::Instant;

#[path = "apple_ui.rs"]
mod apple_ui;


/// The text fields, in the order the pages show them.
pub const FIELD_CODE: usize = 0;
pub const FIELD_NODE_PORT: usize = 1;
pub const FIELD_NODE_ADDRESS: usize = 2;
pub const FIELD_INVITATION: usize = 3;

/// What a platform provides behind the shared interface.
pub trait Backend {
    fn root_hidden(&self) -> bool { false }
    fn request_remote_update(&mut self, _id: String) {}
    fn cancel_remote_update(&mut self) {}
    fn take_remote_update_report(&mut self) -> Option<(String, &'static str)> { None }
    fn organization_host(&self) -> hub::PlatformHost {
        Default::default()
    }

    /// Fills in everything this platform knows about itself.
    fn snapshot(&mut self, out: &mut Snapshot);
    /// Runs one action. `at` is where the pointer was, for controls with
    /// several parts. Returns true when the action was handled here.
    fn action(
        &mut self,
        ctx: &Context,
        action: Action,
        group: u8,
        fields: &mut [String; 4],
    ) -> bool;
    /// Fills in the fields with what this platform has saved.
    fn seed_fields(&mut self, fields: &mut [String; 4]);
    /// A field changed, so a preview may need refreshing.
    fn field_changed(&mut self, index: usize, text: &str, ctx: &Context);
    /// Whether a field is read-only right now.
    fn field_read_only(&self, index: usize) -> bool;
    /// Picks files to send to the remote machine.
    fn pick_files(&mut self) -> Vec<std::path::PathBuf>;
    /// Handle the root window before page input. A close dialog owns the
    /// entire pass, including the pass in which it is dismissed.
    fn handle_window(&mut self, _ctx: &Context) -> bool {
        false
    }
}

/// A platform with nothing behind it: the controller-only desktop client.
pub struct NoBackend;

impl Backend for NoBackend {
    fn snapshot(&mut self, out: &mut Snapshot) {
        out.host_status = tr!("此版本只能作为主控端", "This version supports controlling remote devices.").into();
        out.update_status = super::state::UpdateStatus::Unsupported;
    }

    fn action(&mut self, _: &Context, _: Action, _: u8, _: &mut [String; 4]) -> bool {
        false
    }

    fn seed_fields(&mut self, _: &mut [String; 4]) {}

    fn field_changed(&mut self, _: usize, _: &str, _: &Context) {}

    fn field_read_only(&self, index: usize) -> bool {
        index != FIELD_CODE
    }

    fn pick_files(&mut self) -> Vec<std::path::PathBuf> {
        Vec::new()
    }

}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Target {
    Code(rcremote::session::DeviceId),
    Organization(String),
}

fn listed_devices<'a>(
    directory: &'a [rcremote::hub::Device],
    boot_devices: &'a [rcremote::hub::BootDevice],
    offline_devices: &'a [rcremote::hub::OfflineDevice],
    sessions: &'a BTreeMap<Target, Session>,
) -> Vec<organization::ListedDevice<'a>> {
    use organization::{DeviceSession, ListedDevice};
    let mut rows: Vec<_> = directory.iter().map(|device| ListedDevice {
        id: &device.id,
        name: &device.name,
        device: Some(device),
        waiting_for_login: false,
        offline: false,
        session: DeviceSession::from_session(sessions.get(&Target::Organization(device.id.clone()))),
    }).collect();
    rows.extend(boot_devices.iter()
        .filter(|boot| !directory.iter().any(|device| device.id == boot.id))
        .map(|boot| ListedDevice {
            id: &boot.id,
            name: &boot.name,
            device: None,
            waiting_for_login: true,
            offline: false,
            session: DeviceSession::from_session(sessions.get(&Target::Organization(boot.id.clone()))),
        }));
    rows.extend(offline_devices.iter().map(|device| ListedDevice {
        id: &device.id,
        name: &device.name,
        device: None,
        waiting_for_login: false,
        offline: true,
        session: DeviceSession::from_session(sessions.get(&Target::Organization(device.id.clone()))),
    }));
    // A directory refresh can briefly remove a device while its window is still open.
    for (target, session) in sessions {
        let Target::Organization(id) = target else { continue };
        if session.opened() && !rows.iter().any(|row| row.id == id) {
            rows.push(ListedDevice {
                id, name: session.title(), device: None,
                waiting_for_login: false,
                offline: false,
                session: DeviceSession::from_session(Some(session)),
            });
        }
    }
    rows.sort_by(|first, second| first.name.cmp(second.name).then_with(|| first.offline.cmp(&second.offline)).then_with(|| first.id.cmp(second.id)));
    rows
}

pub struct Controller {
    apple_navigation: apple_ui::Navigation,
    fields: [String; 4],
    backend: Box<dyn Backend>,
    snapshot: Snapshot,
    layout: Layout,
    motion: Motion,
    hover: Option<(Action, u8)>,
    menu: Option<RECT>,
    local_options_pressed: bool,
    toast: super::toast::Toast,
    page: Page,
    note_row: Option<u8>,
    #[cfg(windows)]
    virtual_display: super::virtual_display_settings::Settings,
    status: String,
    account: Account,
    account_from: Page,
    organization: hub::Agent,
    organization_page: organization::Page,
    admin_panel: Option<super::admin_panel::Panel>,
    organization_from: Page,
    relay_from: Page,
    native_styles: theme::NativeStyles,
    pending_update: Option<organization::UpdateConfirmation>,
    device_dialog: Option<organization::device_management::Dialog>,
    sessions: BTreeMap<Target, Session>,
    next_session: u64,
    preview: Preview,
}

impl Controller {
    pub fn new(code: String, backend: Box<dyn Backend>) -> Self {
        let mut fields: [String; 4] = Default::default();
        fields[FIELD_CODE] = code;
        let organization = hub::Agent::new(backend.organization_host());
        let organization_page = organization::Page::default();
        let mut controller = Self {
            apple_navigation: Default::default(),
            fields,
            backend,
            snapshot: Snapshot::default(),
            layout: Layout::new(super::theme::rc(0, 0, 980, 610), 96, &Snapshot::default()),
            motion: Motion::new(!theme::reduced_motion()),
            hover: None,
            menu: None,
            local_options_pressed: false,
            toast: Default::default(),
            page: Page::Home,
            note_row: None,
            #[cfg(windows)]
            virtual_display: Default::default(),
            status: String::new(),
            account: Account::load(),
            account_from: Page::Home,
            organization,
            organization_page,
            admin_panel: None,
            organization_from: Page::Home,
            relay_from: Page::Home,
            native_styles: theme::NativeStyles::default(),
            pending_update: None,
            device_dialog: None,
            sessions: BTreeMap::new(),
            next_session: 0,
            preview: Preview::default(),
        };
        let mut fields = std::mem::take(&mut controller.fields);
        controller.backend.seed_fields(&mut fields);
        controller.fields = fields;
        controller.refresh();
        if !controller.fields[FIELD_CODE].trim().is_empty() {
            controller.connect();
        }
        controller
    }

    /// Rebuilds the snapshot from the platform and the session.
    fn refresh(&mut self) {
        let mut snapshot = Snapshot::default();
        self.backend.snapshot(&mut snapshot);
        if let Some(message) = snapshot.host_notice.take() { self.toast.push(message); }
        snapshot.page = self.page;
        snapshot.organization_home = self.organization.state.signed_in && self.page == Page::Home;
        snapshot.appearance = theme::appearance();
        snapshot.note_row = self.note_row;
        snapshot.connecting = self.code_pending();
        if !self.status.is_empty() {
            snapshot.status.clone_from(&self.status);
        }
        #[cfg(windows)]
        {
            let mut addresses = Vec::new();
            if let Some(address) = snapshot.host_address.filter(|address| !address.ip().is_loopback()) {
                addresses.push(address);
            }
            if let Some(address) = snapshot.public_address.filter(|address| !addresses.contains(address)) {
                addresses.push(address);
            }
            self.organization.update_addresses(addresses);
        }
        self.snapshot = snapshot;
    }


}


impl Controller {

    fn connect(&mut self) {
        let code = self.fields[FIELD_CODE].trim().to_owned();
        if code.starts_with(copy_route::PREFIX) {
            match copy_route::resolve(&self.organization.state, &code) {
                Ok(device) => {
                    self.status.clear();
                    self.connect_organization(device.id.clone());
                }
                Err(error) => self.status = error.into(),
            }
            return;
        }
        if code.starts_with(rcremote::hub::JOIN_PREFIX) {
            match rcremote::hub::parse_join_code(&code) {
                Ok(_) if self.organization.state.signed_in => {
                    self.status = tr!("切换组织服务前请先退出当前账号", "Sign out before switching organization services").into();
                }
                Ok(_) => {
                    self.organization_page.prefill(&code);
                    self.organization_from = self.page;
                    self.set_page(Page::Organization);
                    self.fields[FIELD_CODE].clear();
                    self.status.clear();
                }
                Err(error) => self.status = error,
            }
            return;
        }
        if rcremote::relay::is_invitation(&code) {
            match rcremote::relay::parse_invitation(&code) {
                Err(error) => self.status = error,
                Ok(_) => {
                    if !cfg!(windows) {
                        self.status = tr!("这是节点接入信息。请使用被控端生成的中继连接码", "This code adds a relay node. Enter the remote device's relay connection code.").into();
                        return;
                    }
                    if self.snapshot.relay_registration.is_none() {
                        self.fields[FIELD_INVITATION] = code;
                        self.backend.action(&egui::Context::default(), Action::RegistrationToggle, 0, &mut self.fields);
                    } else if rcremote::relay::parse_invitation(&code) != rcremote::relay::parse_invitation(&self.fields[FIELD_INVITATION]) {
                        self.status = tr!("当前已接入中继。请先在中继页解除旧接入，再粘贴新接入码", "Disconnect the current relay on the Relay page before adding another.").into();
                        return;
                    }
                    self.relay_from = Page::Home;
                    self.set_page(Page::RelayHost);
                    self.status.clear();
                }
            }
            return;
        }
        if rcremote::relay::valid_secret(&code) {
            self.status = tr!("只有一段密钥，请复制完整的连接码", "Enter the full connection code").into();
            return;
        }
        let (address, token) = match client::parse_target(&code) {
            Ok(destination) => destination,
            Err(error) => {
                self.status = error;
                return;
            }
        };
        self.refresh();
        if connection::build_endpoints(&address).is_ok_and(|routes| self.is_local_target(&routes)) {
            self.status = tr!("这是本机的连接码，请输入另一台设备的连接码。", "This is your connection code. Enter another device's code.").into();
            return;
        }
        let key = session::code_key(&address, &token);
        let target = Target::Code(key);
        if let Some(window) = self.sessions.get(&target) {
            window.lock().focus();
            return;
        }
        let (tx, rx) = mpsc::channel();
        let number = self.next_session + 1;
        let window = self.new_session(tr!(format!("远程会话 {number}"), format!("Remote session {number}")));
        {
            let mut session = window.lock();
            session.remember_code(key);
            session.remember_code_destination(address.clone(), token.clone());
            let wake = session.frame_wake();
            session.attach(client::start_with_frame_wake(address, token, true, tx, wake), rx, None);
        }
        self.sessions.insert(target, window);
        self.status = tr!("正在连接", "Connecting…").into();
    }

    fn new_session(&mut self, title: String) -> Session {
        self.next_session += 1;
        Session::new(self.next_session, title)
    }

    fn connect_organization(&mut self, id: String) {
        if self.organization.state.controlled_devices.contains(&id) { return; }
        let target = Target::Organization(id.clone());
        if let Some(window) = self.sessions.get(&target) {
            window.lock().focus();
            return;
        }
        if !self.organization.state.online {
            return;
        }
        let Some(device) = self.organization.state.devices.iter().find(|device| device.id == id) else {
            if let Some(boot) = self.organization.state.boot_devices.iter().find(|d| d.id == id) {
                let window = self.new_session(boot.name.clone());
                let waiting = window.lock().wait_for_desktop(&self.organization.state, &id);
                if waiting {
                    self.sessions.insert(target, window);
                }
            }
            return;
        };
        let window = self.new_session(device.name.clone());
        let bitrate = {
            let mut session = window.lock();
            session.remember_organization(
                &self.organization.state.settings.url,
                &id,
                self.organization.state.relay_presets.as_ref(),
            );
            session.requested_bitrate()
        };
        self.organization.connect(id, bitrate, false);
        self.sessions.insert(target, window);
    }

    fn code_pending(&self) -> bool {
        self.sessions.iter().any(|(target, session)| matches!(target, Target::Code(_)) && !session.opened())
    }

    fn cancel_code(&mut self) {
        self.sessions.retain(|target, session| !matches!(target, Target::Code(_)) || session.opened());
        self.status.clear();
    }

    fn update_organization(&mut self, ctx: &Context) {
        let was_signed_in = self.organization.state.signed_in;
        let previous_challenge = self.organization.state.challenge.as_ref().map(|code| code.id.clone());
        let previous_owner = self.organization.state.github_id;
        let events = self.organization.poll();
        let state = &self.organization.state;
        if self.admin_panel.as_ref().is_some_and(|panel| {
            let origin = organization::management_origin(state);
            !panel.matches(origin.as_deref(), state.github_id)
        }) {
            self.admin_panel = None;
            self.toast.push(tr!("组织管理已关闭，请检查组织连接和管理员权限。", "Management was closed. Check your organization connection and administrator access."));
        }
        if was_signed_in && (!state.signed_in || previous_owner != state.github_id) {
            self.backend.cancel_remote_update();
            self.pending_update = None;
        }
        if state.signed_in && !state.busy {
            while let Some((id, state)) = self.backend.take_remote_update_report() {
                self.organization.report_update(id, state);
            }
        }
        if self.page == Page::Organization {
            if let Some(challenge) = self.organization.state.challenge.as_ref() {
                if previous_challenge.as_deref() != Some(challenge.id.as_str()) {
                    organization::open_github(ctx, &challenge.user_code);
                }
            }
            if was_signed_in != self.organization.state.signed_in {
                self.organization_page.prefill("");
                self.set_page(Page::Home);
            }
        }
        for event in events {
            match event {
                hub::Event::RemoteUpdate(id) => {
                    if self.organization.state.signed_in && !self.organization.state.busy {
                        self.backend.request_remote_update(id);
                    } else {
                        self.organization.report_update(id, "failed");
                    }
                }
                hub::Event::Dial(id, route, token) => {
                    if let Some(window) = self.sessions.get(&Target::Organization(id)) {
                        let mut session = window.lock();
                        if !session.waiting_for_desktop() {
                            session.dial(route, token);
                        }
                    }
                }
                hub::Event::SwitchDial(id, switch, route, token) => {
                    if let Some(window) = self.sessions.get(&Target::Organization(id)) {
                        window.lock().dial_switch(&switch, route, token);
                    }
                }
                hub::Event::SwitchFailed(id, switch, reason) => {
                    if let Some(window) = self.sessions.get(&Target::Organization(id)) {
                        window.lock().switch_failed(&switch, reason);
                    }
                }
                hub::Event::DeviceRemoved(owner) => {
                    self.sessions.retain(|target, _| !matches!(target, Target::Organization(_)));
                    self.device_dialog = None;
                    if self.account.identity.as_ref().is_some_and(|identity| identity.id == owner) {
                        if let Err(error) = self.account.logout() { self.toast.push(error); }
                    }
                    self.toast.push(tr!("此设备已被移除，请重新登录。", "Device removed. Sign in again."));
                }
                hub::Event::PersonalSessionExpired => self.account.invalidate_session(),
                hub::Event::Stop(id, message) => {
                    if let Some(window) = self.sessions.get(&Target::Organization(id.clone())) {
                        let mut session = window.lock();
                        if session.updating() && !session.connected() && session.wait_for_update(&self.organization.state, &id) {
                            continue;
                        }
                    }
                    if let Some(window) = self.sessions.remove(&Target::Organization(id)) {
                        let session = window.lock();
                        if session.opened() {
                            self.start_disconnect_notice();
                        } else {
                            self.status.clear();
                            self.toast.push(&organization::localize_status(&message));
                        }
                    }
                }
            }
        }
    }

    fn update_account(&mut self, ctx: &Context) {
        let was_signed_in = self.account.identity.is_some();
        if let Some(code) = self.account.poll() {
            organization::open_github(ctx, code);
            ctx.request_repaint();
        }
        if !was_signed_in && self.account.identity.is_some() && self.page == Page::Account {
            self.set_page(self.account_from);
        }
        if self.page == Page::Organization {
            self.organization_page.poll_account_join(&mut self.organization, &self.account);
        }
    }

    fn organization_action(&mut self, ctx: &Context, action: organization::Action) {
        use organization::Action as Org;
        match action {
            Org::Back => self.run(ctx, Action::Back, None),
            Org::Settings => self.run(ctx, Action::Settings, None),
            Org::Join => self.run(ctx, Action::Organization, None),
            Org::Manage => {
                if let Some(origin) = organization::management_origin(&self.organization.state) {
                    self.admin_panel = Some(super::admin_panel::Panel::new(
                        origin,
                        self.organization.state.github_id,
                    ));
                    ctx.request_repaint();
                }
            }
            Org::Connect => self.connect(),
            Org::Cancel => self.run(ctx, Action::CancelConnect, None),
            Org::Login => {
                if self.page != Page::Account {
                    self.account_from = self.page;
                    self.set_page(Page::Account);
                }
                self.account.start(ctx);
            }
            Org::Logout(scope) => {
                let account_logout = matches!(scope, organization::SignOut::Account);
                if self.organization.state.signed_in {
                    if let Err(error) = self.organization.logout() {
                        self.toast.push(&error);
                        return;
                    }
                    self.backend.cancel_remote_update();
                    self.pending_update = None;
                    self.organization_page.prefill("");
                    self.sessions.retain(|target, _| !matches!(target, Target::Organization(_)));
                    self.status.clear();
                    self.toast.push(tr!("已退出组织服务", "Left the organization"));
                    self.set_page(Page::Home);
                }
                if account_logout {
                    self.set_page(Page::Home);
                    self.status = self.account.logout().err().unwrap_or_default().into();
                }
            }
            Org::ManageDevice(id, remove) => {
                self.device_dialog = Some(organization::device_management::Dialog::new(&self.organization, id, remove));
            }
            Org::UpdateDevice(id) => {
                self.pending_update = organization::UpdateConfirmation::new(&self.organization.state, id);
            }
            Org::OpenDevice(id) => self.connect_organization(id),
            Org::CopyHost => {
                self.status.clear();
                self.backend.action(ctx, Action::Copy, 0, &mut self.fields);
            }
            Org::CopyStandalone => {
                self.backend.action(ctx, Action::CopyRelayCode, 0, &mut self.fields);
                self.refresh();
                self.status.clear();
                let message: &str = match self.snapshot.relay_registration.as_ref().and_then(|host| host.copy_result) {
                    Some(true) => tr!("已复制独立中继连接码", "Standalone relay code copied"),
                    _ => tr!("无法复制中继连接码", "Could not copy the relay connection code"),
                };
                self.toast.push(message);
            }
            Org::CopyOrganization => {
                if let Some(code) = copy_route::local_code(&self.organization.state) {
                    ctx.copy_text(code);
                    self.status.clear();
                    self.toast.push(tr!("已复制组织服务连接码", "Organization device code copied"));
                }
            }
            #[cfg(target_os = "macos")]
            Org::MacHost => self.run(ctx, Action::MacHost, None),
            #[cfg(target_os = "macos")]
            Org::ToggleMacOrganizationHost => {
                let state = &self.organization.state;
                if state.signed_in && !state.busy {
                    let enabled = !state.settings.can_host;
                    if enabled {
                        if let Err(permission) = crate::macos_host::permissions(true) {
                            self.status = permission.message().into();
                            crate::macos_host::privacy_settings(permission);
                            return;
                        }
                    }
                    self.status.clear();
                    self.organization.set_mac_host(enabled);
                }
            }
        }
    }

    fn is_local_target(&self, routes: &[Endpoint]) -> bool {
        connection::is_local_target(
            routes,
            self.snapshot.host_address,
            self.snapshot.public_address,
            self.snapshot.relay_registration.as_ref().map(|entry| entry.target.as_str()),
        )
    }

    fn update_code_preview(&mut self) {
        let code = self.fields[FIELD_CODE].trim();
        if self.page == Page::Home && code.starts_with(copy_route::PREFIX) {
            self.preview.set_target(None);
            self.snapshot.preview = vec![match copy_route::resolve(&self.organization.state, code) {
                Ok(d) => format!("{}  {}  v{}", tr!("组织服务", "Organization"), d.name, d.version),
                Err(reason) => reason.into(),
            }];
            return;
        }
        let mut target = if self.page == Page::Home && !self.code_pending() {
            PreviewTarget::from_input(&self.fields[FIELD_CODE])
        } else {
            None
        };
        if matches!(&target, Some(PreviewTarget::Device(routes)) if self.is_local_target(routes)) {
            self.snapshot.status = tr!("这是本机的连接码，请输入另一台设备的连接码。", "This is your connection code. Enter another device's code.").into();
            target = None;
        }
        self.preview.set_target(target);
        self.preview.poll();
        self.snapshot.preview = self.preview.lines();
    }

    fn set_page(&mut self, page: Page) {
        if self.page != page {
            if self.page == Page::Account {
                self.account.cancel();
            }
            if self.page == Page::Organization {
                self.organization_page.cancel_account_join(&mut self.account);
                if !self.organization.state.signed_in
                    && (self.organization.state.busy || self.organization.state.challenge.is_some())
                {
                    self.organization.cancel_login();
                }
            }
            self.page = page;
            self.motion.enter();
            self.hover = None;
            self.menu = None;
            self.local_options_pressed = false;
        }
    }

    fn start_disconnect_notice(&mut self) {
        self.toast.push(tr!("已断开连接", "Disconnected"));
    }

    fn update_sessions(&mut self, ctx: &Context) {
        let mut disconnected = false;
        let organization = &mut self.organization;
        let backend = self.backend.as_mut();
        let status = &mut self.status;
        self.sessions.retain(|target, window| {
            let managed = if let Target::Organization(id) = target { Some(id.as_str()) } else { None };
            let mut session = window.lock();
            if session.update_expired() {
                if let Some(id) = managed { organization.cancel(id); }
                self.toast.push(tr!("等待被控端更新超时，请重新连接", "Remote update timed out. Please reconnect."));
                return false;
            }
            if session.close_requested(ctx) {
                if session.waiting_for_desktop() {
                    return false;
                }
                if let Some(id) = managed {
                    organization.cancel(id);
                }
                disconnected |= session.opened();
                return false;
            }
            if let Some(id) = managed.filter(|_| session.waiting_for_desktop()) {
                match session.poll_desktop_wait(&organization.state, id, Instant::now()) {
                    Ok(false) => {
                        ctx.request_repaint_after(std::time::Duration::from_secs(1));
                        drop(session);
                        window.show(ctx, true);
                        return true;
                    }
                    Ok(true) => {
                        session.remember_organization(
                            &organization.state.settings.url, id,
                            organization.state.relay_presets.as_ref(),
                        );
                        organization.connect(id.to_owned(), session.requested_bitrate(), false);
                    }
                    Err(reason) => {
                        self.toast.push(reason);
                        return false;
                    }
                }
            }
            if managed.is_none() && session.drive_code_retry() {
                ctx.request_repaint_after(std::time::Duration::from_millis(250));
            }
            let mut lifecycle = session.take_viewport_lifecycle();
            // Automatic candidates must see queued pause/exit events on the
            // active route before they are allowed to dial or take over.
            let mut active_polled = false;
            if let Some(id) = managed {
                session.update_switch_availability(organization);
                if session.automatic_switch_pending() {
                    lifecycle = session.poll().or(lifecycle);
                    active_polled = true;
                    if lifecycle.is_some() {
                        session.cancel_switch(organization);
                    }
                }
                if session.update_handover(organization, id) {
                    // A deferred draw may already have observed the old route's
                    // exit. The replacement has its own authenticated picture.
                    lifecycle = None;
                }
            }
            let lifecycle = if active_polled { lifecycle } else { session.poll().or(lifecycle) };
            match lifecycle {
                Some(Lifecycle::Connected) => {
                    if let Some(id) = managed {
                        session.report(organization, id, rcremote::hub::Phase::Active);
                    } else {
                        status.clear();
                    }
                }
                Some(Lifecycle::Failed(message)) => {
                    if let Some(id) = managed {
                        session.report(organization, id, rcremote::hub::Phase::Failed);
                        session.wait_for_update(&organization.state, id);
                    } else if session.schedule_code_retry() {
                        ctx.request_repaint_after(std::time::Duration::from_millis(250));
                    } else {
                        *status = message;
                        return false;
                    }
                }
                Some(Lifecycle::Disconnected) => {
                    if let Some(id) = managed {
                        session.cancel_switch(organization);
                        session.report(organization, id, rcremote::hub::Phase::Finished);
                    }
                    if managed.is_some_and(|id| session.wait_for_update(&organization.state, id)) {
                        ctx.request_repaint_after(std::time::Duration::from_secs(1));
                    } else if let Some(id) = managed.filter(|_| organization.state.online && session.retry()) {
                        session.reconnect(organization, id);
                    } else if managed.is_none() && session.schedule_code_retry() {
                        ctx.request_repaint_after(std::time::Duration::from_millis(250));
                    } else {
                        disconnected |= session.opened();
                        return false;
                    }
                }
                None => {}
            }

            if session.opened() {
                if let Some(id) = managed {
                    session.update_reallocation(organization, id);
                    session.update_automatic_relay(organization, id);
                    if let Some(deadline) = session.handover_deadline() {
                        ctx.request_repaint_after(deadline.saturating_duration_since(Instant::now()));
                    }
                }
                let pick_files = session.take_file_picker();
                drop(session);
                if let Some(connection) = pick_files {
                    let paths = backend.pick_files();
                    window.lock().send_picked_files(connection, paths);
                }
                window.show(ctx, managed.is_some());
            } else if managed.is_none() && !session.status().is_empty() && status != session.status() {
                *status = session.status().into();
            }
            true
        });
        if disconnected {
            self.start_disconnect_notice();
        }
    }
}

impl Controller {
    /// The window's size in the units the layout uses: logical points, which
    /// is what `egui` reports and what the painter draws in.
    fn surface(ctx: &Context) -> (i32, i32) {
        let size = ctx.input(|input| input.screen_rect().size());
        (size.x.round() as i32, size.y.round() as i32)
    }


}

impl Controller {
    /// Runs one action. `at` is where the pointer was, so a control with
    /// several parts knows which part was pressed.
    fn run(&mut self, ctx: &Context, action: Action, at: Option<(i32, i32)>) {
        let group = at.map_or(0, |point| self.layout.segment_of(action, point));
        self.run_choice(ctx, action, group, at);
    }

    // Native form controls supply their choice directly; canvas controls use hit testing.
    fn run_choice(&mut self, ctx: &Context, action: Action, group: u8, at: Option<(i32, i32)>) {
        use Action::*;
        self.motion.press(action, group);

        // Navigation belongs to the shared controller, so every platform has
        // the same pages.
        match action {
            #[cfg(windows)]
            ConfigureVirtualDisplay => {
                self.virtual_display.open();
                ctx.request_repaint();
                return;
            }
            ToggleDiagnosticOptOut => {
                self.status = match crate::telemetry::set_opted_out(!crate::telemetry::opted_out()) {
                    Ok(()) => String::new(),
                    Err(error) => tr!(
                        format!("无法保存诊断上传设置 / {error}"),
                        format!("Could not save diagnostic upload settings / {error}"),
                    ),
                };
                ctx.request_repaint();
                return;
            }
            Settings => {
                self.set_page(Page::Settings);
                let fields = &mut self.fields;
                self.backend.action(ctx, action, 0, fields);
                return;
            }
            Back => {
                let page = match self.page {
                    Page::Organization => self.organization_from,
                    Page::Account => self.account_from,
                    Page::RelayNode => Page::Settings,
                    Page::RelayHost => self.relay_from,
                    _ => Page::Home,
                };
                self.set_page(page);
                return;
            }
            Organization => {
                if self.page != Page::Organization {
                    self.organization_from = match self.page {
                        Page::Account if self.account_from == Page::Organization => self.organization_from,
                        Page::Account => self.account_from,
                        page => page,
                    };
                    self.set_page(Page::Organization);
                }
                return;
            }
            RelayHostPage => {
                #[cfg(target_os = "macos")]
                if self.snapshot.macos_host && self.backend.action(ctx, action, group, &mut self.fields) {
                    ctx.request_repaint();
                    return;
                }
                self.relay_from = self.page;
                self.backend.field_changed(FIELD_INVITATION, &self.fields[FIELD_INVITATION], ctx);
                self.set_page(Page::RelayHost);
                return;
            }
            RelayNodePage => {
                self.set_page(Page::RelayNode);
                return;
            }
            Appearance => {
                let choice = theme::Appearance::of(group);
                match theme::save_appearance(choice) {
                    Ok(()) => {
                        theme::set_appearance(choice);
                        self.status.clear();
                    }
                    Err(error) => self.status = tr!(format!("无法保存外观设置 / {error}"), format!("Could not save appearance / {error}")),
                }
                return;
            }
            Language => {
                match locale::choose(locale::Language::from_index(group)) {
                    Ok(()) => {
                        self.status.clear();
                        ctx.request_repaint();
                    }
                    Err(error) => self.status = tr!(
                        format!("无法保存语言设置 / {error}"),
                        format!("Could not save the language preference / {error}"),
                    ),
                }
                return;
            }
            _ => {}
        }
        if action == ToggleNote {
            let row = at.and_then(|point| self.layout.note_of(point));
            self.note_row = match (self.note_row, row) {
                (Some(open), Some(row)) if open == row => None,
                (_, Some(row)) => Some(row),
                (open, None) => open,
            };
            return;
        }
        if action == PasteCode {
            let text = ctx.input(|i| i.events.iter().find_map(|event| match event {
                egui::Event::Paste(text) => Some(text.clone()),
                _ => None,
            }));
            if let Some(text) = text {
                if text.trim().encode_utf16().count() <= 768 {
                    self.fields[FIELD_CODE] = text.trim().to_owned();
                    self.status.clear();
                } else {
                    self.status = tr!("剪贴板内容太长，请只复制连接码", "The clipboard text is too long. Copy only the connection code.").into();
                }
            } else {
                ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaste);
            }
            return;
        }
        if action == Connect {
            self.connect();
            return;
        }
        if action == CancelConnect {
            self.cancel_code();
            return;
        }
        self.backend.action(ctx, action, group, &mut self.fields);
    }
}

impl Controller {
    /// The rectangle of a text field, if the page shows one.
    fn field_rect(&self, layout: &Layout, index: usize) -> Option<RECT> {
        match index {
            FIELD_CODE => layout.home().then_some(layout.input),
            FIELD_NODE_PORT => layout.relay_inputs[0],
            FIELD_NODE_ADDRESS => layout.relay_inputs[1],
            FIELD_INVITATION => layout.relay_inputs[2],
            _ => None,
        }
    }

    /// The native-feeling text field: a painted frame with `egui`'s editor
    /// inside it, vertically centred like the original control.
    fn field(&mut self, ui: &mut egui::Ui, layout: &Layout, index: usize, secret: bool, cue: &str) {
        let Some(rect) = self.field_rect(layout, index) else { return };
        let dpi = layout.dpi;
        let p = |n| scale(n, dpi);
        // The field's own text uses the figures face; the cue and any Chinese
        // fall back to the system sans through the proportional family.
        let font = egui::FontId::new(p(17) as f32, egui::FontFamily::Name("cjk".into()));
        let area = rect.rect();
        let read_only = self.backend.field_read_only(index);
        ui.scope_builder(egui::UiBuilder::new().max_rect(area), |ui| {
            ui.set_clip_rect(ui.clip_rect().intersect(area));
            let pal = theme::palette();
            ui.visuals_mut().override_text_color = Some(theme::color(pal.ink));
            ui.visuals_mut().selection.bg_fill = theme::color(pal.bar_chip);
            ui.visuals_mut().selection.stroke.color = theme::color(pal.ink);
            let edit = egui::TextEdit::singleline(&mut self.fields[index])
                .id(egui::Id::new(("connection-field", index)))
                .font(font)
                .hint_text(cue)
                .password(secret)
                .char_limit(768)
                .frame(false)
                .margin(egui::Margin::symmetric(p(8) as i8, 0))
                .min_size(area.size())
                .vertical_align(egui::Align::Center)
                .interactive(ui.is_enabled() && !read_only);
            let response = ui.put(area, edit);
            if response.has_focus() && !read_only && layout.style == theme::ThemeStyle::Endfield {
                let tint = if index == FIELD_CODE { pal.accent } else { pal.trace };
                ui.painter().rect_stroke(area, 10, egui::Stroke::new(2.0_f32, theme::color(tint)), egui::StrokeKind::Inside);
            }
            if response.changed() {
                self.status.clear();
                let text = self.fields[index].clone();
                self.backend.field_changed(index, &text, ui.ctx());
            }
            if ui.is_enabled() && response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                self.submit(ui.ctx(), index);
            }
        });
    }

    /// Enter in a field does what the field's main button does.
    fn submit(&mut self, ctx: &Context, index: usize) {
        match index {
            FIELD_CODE => self.connect(),
            FIELD_NODE_PORT | FIELD_NODE_ADDRESS => {
                let fields = &mut self.fields;
                self.backend.action(ctx, Action::NodeToggle, 0, fields);
            }
            FIELD_INVITATION => {
                let fields = &mut self.fields;
                self.backend.action(ctx, Action::RegistrationToggle, 0, fields);
            }
            _ => {}
        }
    }
}

impl Controller {
    #[cfg(test)]
    fn frame(&mut self, ctx: &Context, style: theme::ThemeStyle) {
        self.draw_frame(ctx, style);
    }

    /// One frame: rebuild the snapshot, paint the page, then take input.
    fn draw_frame(&mut self, ctx: &Context, style: theme::ThemeStyle) {
        self.refresh();
        let close_modal = self.backend.handle_window(ctx);
        // Account, sessions, host state and update handoffs run before this
        // point. Only skip painting and animating the hidden launcher.
        if self.backend.root_hidden() {
            self.menu = None;
            self.local_options_pressed = false;
            return;
        }
        let update_modal = self.pending_update.is_some();
        if close_modal || self.snapshot.update_prompt.is_some() {
            self.pending_update = None;
        } else if let Some(dialog) = &self.pending_update {
            if let Some(confirm) = dialog.show(ctx, &self.organization.state) {
                if confirm { self.organization.request_update(dialog.id.clone()); }
                self.pending_update = None;
            }
        }
        let device_modal = self.device_dialog.is_some();
        if let Some(dialog) = &mut self.device_dialog {
            if close_modal || update_modal || self.snapshot.update_prompt.is_some() {
                self.device_dialog = None;
            } else if let Some(removed) = dialog.show(ctx, &self.organization) {
                if removed {
                    self.sessions.remove(&Target::Organization(dialog.id.clone()));
                    self.toast.push(tr!("设备已删除，组织登录授权已撤销。", "Device removed. Organization access revoked."));
                }
                self.device_dialog = None;
            }
        }
        let close_modal = close_modal || update_modal || device_modal;
        if let Some(panel) = self.admin_panel.as_mut() {
            if !close_modal && self.snapshot.update_prompt.is_none() {
                if !panel.draw(ctx, &self.organization) {
                    self.admin_panel = None;
                    ctx.request_repaint();
                }
                self.toast.draw(ctx);
                return;
            }
        }
        #[cfg(windows)]
        let close_modal = if !close_modal
            && self.page == Page::Settings
            && self.snapshot.settings_platform == super::state::SettingsPlatform::Windows
            && !self.organization_page.confirming_logout()
            && self.snapshot.update_prompt.is_none()
            && self.virtual_display.is_open()
        {
            self.virtual_display.show(ctx, style);
            true
        } else {
            close_modal
        };
        if close_modal {
            // The dialog has handled its buttons and Escape. A losing-focus
            // editor must not see the same Enter, paste, or IME event below.
            ctx.input_mut(|i| i.events.clear());
        }
        self.update_code_preview();
        let message = if self.snapshot.connecting {
            super::toast::notice(ctx, &organization::localize_status(&self.snapshot.status));
            ""
        } else if self.page == Page::RelayHost && !self.snapshot.relay_registration_notice.is_empty() {
            &self.snapshot.relay_registration_notice
        } else {
            &self.snapshot.status
        };
        self.toast.observe(&organization::localize_status(message));
        if style == theme::ThemeStyle::Apple {
            self.local_options_pressed = false;
            self.apple_frame(ctx, close_modal);
            self.toast.draw(ctx);
            return;
        }
        match self.page {
            Page::RelayNode => super::toast::notice(ctx, &self.snapshot.relay_node_status),
            Page::RelayHost => super::toast::notice(ctx, &self.snapshot.relay_registration_status),
            Page::Home if !self.snapshot.organization_home => {
                if let Some(peer) = &self.snapshot.controller {
                    super::toast::notice(
                        ctx,
                        &format!("{}  {peer}", tr!("正在被控制", "Under remote control")),
                    );
                }
                if let super::state::PublicStatus::Unavailable(reason) = &self.snapshot.public_status {
                    super::toast::notice(ctx, reason);
                }
            }
            _ => {}
        }
        let (width, height) = Self::surface(ctx);
        let mut layout = Layout::for_style(theme::rc(0, 0, width, height), 96, &self.snapshot, style);
        let snapshot = self.snapshot.clone();
        let mut canvas_click = None;
        let copy_was_open = copy_route::open(ctx);
        if !layout.home() || close_modal { copy_route::close(ctx); }
        let mut account_input = organization::Page::menu_open(ctx);
        let popup_blocking = account_input || copy_was_open || self.menu.is_some();
        let account_area = {
            let width_to_right = width - 27 - scale(312, layout.dpi) - layout.crumb_width;
            let button_width = organization::Page::account_width(
                ctx,
                &self.organization.state,
                self.account.identity.as_ref(),
                width_to_right.clamp(106, 280) as f32,
            );
            let account_height = 37.0;
            egui::Rect::from_min_size(
                egui::pos2(
                    width as f32 - button_width - 27.0,
                    (layout.header.bottom as f32 - account_height) / 2.0,
                ),
                egui::vec2(button_width, account_height),
            )
        };

        if layout.home() {
            if let Some(settings) = layout.buttons.iter_mut().find(|b| b.action == Action::Settings) {
                let right = account_area.left() as i32 - 10;
                settings.rect.left = right - 44;
                settings.rect.right = right;
            }
        }
        let modal_active = close_modal || self.organization_page.confirming_logout() || snapshot.update_prompt.is_some();
        #[cfg(windows)]
        let hardware_dialog = !modal_active
            && layout.page == Page::Settings
            && snapshot.settings_platform == super::state::SettingsPlatform::Windows
            && self.note_row == Some(super::layout::SettingRow::Update as u8);
        #[cfg(windows)]
        let modal_active = modal_active || hardware_dialog;
        let primary_press = ctx.input(|i| i.events.iter().find_map(|event| match event {
            egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: true, .. } => Some(*pos),
            _ => None,
        }));
        account_input |= primary_press.is_some_and(|pos| account_area.contains(pos));
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ctx, |ui| {
                if modal_active {
                    ui.disable();
                }
                // Keep native click semantics on the hand-painted surface. A release
                // outside the original target must never commit an action.
                let copy = layout.buttons.iter()
                    .find(|b| b.action == Action::Copy && b.enabled && self.menu.is_none())
                    .map(|b| ui.interact(b.rect.rect(), egui::Id::new("standalone-copy-code"), egui::Sense::click()));
                if !modal_active {
                    let click = layout.interact_controls(ui);
                    if popup_blocking || account_input {
                        // Keep the hit regions registered for the first frame after
                        // dismissal. The popup owns this entire press/release.
                        layout.interaction = None;
                    } else {
                        canvas_click = click;
                    }
                }
                let hover = if let Some(feedback) = &mut layout.interaction {
                    if let Some(response) = &copy {
                        let key = Some((Action::Copy, 0));
                        if response.hovered() { feedback.hover = key; }
                        if response.has_focus() { feedback.focus = key; }
                        if response.is_pointer_button_down_on() && response.contains_pointer() { feedback.pressed = key; }
                    }
                    feedback.hover
                } else { None };
                if hover != self.hover {
                    self.hover = hover;
                    self.motion.hover(hover);
                }
                if hover.is_some() {
                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                let focus = layout.interaction.as_ref().and_then(|f| f.focus);
                let motion = self.motion.sample();
                let painter = ui.painter().clone();
                let canvas = Canvas::for_page(painter, ctx, &layout, snapshot.organization_home);
                view::chrome(&canvas, &layout, &snapshot, hover, focus, motion, account_area.left() as i32);
                let action = ui.scope_builder(egui::UiBuilder::new().max_rect(account_area), |ui| {
                    self.organization_page.account(
                        ui,
                        &self.organization.state,
                        self.account.identity.as_ref(),
                        account_area.width(),
                    )
                }).inner;
                // Keep ownership through the release or Escape that dismissed the popup.
                account_input |= organization::Page::menu_open(ctx) || action.is_some();
                if let Some(action) = action {
                    self.organization_action(ctx, action);
                    // Retire the foreground menu hit regions before the next input.
                    ctx.request_repaint();
                }
                if account_input {
                    ui.disable();
                }
                if layout.page == Page::Settings {
                    if ui.is_enabled() {
                        view::unsupported_setting_hints(ui, &layout, &snapshot);
                    }
                }
                if matches!(layout.page, Page::Organization | Page::Account) {
                    let side = ((width - 760) / 2).max(28);
                    let rect = theme::rc(side, layout.header.bottom + theme::STRIP_H + 24, width - side, height - 18).rect();
                    ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
                        ui.set_clip_rect(rect);
                        let action = if layout.page == Page::Account {
                            self.organization_page.draw_login(ui, &mut self.account)
                        } else {
                            self.organization_page.draw(ui, &mut self.organization, &mut self.account)
                        };
                        if let Some(action) = action {
                            self.organization_action(ctx, action);
                        }
                    });
                }
                if layout.home() && snapshot.organization_home {
                    let side = ((width - 1080) / 2).max(28);
                    let rect = theme::rc(side, layout.header.bottom + theme::STRIP_H + 24, width - side, height - 18).rect();
                    ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
                        let old_code = self.fields[FIELD_CODE].clone();
                        let action = organization::dashboard(
                            ui,
                            &snapshot,
                            &self.organization.state,
                            &mut self.fields[FIELD_CODE],
                            &listed_devices(
                                &self.organization.state.devices,
                                &self.organization.state.boot_devices,
                                &self.organization.state.offline_devices,
                                &self.sessions,
                            ),
                        );
                        if old_code != self.fields[FIELD_CODE] {
                            self.status.clear();
                        }
                        if let Some(action) = action {
                            self.organization_action(ctx, action);
                        }
                    });
                }
                // Editors share the page layer. Only their individual rectangles take input.
                if layout.home() && !snapshot.organization_home {
                    if let Some(response) = copy {
                        if let Some(action) = copy_route::picker(ui, response, &snapshot, &self.organization.state) {
                            self.organization_action(ctx, action);
                        }
                    }
                    self.field(ui, &layout, FIELD_CODE, true, tr!("粘贴到这里", "Paste here"));
                }
                for index in [FIELD_NODE_PORT, FIELD_NODE_ADDRESS, FIELD_INVITATION] {
                    let cue = match index {
                        FIELD_NODE_PORT => "9100",
                        FIELD_NODE_ADDRESS => tr!("域名或 IP:端口", "Hostname or IP:port"),
                        _ => tr!("粘贴节点接入信息", "Paste the relay node code"),
                    };
                    if self.field_rect(&layout, index).is_some() {
                        self.field(ui, &layout, index, index == FIELD_INVITATION, cue);
                    }
                }
            });

        #[cfg(windows)]
        if hardware_dialog && super::hardware_encoder_settings::endfield_modal(ctx) {
            self.note_row = None;
            ctx.request_repaint();
        }

        let confirming_logout = self.organization_page.confirming_logout();
        if !close_modal && confirming_logout {
            if let Some(action) = self.organization_page.confirm_logout(ctx, self.organization.state.signed_in) {
                self.organization_action(ctx, action);
            }
        }
        let update_prompt = snapshot.update_prompt.as_deref().filter(|_| !close_modal && !confirming_logout);
        if let Some(version) = update_prompt {
            if let Some(action) = update_prompt_action(ctx, version, snapshot.update_migration) {
                self.backend.action(ctx, action, 0, &mut self.fields);
                ctx.request_repaint();
            }
        }
        self.layout = layout;
        if !account_input && !modal_active && !confirming_logout && !copy_was_open && !copy_route::open(ctx) {
            let local_options_click = self.local_options_click(ctx).or_else(|| {
                if matches!(canvas_click, Some((Action::LocalOptions, _))) {
                    self.layout.buttons.iter().find(|b| b.action == Action::LocalOptions).map(|b| b.rect)
                } else { None }
            });
            let menu_was_open = self.local_menu(ctx);
            // Draw an existing popup before applying a new click so the
            // release that opens it cannot dismiss it or activate a row.
            if let Some(anchor) = local_options_click {
                self.menu = (!menu_was_open).then_some(anchor);
                ctx.request_repaint();
            } else if !menu_was_open {
                if let Some((action, point)) = canvas_click {
                    self.run(ctx, action, Some(point));
                    ctx.request_repaint();
                } else {
                    self.escape(ctx);
                }
            }
        } else {
            self.local_options_pressed = false;
        }

        if self.preview.pending() {
            ctx.request_repaint_after(POLL_INTERVAL);
        }
        if self.motion.active() {
            ctx.request_repaint();
        }
        self.toast.draw(ctx);
    }
}

fn update_prompt_action(ctx: &Context, version: &str, migration: bool) -> Option<Action> {
    let colors = theme::palette();
    let ink = theme::color(colors.ink);
    let modal = egui::Modal::new(egui::Id::new("update-reminder"))
        .frame(egui::Frame::new().corner_radius(24).inner_margin(22).fill(theme::color(colors.panel))
            .stroke(egui::Stroke::new(1.0_f32, theme::color(colors.rule))))
        .show(ctx, |ui| {
            ui.set_width((ctx.screen_rect().width() - 72.0).clamp(220.0, 408.0));
            ui.spacing_mut().item_spacing = egui::vec2(10.0, 10.0);
            let text = |label: &str, size, face: theme::Face| {
                egui::RichText::new(label).font(face.id(size)).color(ink)
            };
            let title = if migration { tr!("完成系统服务安装", "Complete system service installation").into() }
                else { tr!(format!("RCRemote {version} 已发布"), format!("RCRemote {version} is available")) };
            let detail = if migration {
                tr!("将保留现有配置并迁移到系统安装目录，配置 UAC 安全桌面服务。Windows 会请求管理员确认，完成后重启 RCRemote。", "Keep your settings and move to the system installation directory with the UAC secure desktop service. Windows will request administrator approval, then RCRemote will restart.")
            } else { tr!("下载后将重启 RCRemote，正在进行的连接会断开。", "RCRemote will restart after downloading. Active connections will close.") };
            ui.label(text(&title, 22, theme::Face::Bold));
            ui.label(text(detail, 15, theme::Face::Body));
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                let later = egui::Button::new(text(tr!("稍后", "Later"), 15, theme::Face::Body))
                    .fill(theme::color(colors.chip));
                let update = egui::Button::new(text(tr!("立即更新", "Update now"), 15, theme::Face::Bold)
                    .color(theme::color(colors.on_accent)))
                    .fill(theme::color(colors.accent));
                let later = ui.add_sized([86.0, 44.0], later.corner_radius(22)).clicked();
                let update = ui.add_sized([124.0, 44.0], update.corner_radius(22)).clicked();
                (later, update)
            }).inner
        });
    let (later, update) = modal.inner;
    if update {
        Some(Action::ConfirmUpdate)
    } else if later || modal.should_close() {
        Some(Action::DeferUpdate)
    } else {
        None
    }
}

impl Controller {
    fn local_options_click(&mut self, ctx: &Context) -> Option<RECT> {
        use egui::{Event, PointerButton};

        let Some(anchor) = self.layout.buttons.iter()
            .find(|b| b.action == Action::LocalOptions && b.enabled).map(|b| b.rect)
        else {
            self.local_options_pressed = false;
            return None;
        };
        let rect = anchor.rect();
        ctx.input(|input| {
            if !input.focused {
                self.local_options_pressed = false;
                return None;
            }
            let mut click = None;
            for event in &input.events {
                match *event {
                    Event::PointerButton { pos, button: PointerButton::Primary, pressed: true, .. } => {
                        self.local_options_pressed = rect.contains(pos);
                    }
                    Event::PointerButton { pos, button: PointerButton::Primary, pressed: false, .. } => {
                        if std::mem::take(&mut self.local_options_pressed) && rect.contains(pos) {
                            click = Some(anchor);
                        }
                    }
                    Event::PointerMoved(pos) if !rect.contains(pos) => self.local_options_pressed = false,
                    Event::PointerGone | Event::WindowFocused(false) => self.local_options_pressed = false,
                    _ => {}
                }
            }
            click
        })
    }

    fn local_menu(&mut self, ctx: &Context) -> bool {
        let Some(anchor) = self.menu else { return false };
        let menu_size = egui::vec2(242.0, 158.0);
        let gap = 6.0;
        let mut corner = egui::pos2(anchor.left as f32 - gap, anchor.bottom as f32);
        if let Some(copy) = self.layout.buttons.iter().find(|button| button.action == Action::Copy) {
            // Leave the copy target clear as the folder menu grows to fit touch rows.
            let copy = copy.rect.rect();
            let below_copy = copy.bottom() + gap + menu_size.y;
            if below_copy <= ctx.screen_rect().bottom() - gap {
                corner.y = corner.y.max(below_copy);
            } else {
                corner.x = corner.x.min(copy.left() - gap);
            }
        }
        let palette = theme::palette();
        let response = egui::Area::new(egui::Id::new("local-folders"))
            .order(egui::Order::Foreground)
            .default_size(menu_size)
            .pivot(egui::Align2::RIGHT_BOTTOM)
            .fixed_pos(corner)
            .show(ctx, |ui| {
                use super::dropdown::{self, Icon};
                dropdown::style(ui);
                egui::Frame::popup(ui.style()).fill(theme::color(palette.panel))
                    .corner_radius(12).stroke((1.0_f32, theme::color(palette.rule))).show(ui, |ui| {
                    ui.set_width(228.0);
                    for (label, path) in [
                        (tr!("打开保存位置", "Open destination"), crate::paths::direct_dir()),
                        (tr!("旧版接收目录", "Legacy Received folder"), crate::paths::received_dir()),
                        (tr!("旧版共享目录", "Open Shared folder"), crate::paths::shared_dir()),
                    ] {
                        if dropdown::item(ui, Icon::Folder, label, true, false).clicked() {
                            if let Err(error) = super::open_folder(&path) {
                                self.status = tr!(format!("无法打开目录 / {error}"), format!("Could not open folder / {error}"));
                            }
                            self.menu = None;
                        }
                    }
                });
            }).response;
        let escape = ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        let released_outside = ctx.input(|i| i.pointer.primary_released()
            && i.pointer.interact_pos().is_some_and(|pos| !response.rect.contains(pos)));
        if released_outside || response.clicked_elsewhere() || escape {
            self.menu = None;
        }
        if self.menu.is_none() {
            ctx.request_repaint();
        }
        true
    }

    /// Escape backs out of the current connection or page.
    fn escape(&mut self, ctx: &Context) {
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
            if self.code_pending() {
                self.cancel_code();
            } else if self.page != Page::Home {
                self.run(ctx, Action::Back, None);
            }
        }
    }
}

impl eframe::App for Controller {
    fn update(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        self.native_styles.sync(ctx);
        self.update_account(ctx);
        self.update_organization(ctx);
        self.update_sessions(ctx);
        self.draw_frame(ctx, theme::theme_style());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_reuses_the_pending_session_for_equivalent_codes() {
        use rcremote::conncode;
        let mut app = Controller::new(String::new(), Box::new(NoBackend));
        let token = "ABCD-EFGH-2345";
        let direct = "127.0.0.1:9000";
        let relay = "rcr-relay://localhost:9100/0123456789abcdef0123456789abcdef";
        let relay_token = "abcdef0123456789abcdef0123456789";
        let compact = conncode::encode_compact([127, 0, 0, 1].into(), 9000, token).unwrap();
        for (address, token, aliases) in [
            (direct, token, vec![
                compact.to_ascii_lowercase().replace('-', ""), compact,
                conncode::encode("127.0.0.1", 9000, token), format!("  {direct}\t{token}  "),
            ]),
            (relay, relay_token, vec![format!("{relay}/{relay_token}"), format!("{relay}  {relay_token}")]),
        ] {
            let pending = app.new_session("existing".into());
            app.sessions.insert(Target::Code(session::code_key(address, token)), pending);
            let allocated = app.next_session;
            for alias in aliases {
                app.fields[FIELD_CODE].clone_from(&alias);
                app.connect();
                assert_eq!(app.next_session, allocated);
                assert!(app.status.is_empty());
                assert_eq!(app.fields[FIELD_CODE], alias);
            }
        }
        assert_eq!(app.sessions.len(), 2);
        assert!(app.code_pending());
        app.cancel_code();
        assert!(!app.code_pending());
    }

    #[test]
    fn session_keys_do_not_merge_different_credentials_or_routes() {
        let room = "0123456789abcdef0123456789abcdef";
        let token = "abcdef0123456789abcdef0123456789";
        let address = format!("rcr-relay://localhost:9100/{room}");
        let key = session::code_key(&address, token);
        for (address, credential) in [
            (address.clone(), token.to_ascii_uppercase()),
            (address.replace(":9100", ":9101"), token.into()),
            (address.replace(room, &room.to_ascii_uppercase()), token.into()),
            (address.replace("rcr-relay:", "relay:"), token.into()),
        ] {
            assert_ne!(key, session::code_key(&address, &credential));
        }
        assert_ne!(session::code_key("host:9000", "ABCD-EFGH-2345"),
                   session::code_key("host:9000", "ABCDEFGH2345"));
    }

    fn input() -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(980.0, 610.0))),
            ..Default::default()
        }
    }

    mod input_layers {
        use super::*;
        use egui::{Event, Key, Modifiers, Pos2, Rect};
        use std::{cell::RefCell, rc::Rc};
        use theme::ThemeStyle;

        #[derive(Clone, Default)]
        struct RecordingBackend(Rc<RefCell<Vec<Action>>>, Rc<std::cell::Cell<bool>>);

        impl Backend for RecordingBackend {
            fn root_hidden(&self) -> bool { self.1.get() }
            fn snapshot(&mut self, out: &mut Snapshot) {
                out.host_code = "test-lan".into();
                // These input-layer regressions need an actionable startup switch.
                out.settings_platform = crate::gui::state::SettingsPlatform::Windows;
            }
            fn action(&mut self, _: &Context, action: Action, _: u8, _: &mut [String; 4]) -> bool {
                self.0.borrow_mut().push(action);
                true
            }
            fn seed_fields(&mut self, _: &mut [String; 4]) {}
            fn field_changed(&mut self, _: usize, _: &str, _: &Context) {}
            fn field_read_only(&self, _: usize) -> bool { false }
            fn pick_files(&mut self) -> Vec<std::path::PathBuf> { vec![] }
        }

        struct Window {
            ctx: Context,
            app: Controller,
            style: ThemeStyle,
            backend: RecordingBackend,
        }

        impl Window {
            fn new(page: Page, style: ThemeStyle) -> Self {
                let ctx = Context::default();
                theme::load_fonts(&ctx);
                let backend = RecordingBackend::default();
                let mut app = Controller::new(String::new(), Box::new(backend.clone()));
                app.account.identity = None;
                app.organization.state.signed_in = false;
                app.set_page(page);
                let mut window = Self { ctx, app, style, backend };
                window.frame(vec![]);
                window
            }

            fn frame(&mut self, events: Vec<Event>) -> egui::FullOutput {
                self.ctx.run(egui::RawInput { events, ..input() }, |ctx| self.app.frame(ctx, self.style))
            }

            fn pointer(&mut self, pos: Pos2, pressed: bool) {
                self.frame(vec![Event::PointerMoved(pos), Event::PointerButton {
                    pos, button: egui::PointerButton::Primary, pressed, modifiers: Modifiers::NONE,
                }]);
            }

            fn button(&self, action: Action) -> Rect {
                self.app.layout.buttons.iter().find(|b| b.action == action).unwrap().rect.rect()
            }

            fn open_account_menu(&mut self) -> egui::FullOutput {
                let chip = label_rect(&self.frame(vec![]), "⋯").center();
                self.pointer(chip, true);
                self.pointer(chip, false);
                let output = self.frame(vec![]);
                assert!(organization::Page::menu_open(&self.ctx));
                output
            }
        }

        #[test]
        fn launcher_switch_only_commits_a_complete_click() {
            let mut w = Window::new(Page::Settings, ThemeStyle::Endfield);
            let pos = w.button(Action::ToggleStartup).center();
            w.pointer(pos, true);
            assert!(w.backend.0.borrow().is_empty());
            assert_eq!(w.app.layout.interaction.as_ref().unwrap().pressed, Some((Action::ToggleStartup, 0)));
            w.pointer(egui::pos2(4.0, 4.0), false);
            assert!(w.backend.0.borrow().is_empty());
            w.pointer(pos, true);
            w.pointer(pos, false);
            assert_eq!(&*w.backend.0.borrow(), &[Action::ToggleStartup]);
        }

        #[test]
        fn waiting_on_a_boot_device_keeps_one_window_and_cancels_offline() {
            let mut w = Window::new(Page::Home, ThemeStyle::Endfield);
            let state = &mut w.app.organization.state;
            state.signed_in = true;
            state.online = true;
            state.github_id = 7;
            state.account = "test".into();
            state.settings.url = "https://hub.example.org".into();
            state.boot_devices.push(rcremote::hub::BootDevice {
                id: "fixture".into(), name: "Desk-7".into(),
            });
            let pos = label_rect(&w.frame(vec![]), "就绪后连接").center();
            w.pointer(pos, true);
            w.pointer(pos, false);
            let target = Target::Organization("fixture".into());
            assert!(w.app.sessions[&target].lock().waiting_for_desktop());
            assert!(!w.app.organization.state.connecting);
            let pos = label_rect(&w.frame(vec![]), "打开会话").center();
            w.pointer(pos, true);
            w.pointer(pos, false);
            assert_eq!(w.app.sessions.len(), 1);
            assert_eq!(w.app.next_session, 1);
            w.app.organization.state.boot_devices.clear();
            w.app.update_sessions(&w.ctx);
            assert!(w.app.sessions.is_empty());
            assert!(!w.app.organization.state.connecting);
        }

        #[test]
        fn home_editor_and_labels_are_ready_on_entry() {
            let mut w = Window::new(Page::Home, ThemeStyle::Endfield);
            w.app.motion.enter();
            let output = w.frame(vec![]);
            assert!(label_rect(&output, "连接远端设备").is_positive());
            assert!(label_rect(&output, "粘贴到这里").is_positive());
        }

        fn label_rect(output: &egui::FullOutput, label: &str) -> Rect {
            output.shapes.iter().rev().find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == label => Some(shape.clip_rect),
                _ => None,
            }).expect("visible control label")
        }

        fn key(key: Key, pressed: bool) -> Event {
            Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: Modifiers::NONE }
        }

        fn primary(pos: Pos2, pressed: bool) -> Event {
            Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Modifiers::NONE }
        }

        #[test]
        fn local_options_survives_opening_release_until_next_toggle_or_escape() {
            let mut w = Window::new(Page::Home, ThemeStyle::Endfield);
            let opener = w.button(Action::LocalOptions).center();
            w.pointer(opener, true);
            w.frame(vec![]);
            w.pointer(opener, false);
            assert!(w.app.menu.is_some(), "opening release is not an outside click");
            w.frame(vec![Event::PointerMoved(egui::pos2(5.0, 80.0))]);
            w.frame(vec![]);
            assert!(w.app.menu.is_some());
            w.pointer(opener, true);
            w.pointer(opener, false);
            assert!(w.app.menu.is_none());

            w.pointer(opener, true);
            w.pointer(opener, false);
            assert!(w.app.menu.is_some());
            w.frame(vec![key(Key::Escape, true)]);
            assert!(w.app.menu.is_none());
        }

        #[test]
        fn local_options_consumes_outside_click_before_copy_picker() {
            let mut w = Window::new(Page::Home, ThemeStyle::Endfield);
            w.app.motion = Motion::new(false);
            w.frame(vec![]);
            let opener = w.button(Action::LocalOptions).center();
            let copy = w.button(Action::Copy).center();
            w.pointer(opener, true);
            w.pointer(opener, false);
            w.frame(vec![]);
            assert!(w.app.menu.is_some());
            w.pointer(copy, true);
            w.pointer(copy, false);
            assert!(w.app.menu.is_none());
            assert!(!copy_route::open(&w.ctx));
            w.frame(vec![]);
            w.pointer(copy, true);
            w.pointer(copy, false);
            assert!(copy_route::open(&w.ctx));
            assert!(!w.backend.0.borrow().contains(&Action::Copy));
            w.frame(vec![]);
            let output = w.frame(vec![]);
            let lan = label_rect(&output, tr!("局域网", "LAN")).center();
            label_rect(&output, tr!("独立中继", "Standalone Relay"));
            w.pointer(lan, true);
            w.pointer(lan, false);
            assert!(!copy_route::open(&w.ctx));
            assert_eq!(w.backend.0.borrow().as_slice(), &[Action::Copy]);
        }

        #[cfg(windows)]
        #[test]
        fn organization_picker_only_copies_after_selecting_a_route() {
            let mut w = Window::new(Page::Home, ThemeStyle::Endfield);
            w.ctx.style_mut(|style| style.animation_time = 0.0);
            w.app.organization.state.signed_in = true;
            w.app.organization.state.online = true;
            w.app.organization.state.local_device_id = Some("device1".into());
            w.frame(vec![]);
            let opener = label_rect(&w.frame(vec![]), tr!("允许他人访问", "Share this device"));
            w.pointer(opener.center(), true);
            w.pointer(opener.center(), false);
            assert!(copy_route::open(&w.ctx));
            w.frame(vec![]);
            let output = w.frame(vec![]);
            let lan = label_rect(&output, tr!("局域网", "LAN"));
            let org = label_rect(&output, tr!("组织服务", "Organization"));
            assert_eq!(lan.x_range(), org.x_range());
            assert!((lan.center().x - opener.center().x).abs() < 1.0);
            assert!(lan.width() > opener.width() - 20.0);
            let panel_fill = theme::color(theme::palette().panel);
            assert!(output.shapes.iter().any(|s| matches!(&s.shape,
                egui::Shape::Rect(r) if r.fill == panel_fill && r.rect.contains_rect(lan) && r.rect.contains_rect(org))));
            assert!(!output.shapes.iter().any(|s| matches!(&s.shape,
                egui::Shape::Text(t) if t.galley.text() == tr!("独立中继", "Standalone Relay"))));
            w.pointer(org.center(), true);
            let selection = w.frame(vec![primary(org.center(), false)]);
            assert!(selection.platform_output.commands.iter().any(|cmd| matches!(cmd,
                egui::OutputCommand::CopyText(code) if code == "RCR-DEV-device1")));
            assert!(!copy_route::open(&w.ctx));
            assert!(w.backend.0.borrow().is_empty());
        }

        #[test]
        fn relay_settings_return_to_settings() {
            let mut w = Window::new(Page::Settings, ThemeStyle::Endfield);
            for action in [Action::RelayHostPage, Action::RelayNodePage] {
                w.app.run(&w.ctx, action, None);
                assert!(matches!(w.app.page, Page::RelayHost | Page::RelayNode));
                w.app.run(&w.ctx, Action::Back, None);
                assert_eq!(w.app.page, Page::Settings);
            }
        }

        #[cfg(target_os = "macos")]
        #[test]
        fn macos_share_button_opens_host_controls() {
            let mut w = Window::new(Page::Home, ThemeStyle::Endfield);
            w.app.backend = Box::new(crate::gui::macos::MacBackend::default());
            w.frame(vec![]);
            let share = w.button(Action::MacHost).center();
            w.pointer(share, true);
            w.pointer(egui::pos2(4.0, 4.0), false);
            w.frame(vec![]);
            let cancelled = w.frame(vec![]);
            assert!(!cancelled.shapes.iter().any(|shape| matches!(&shape.shape,
                egui::Shape::Text(text) if text.galley.text() == tr!("开始共享", "Start Sharing"))));
            w.pointer(share, true);
            w.pointer(share, false);
            // Allow the first sizing pass even with a single-pass egui backend.
            w.frame(vec![]);
            let output = w.frame(vec![]);
            assert!(output.shapes.iter().any(|shape| matches!(&shape.shape,
                egui::Shape::Text(text) if text.galley.text() == tr!("开始共享", "Start Sharing"))));
        }

        #[test]
        fn apple_relay_editors_and_back_button_both_receive_clicks() {
            for (page, field, destination) in [
                (Page::RelayNode, FIELD_NODE_PORT, Page::Settings),
                (Page::RelayHost, FIELD_INVITATION, Page::Home),
            ] {
                let mut w = Window::new(page, ThemeStyle::Apple);
                let editor = w.ctx.read_response(egui::Id::new(("connection-field", field))).unwrap().rect.center();
                w.pointer(editor, true);
                w.pointer(editor, false);
                w.frame(vec![Event::Text("123".into())]);
                assert_eq!(w.app.fields[field], "123");
                let back = w.frame(vec![]).shapes.iter().find_map(|s| match &s.shape {
                    egui::Shape::Text(t) if t.galley.text() == "返回" => Some(t.visual_bounding_rect().center()),
                    _ => None,
                }).unwrap();
                w.pointer(back, true);
                assert_eq!(w.app.page, page);
                w.pointer(back, false);
                assert_eq!(w.app.page, destination);
            }
        }

        #[test]
        fn endfield_account_menu_item_owns_click_over_startup_switch() {
            let mut w = Window::new(Page::Settings, ThemeStyle::Endfield);
            let menu = w.open_account_menu();
            let overlap = label_rect(&menu, "设置").intersect(w.button(Action::ToggleStartup));
            assert!(overlap.is_positive(), "test must click inside both controls");
            let pos = overlap.center();
            assert_eq!(w.app.layout.hit((pos.x as i32, pos.y as i32)), Some(Action::ToggleStartup));
            w.pointer(pos, true);
            assert!(w.backend.0.borrow().is_empty());
            w.pointer(pos, false);
            assert_eq!(*w.backend.0.borrow(), [Action::Settings]);
            assert!(!organization::Page::menu_open(&w.ctx));
            w.frame(vec![]);
            w.pointer(pos, true);
            assert_eq!(*w.backend.0.borrow(), [Action::Settings]);
            w.pointer(pos, false);
            assert_eq!(*w.backend.0.borrow(), [Action::Settings, Action::ToggleStartup]);
        }

        #[test]
        fn hidden_launcher_skips_paint_and_cancels_a_partial_menu_click() {
            let mut w = Window::new(Page::Home, ThemeStyle::Endfield);
            let button = w.button(Action::LocalOptions).center();
            w.pointer(button, true);
            assert!(w.app.local_options_pressed);
            w.backend.1.set(true);
            assert!(w.frame(vec![]).shapes.is_empty());
            assert!(!w.app.local_options_pressed);
            w.backend.1.set(false);
            w.pointer(button, false);
            assert!(w.app.menu.is_none());
            assert!(!w.frame(vec![]).shapes.is_empty());
        }

        #[test]
        fn endfield_local_options_requires_a_complete_click() {
            let mut w = Window::new(Page::Home, ThemeStyle::Endfield);
            let button = w.button(Action::LocalOptions).center();
            let outside = button + egui::vec2(0.0, 60.0);

            w.pointer(button, false);
            assert!(w.app.menu.is_none());
            w.pointer(outside, true);
            w.pointer(button, false);
            assert!(w.app.menu.is_none());

            w.pointer(button, true);
            assert!(w.app.menu.is_none(), "pressing must not open the popup");
            w.pointer(outside, false);
            assert!(w.app.menu.is_none());

            w.pointer(button, true);
            w.pointer(button, false);
            assert!(w.app.menu.is_some());
            w.frame(vec![]);
            assert!(w.app.menu.is_some());
            w.pointer(button, true);
            assert!(w.app.menu.is_some());
            w.pointer(button, false);
            assert!(w.app.menu.is_none());
            assert!(w.backend.0.borrow().is_empty());
        }

        #[test]
        fn endfield_local_options_uses_the_button_event_positions() {
            let mut w = Window::new(Page::Home, ThemeStyle::Endfield);
            let button = w.button(Action::LocalOptions);
            let nearby = egui::pos2(button.center().x, button.top() - 1.0);
            w.pointer(nearby, true);
            w.pointer(nearby, false);
            assert!(w.app.menu.is_none());
            let edge = egui::pos2(button.center().x, button.top() + 1.0);
            w.pointer(edge, true);
            w.pointer(nearby, false);
            assert!(w.app.menu.is_none());

            let center = button.center();
            let route = w.button(Action::PublicRoute).center();
            w.frame(vec![primary(center, true), primary(center, false), Event::PointerMoved(route)]);
            assert!(w.app.menu.is_some());
            assert!(w.backend.0.borrow().is_empty());
        }

        #[test]
        fn account_menu_dismissal_owns_outside_click_and_escape_before_page_recovers() {
            for style in [ThemeStyle::Apple, ThemeStyle::Endfield] {
                let mut w = Window::new(Page::Settings, style);
                w.open_account_menu();
                let outside = if style == ThemeStyle::Apple {
                    // Sidebar destination behind the open popup.
                    egui::pos2(80.0, 100.0)
                } else { w.button(Action::ToggleAutoUpdate).center() };
                w.pointer(outside, true);
                w.pointer(outside, false);
                assert!(!organization::Page::menu_open(&w.ctx));
                assert!(w.backend.0.borrow().is_empty());
                assert_eq!(w.app.page, Page::Settings);

                w.open_account_menu();
                w.frame(vec![key(Key::Escape, true)]);
                assert!(!organization::Page::menu_open(&w.ctx));
                assert_eq!(w.app.page, Page::Settings);
                w.frame(vec![key(Key::Escape, false)]);
                w.frame(vec![key(Key::Escape, true)]);
                assert_eq!(w.app.page, Page::Home);
            }
        }

        #[test]
        fn dismissing_menu_prevents_focused_relay_editor_from_pasting_or_submitting() {
            let mut w = Window::new(Page::RelayNode, ThemeStyle::Endfield);
            w.app.fields[FIELD_NODE_PORT] = "9100".into();
            w.open_account_menu();
            let field = egui::Id::new(("connection-field", FIELD_NODE_PORT));
            w.ctx.memory_mut(|mem| mem.request_focus(field));
            w.frame(vec![Event::Paste("42".into()), key(Key::Enter, true), key(Key::Escape, true)]);
            assert!(!organization::Page::menu_open(&w.ctx));
            assert_eq!(w.app.page, Page::RelayNode);
            assert_eq!(w.app.fields[FIELD_NODE_PORT], "9100");
            assert!(w.backend.0.borrow().is_empty());
        }
    }

    #[cfg(windows)]
    mod close_dialog {
        use super::*;
        use crate::gui::windows::WindowsBackend;
        use egui::{Event, Key, Modifiers, Pos2};

        fn setup() -> (Context, Controller) {
            let ctx = Context::default();
            theme::load_fonts(&ctx);
            let mut app = Controller::new(String::new(), Box::new(WindowsBackend::without_services()));
            app.set_page(Page::RelayNode);
            // A leaked start/submit records a validation error without opening a socket.
            app.fields[FIELD_NODE_PORT] = "invalid".into();
            frame(&ctx, &mut app, false, vec![]);
            (ctx, app)
        }

        fn frame(ctx: &Context, app: &mut Controller, close: bool, events: Vec<Event>) -> egui::FullOutput {
            let mut raw = egui::RawInput { events, ..input() };
            if close {
                raw.viewports.entry(egui::ViewportId::ROOT).or_default().events.push(egui::ViewportEvent::Close);
            }
            ctx.run(raw, |ctx| app.frame(ctx, theme::theme_style()))
        }

        fn label(output: &egui::FullOutput, name: &str) -> Option<Pos2> {
            output.shapes.iter().find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == name => Some(text.visual_bounding_rect().center()),
                _ => None,
            })
        }

        fn pointer(pos: Pos2, pressed: bool) -> Event {
            Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Modifiers::NONE }
        }

        fn key(key: Key, pressed: bool) -> Event {
            Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: Modifiers::NONE }
        }

        #[test]
        fn opening_dialog_blocks_release_of_already_pressed_page_widget() {
            let (ctx, mut app) = setup();
            app.set_page(Page::Organization);
            let page = frame(&ctx, &mut app, false, vec![]);
            let back = label(&page, "返回").expect("organization page back button");
            frame(&ctx, &mut app, false, vec![Event::PointerMoved(back), pointer(back, true)]);
            frame(&ctx, &mut app, true, vec![pointer(back, false)]);
            let dialog = frame(&ctx, &mut app, false, vec![]);
            assert!(label(&dialog, "关闭窗口时").is_some());
            assert_eq!(app.page, Page::Organization);

            frame(&ctx, &mut app, false, vec![key(Key::Escape, true)]);
            frame(&ctx, &mut app, false, vec![key(Key::Escape, false)]);
            frame(&ctx, &mut app, false, vec![pointer(back, true)]);
            frame(&ctx, &mut app, false, vec![pointer(back, false)]);
            assert_eq!(app.page, Page::Home);
        }

        #[test]
        fn backdrop_click_cannot_activate_relay_button_until_next_click() {
            let (ctx, mut app) = setup();
            let button = app.layout.buttons.iter().find(|b| b.action == Action::NodeToggle).unwrap().rect.rect().center();
            let editor = egui::Id::new(("connection-field", FIELD_NODE_PORT));
            ctx.memory_mut(|mem| mem.request_focus(editor));
            frame(&ctx, &mut app, false, vec![]);
            assert!(ctx.memory(|mem| mem.has_focus(editor)));

            // A close request and an editor submission can arrive in the very same pass.
            frame(&ctx, &mut app, true, vec![Event::Paste("new".into()), key(Key::Enter, true)]);
            let opened = frame(&ctx, &mut app, false, vec![key(Key::Enter, false)]);
            assert!(label(&opened, "关闭窗口时").is_some());
            assert_eq!(app.fields[FIELD_NODE_PORT], "invalid");
            assert!(app.snapshot.relay_node_status.is_empty());

            frame(&ctx, &mut app, false, vec![Event::PointerMoved(button), pointer(button, true)]);
            frame(&ctx, &mut app, false, vec![pointer(button, false)]);
            let dismissed = frame(&ctx, &mut app, false, vec![]);
            assert!(label(&dismissed, "关闭窗口时").is_none());
            assert!(app.snapshot.relay_node_status.is_empty());

            frame(&ctx, &mut app, false, vec![pointer(button, true)]);
            frame(&ctx, &mut app, false, vec![pointer(button, false)]);
            // The release commits the operation, the next snapshot reflects it.
            frame(&ctx, &mut app, false, vec![]);
            assert!(app.snapshot.relay_node_status.contains("监听端口"));
        }

        #[test]
        fn cancel_and_escape_dismiss_only_the_close_dialog() {
            let (ctx, mut app) = setup();
            frame(&ctx, &mut app, true, vec![]);
            let opened = frame(&ctx, &mut app, false, vec![]);
            let cancel = label(&opened, "取消").expect("close dialog cancel button");
            frame(&ctx, &mut app, false, vec![Event::PointerMoved(cancel), pointer(cancel, true)]);
            frame(&ctx, &mut app, false, vec![pointer(cancel, false)]);
            assert!(label(&frame(&ctx, &mut app, false, vec![]), "关闭窗口时").is_none());
            assert_eq!(app.page, Page::RelayNode);

            frame(&ctx, &mut app, true, vec![]);
            frame(&ctx, &mut app, false, vec![key(Key::Escape, true)]);
            let dismissed = frame(&ctx, &mut app, false, vec![key(Key::Escape, false)]);
            assert!(label(&dismissed, "关闭窗口时").is_none());
            assert_eq!(app.page, Page::RelayNode);
            frame(&ctx, &mut app, false, vec![key(Key::Escape, true)]);
            assert_eq!(app.page, Page::Settings);
        }
    }

    #[test]
    fn update_reminder_waits_for_a_decision() {
        for (label, expected) in [("稍后", Action::DeferUpdate), ("立即更新", Action::ConfirmUpdate)] {
            let ctx = Context::default();
            theme::load_fonts(&ctx);
            let decision = std::cell::Cell::new(None);
            let render = |events| {
                ctx.run(egui::RawInput { events, ..input() }, |ctx| {
                    decision.set(update_prompt_action(ctx, "v1.99.0", false));
                })
            };
            let _ = render(Vec::new());
            let output = render(Vec::new());
            assert_eq!(decision.get(), None);
            let position = output.shapes.iter().find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == label => Some(text.visual_bounding_rect().center()),
                _ => None,
            }).expect("visible update reminder button");
            let pointer = |pressed| egui::Event::PointerButton {
                pos: position,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            let _ = render(vec![egui::Event::PointerMoved(position), pointer(true)]);
            let _ = render(vec![pointer(false)]);
            assert_eq!(decision.get(), Some(expected));
        }
    }

    #[test]
    fn connection_code_caret_is_centered_in_the_field() {
        let ctx = Context::default();
        theme::load_fonts(&ctx);
        let mut controller = Controller::new(String::new(), Box::new(NoBackend));
        controller.fields[FIELD_CODE] = "ABCD-EFGH".into();
        let layout = Layout::new(theme::rc(0, 0, 980, 610), 96, &Snapshot::default());
        let output = ctx.run(input(), |ctx| {
            ctx.memory_mut(|memory| memory.request_focus(egui::Id::new(("connection-field", FIELD_CODE))));
            egui::CentralPanel::default().show(ctx, |ui| {
                controller.field(ui, &layout, FIELD_CODE, true, "粘贴到这里");
            });
        });

        let caret = output.platform_output.ime.expect("focused editor").cursor_rect;
        assert!((caret.center().y - layout.input.rect().center().y).abs() <= 1.0);
    }
}
