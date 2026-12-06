//! The shared controller: one implementation of every page for every desktop.
//!
//! It owns the session, turns pointer and keyboard input into actions, and
//! hands the drawing layer a snapshot each frame. Platform services (the host,
//! the relay, the tray, updates) live behind [`Backend`].

use super::input;
use super::layout::{scale, Action, Layout, Page};
use super::motion::Motion;
use super::organization;
use super::state::Snapshot;
use super::theme::{self, Align, Canvas, Face, RECT};
use super::view;
use crate::account::Account;
use crate::client::{self, ClientHandle, FrameInfo, NetEvent};
use crate::connection::{self, Preview, PreviewTarget, POLL_INTERVAL};
use crate::display::{DisplayModes, Resolution};
use crate::hub;
use crate::telemetry::Timing;
use eframe::egui::{self, Color32, Context, TextureHandle};
use rcremote::peer::PeerInfo;
use rcremote::transport::{Endpoint, TransportKind};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

const OWN_CONNECTION: &str = "这是本机的连接码，请输入另一台设备的连接码。";

/// What a menu entry does when it is chosen.
#[derive(Clone)]
pub enum Command {
    Action(Action),
    Monitor(u8),
    Resolution(u8, Resolution),
    Fps(u32),
    StreamProfile(rcremote::rate::adaptive::Profile),
    Bandwidth(u32),
    Download(usize),
    /// Opens one of this machine's folders: 0 received, 1 shared.
    OpenFolder(usize),
}

/// One entry of an open menu.
#[derive(Clone)]
pub struct MenuItem {
    pub label: String,
    pub selected: bool,
    pub enabled: bool,
    pub command: Command,
}

impl MenuItem {
    pub fn new(label: impl Into<String>, selected: bool, enabled: bool, command: Command) -> Self {
        Self {
            label: label.into(),
            selected,
            enabled,
            command,
        }
    }
}

/// The text fields, in the order the pages show them.
pub const FIELD_CODE: usize = 0;
pub const FIELD_NODE_PORT: usize = 1;
pub const FIELD_NODE_ADDRESS: usize = 2;
pub const FIELD_INVITATION: usize = 3;

/// What a platform provides behind the shared interface. Windows answers
/// every question; the other desktops answer the controller-only ones.
pub trait Backend {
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
    /// Called once per frame, after the page is drawn.
    fn finish(&mut self, ctx: &Context);
}

/// A platform with nothing behind it: the controller-only desktop client.
pub struct NoBackend;

impl Backend for NoBackend {
    fn snapshot(&mut self, out: &mut Snapshot) {
        out.host_status = "此版本只能作为主控端".into();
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

    fn finish(&mut self, _: &Context) {}
}

/// An open menu, with where it opened.
struct Menu {
    items: Vec<MenuItem>,
    anchor: RECT,
    /// The vertical position of the entry under the pointer.
    hover: Option<usize>,
}

pub struct Controller {
    fields: [String; 4],
    backend: Box<dyn Backend>,
    snapshot: Snapshot,
    layout: Layout,
    motion: Motion,
    hover: Option<(Action, u8)>,
    menu: Option<Menu>,
    page_before_session: Page,
    toast_until: Option<Instant>,
    dragging_rate: bool,
    /// Page state the controller owns, so rebuilding the snapshot from the
    /// platform never resets it.
    page: Page,
    note_row: Option<u8>,
    session_bar: bool,
    overlay: bool,
    rate_panel: bool,
    /// The message the session itself has to show.
    status: String,
    account: Account,
    account_from: Page,
    organization: hub::Agent,
    organization_page: organization::Page,
    organization_from: Page,
    logout_account_after_organization: bool,
    managed: Option<ManagedSession>,

    handle: Option<ClientHandle>,
    events: Option<Receiver<NetEvent>>,
    preview: Preview,
    texture: Option<TextureHandle>,
    presentation: PresentationStats,
    input: input::RemoteInput,

    route: Option<TransportKind>,
    peer: Option<PeerInfo>,
    size: [u32; 2],
    screen_size: [u32; 2],
    monitor: u8,
    monitors: usize,
    modes: Option<DisplayModes>,
    files: Option<Vec<(String, u64)>>,
    fps: u32,
    kbps: u32,
    rtt: Option<u32>,
    limited: bool,
    goal: u32,
    quality: u32,
    bitrate: u32,
    stream_profile: rcremote::rate::adaptive::Profile,
    true_color: bool,
    actual_true_color: bool,
    clipboard: bool,
    view_only: bool,
    lock_after_disconnect: bool,
    /// Whether remote audio is on. Windows only.
    #[cfg_attr(not(windows), allow(dead_code))]
    audio: bool,
}

struct ManagedSession {
    target: String,
    can_retry: bool,
    direct: bool,
    bitrate_ceiling: Option<u32>,
}

impl Controller {
    pub fn new(code: String, backend: Box<dyn Backend>) -> Self {
        let mut fields: [String; 4] = Default::default();
        fields[FIELD_CODE] = code;
        let organization = hub::Agent::new(backend.organization_host());
        let organization_page = organization::Page::default();
        let mut controller = Self {
            fields,
            backend,
            snapshot: Snapshot::default(),
            layout: Layout::new(super::theme::rc(0, 0, 980, 610), 96, &Snapshot::default()),
            motion: Motion::new(true),
            hover: None,
            menu: None,
            page_before_session: Page::Home,
            toast_until: None,
            dragging_rate: false,
            page: Page::Home,
            note_row: None,
            session_bar: false,
            overlay: false,
            rate_panel: false,
            status: String::new(),
            account: Account::load(),
            account_from: Page::Home,
            organization,
            organization_page,
            organization_from: Page::Home,
            logout_account_after_organization: false,
            managed: None,
            handle: None,
            events: None,
            preview: Preview::default(),
            texture: None,
            presentation: PresentationStats::default(),
            input: input::RemoteInput::default(),
            route: None,
            peer: None,
            size: [0, 0],
            screen_size: [0, 0],
            monitor: 0,
            monitors: 0,
            modes: None,
            files: None,
            fps: 0,
            kbps: 0,
            rtt: None,
            limited: false,
            goal: 30,
            quality: 78,
            bitrate: 20_000,
            stream_profile: Default::default(),
            true_color: false,
            actual_true_color: false,
            clipboard: true,
            view_only: false,
            lock_after_disconnect: false,
            audio: false,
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
        snapshot.page = self.page;
        snapshot.organization_home = self.organization.state.signed_in && self.page == Page::Home;
        snapshot.appearance = theme::appearance();
        snapshot.note_row = self.note_row;
        snapshot.session_bar = self.session_bar;
        snapshot.overlay = self.overlay;
        snapshot.rate_panel = self.rate_panel;
        snapshot.connecting = (self.handle.is_some() || self.managed.is_some()) && self.route.is_none();
        if !self.status.is_empty() || self.route.is_some() {
            snapshot.status = self.status.clone();
        }
        snapshot.connected = self.route.is_some();
        snapshot.route = self.route.unwrap_or(TransportKind::Direct);
        snapshot.peer = self.peer.clone();
        snapshot.remote_size = (self.size[0], self.size[1]);
        snapshot.screen_size = (self.screen_size[0], self.screen_size[1]);
        snapshot.fps = self.fps;
        snapshot.kbps = self.kbps;
        snapshot.rtt = self.rtt;
        snapshot.target_fps = self.goal;
        snapshot.bitrate_kbps = self.bitrate;
        snapshot.allocated_bitrate_kbps = self.managed.as_ref().and_then(|session| session.bitrate_ceiling);
        snapshot.monitor = self.monitor;
        snapshot.monitors = self.monitors;
        snapshot.actual_true_color = self.actual_true_color;
        snapshot.view_only = self.view_only;
        snapshot.clipboard_sync = self.clipboard;
        snapshot.limited = self.limited;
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
        if self.handle.is_some() || self.managed.is_some() {
            return;
        }
        let code = self.fields[FIELD_CODE].trim().to_owned();
        if code.starts_with(rcremote::hub::JOIN_PREFIX) {
            match rcremote::hub::parse_join_code(&code) {
                Ok(_) if self.organization.state.signed_in => {
                    self.status = "切换组织服务前请先退出当前账号".into();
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
                        self.status = "这是节点接入信息。请使用被控端生成的中继连接码".into();
                        return;
                    }
                    if self.snapshot.relay_registration.is_none() {
                        self.fields[FIELD_INVITATION] = code;
                        self.backend.action(&egui::Context::default(), Action::RegistrationToggle, 0, &mut self.fields);
                    } else if rcremote::relay::parse_invitation(&code) != rcremote::relay::parse_invitation(&self.fields[FIELD_INVITATION]) {
                        self.status = "当前已接入中继。请先在中继页解除旧接入，再粘贴新接入码".into();
                        return;
                    }
                    self.set_page(Page::RelayHost);
                    self.status.clear();
                }
            }
            return;
        }
        if rcremote::relay::valid_secret(&code) {
            self.status = "只有一段密钥，请复制完整的连接码".into();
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
            self.status = OWN_CONNECTION.into();
            self.motion.status();
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.events = Some(rx);
        self.status = "正在连接".into();
        self.motion.status();
        self.handle = Some(client::start(address, token, true, tx));
    }

    fn connect_organization(&mut self, target: String) {
        if self.handle.is_some() || self.managed.is_some() || !self.organization.state.online {
            return;
        }
        self.organization.connect(target.clone(), self.bitrate, false);
        self.managed = Some(ManagedSession { target, can_retry: true, direct: false, bitrate_ceiling: None });
        self.status = "正在连接设备".into();
        self.motion.status();
    }

    fn update_organization(&mut self, ctx: &Context) {
        let was_signed_in = self.organization.state.signed_in;
        let previous_challenge = self.organization.state.challenge.as_ref().map(|code| code.id.clone());
        let events = self.organization.poll();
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
                hub::Event::LogoutFinished(success) => {
                    if std::mem::take(&mut self.logout_account_after_organization) && success {
                        if let Err(error) = self.account.logout() {
                            self.status = error.into();
                        }
                    }
                }
                hub::Event::Dial(route, token) if self.managed.is_some() => {
                    if let Some(previous) = self.handle.take() {
                        previous.cancel_connection();
                    }
                    if let Some(managed) = &mut self.managed {
                        managed.direct = matches!(route.path, rcremote::hub::Path::Direct { .. });
                        managed.bitrate_ceiling = Some(route.bitrate_kbps);
                    }
                    let (tx, rx) = mpsc::channel();
                    self.events = Some(rx);
                    self.handle = Some(client::start_organization(route, token, tx));
                }
                hub::Event::Stop(message) if self.managed.is_some() => {
                    let connected = self.route.is_some();
                    self.managed = None;
                    self.stop();
                    if connected { self.start_disconnect_notice(ctx); }
                    self.status = message;
                    self.motion.status();
                }
                _ => {}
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
    }

    fn organization_action(&mut self, ctx: &Context, action: organization::Action) {
        use organization::Action as Org;
        match action {
            Org::Back => self.run(ctx, Action::Back, None),
            Org::Settings => self.run(ctx, Action::Settings, None),
            Org::Join => self.run(ctx, Action::Organization, None),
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
                    self.logout_account_after_organization = account_logout;
                    self.organization_from = Page::Home;
                    self.set_page(Page::Organization);
                    self.organization.logout();
                } else if account_logout {
                    self.set_page(Page::Home);
                    self.status = self.account.logout().err().unwrap_or_default().into();
                }
            }
            Org::OpenDevice(id) => self.connect_organization(id),
            Org::CopyHost => {
                let copy = if self.snapshot.relay_registration.as_ref().is_some_and(|host| host.code.is_some()) {
                    Action::CopyRelayCode
                } else if matches!(self.snapshot.public_status, super::state::PublicStatus::Open) {
                    Action::CopyPublicCode
                } else {
                    Action::Copy
                };
                self.backend.action(ctx, copy, 0, &mut self.fields);
                self.status = if copy == Action::CopyRelayCode {
                    self.refresh();
                    match self.snapshot.relay_registration.as_ref().and_then(|host| host.copy_result) {
                        Some(true) => "已复制中继连接码".into(),
                        _ => "无法复制中继连接码".into(),
                    }
                } else {
                    String::new()
                };
            }
            Org::RelayAccess => self.run(ctx, Action::RelayHostPage, None),
            Org::RelayNode => self.run(ctx, Action::RelayNodePage, None),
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
        let mut target = if self.page == Page::Home && self.handle.is_none() && self.managed.is_none() {
            PreviewTarget::from_input(&self.fields[FIELD_CODE])
        } else {
            None
        };
        if matches!(&target, Some(PreviewTarget::Device(routes)) if self.is_local_target(routes)) {
            self.snapshot.status = OWN_CONNECTION.into();
            target = None;
        }
        self.preview.set_target(target);
        self.preview.poll();
        self.snapshot.preview = self.preview.lines();
    }

    fn tune(&self) {
        if let Some(handle) = &self.handle {
            handle.set_quality(
                self.quality,
                self.goal,
                self.bitrate,
                self.true_color,
                self.lock_after_disconnect,
                self.stream_profile,
            );
        }
    }

    fn stop(&mut self) {
        if self.managed.take().is_some() {
            self.organization.cancel();
        }
        if let Some(handle) = self.handle.take() {
            self.input.release(&handle);
            if self.route.is_some() {
                handle.disconnect();
            } else {
                handle.cancel_connection();
            }
        }
        self.clear_session();
    }

    fn clear_session(&mut self) {
        self.handle = None;
        self.events = None;
        self.route = None;
        self.peer = None;
        self.texture = None;
        self.presentation = PresentationStats::default();
        self.input = input::RemoteInput::default();
        self.size = [0, 0];
        self.screen_size = [0, 0];
        self.monitor = 0;
        self.monitors = 0;
        self.modes = None;
        self.files = None;
        self.fps = 0;
        self.kbps = 0;
        self.rtt = None;
        self.limited = false;
        self.actual_true_color = false;
        self.audio = false;
        self.lock_after_disconnect = false;
        self.session_bar = false;
        self.rate_panel = false;
        self.overlay = false;
        self.menu = None;
        self.hover = None;
        self.dragging_rate = false;
    }

    fn set_page(&mut self, page: Page) {
        if self.page != page {
            if self.page == Page::Account {
                self.account.cancel();
            }
            if self.page == Page::Organization && !self.organization.state.signed_in
                && (self.organization.state.busy || self.organization.state.challenge.is_some())
            {
                self.organization.cancel_login();
            }
            self.page = page;
            self.motion.enter();
            self.hover = None;
            self.menu = None;
        }
    }

    fn start_disconnect_notice(&mut self, ctx: &Context) {
        self.set_page(self.page_before_session);
        self.status.clear();
        self.toast_until = Some(Instant::now() + Duration::from_secs(3));
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
    }

    fn update_session(&mut self, ctx: &Context) {
        let mut frame = None;
        while let Some(event) = self.events.as_ref().and_then(|rx| rx.try_recv().ok()) {
            match event {
                NetEvent::Connected(route, peer) => {
                    if self.managed.is_some() {
                        self.organization.report(rcremote::hub::Phase::Active);
                    }
                    self.page_before_session = self.page;
                    self.organization_page.cancel_confirmation();
                    self.route = Some(route);
                    self.peer = Some(peer);
                    self.preview.set_target(None);
                    self.status.clear();
                    self.motion.enter();
                    self.tune();
                    if let Some(handle) = &self.handle {
                        handle.set_clipboard_sync(self.clipboard && !self.view_only);
                        if !self.view_only {
                            handle.query_shared_files();
                        }
                    }
                }
                NetEvent::Connecting(message) | NetEvent::Error(message) => {
                    if self.managed.is_none() || self.route.is_some() {
                        self.status = message;
                        self.motion.status();
                    }
                }
                NetEvent::ConnectionFailed(message) => {
                    self.clear_session();
                    if self.managed.is_some() {
                        self.organization.report(rcremote::hub::Phase::Failed);
                    } else {
                        self.status = message;
                    }
                    self.motion.status();
                }
                NetEvent::Disconnected(_) => {
                    self.clear_session();
                    if let Some(managed) = &mut self.managed {
                        self.organization.report(rcremote::hub::Phase::Finished);
                        if managed.can_retry && self.organization.state.online {
                            managed.can_retry = false;
                            self.organization.connect(managed.target.clone(), self.bitrate, managed.direct);
                            self.status = "连接中断，正在恢复".into();
                            self.motion.status();
                            continue;
                        }
                        self.managed = None;
                    }
                    self.start_disconnect_notice(ctx);
                }
                NetEvent::DisplayModes(modes) => self.modes = Some(modes),
                NetEvent::ScreenInfo {
                    w,
                    h,
                    monitor,
                    monitors,
                } => {
                    if [w, h] != self.screen_size || monitor != self.monitor {
                        self.texture = None;
                        self.size = [0, 0];
                    }
                    self.screen_size = [w, h];
                    self.monitor = monitor;
                    self.monitors = monitors;
                    frame = None;
                    if let Some(handle) = &self.handle {
                        self.input.release(handle);
                    }
                }
                NetEvent::Frame(latest) => {
                    if let Some(latest) = latest.lock().unwrap().take() {
                        frame = Some(latest);
                    }
                }
                NetEvent::Stat { fps, kbps, rtt } => {
                    self.fps = fps;
                    self.kbps = kbps;
                    self.rtt = rtt;
                }
                NetEvent::ServerStat { limited, .. } => self.limited = limited,
                NetEvent::FileStatus { message, .. } => self.status = message,
                NetEvent::SharedFiles { files, .. } => self.files = Some(files),
                NetEvent::AudioFailed { id, message, .. } => {
                    // Remote audio is a Windows feature; elsewhere the event
                    // only carries a message.
                    #[cfg(windows)]
                    if self
                        .handle
                        .as_ref()
                        .is_some_and(|handle| handle.audio_failed(id))
                    {
                        self.audio = false;
                        self.status = message.into();
                    }
                    #[cfg(not(windows))]
                    let _ = (id, message);
                }
            }
        }
        if self.route.is_some() {
            if let Some(frame) = frame {
                self.present(ctx, &frame);
            }
        }
    }

    fn present(&mut self, ctx: &Context, frame: &FrameInfo) {
        let start = Instant::now();
        self.size = [frame.width, frame.height];
        self.monitor = frame.monitor;
        self.actual_true_color = frame.true_color;
        let width = frame.width as usize;
        let height = frame.height as usize;
        let mut pixels = Vec::with_capacity(width * height);
        for row in frame.data.chunks_exact(frame.stride).take(height) {
            pixels.extend(
                row[..width * 4]
                    .chunks_exact(4)
                    .map(|p| Color32::from_rgb(p[2], p[1], p[0])),
            );
        }
        let image = egui::ColorImage {
            size: [width, height],
            pixels,
        };
        let options = egui::TextureOptions::LINEAR;
        if let Some(texture) = &mut self.texture {
            texture.set(image, options);
        } else {
            self.texture = Some(ctx.load_texture("remote-screen", image, options));
        }
        self.presentation.record(frame, start);
    }
}

impl Controller {
    /// The window's size in the units the layout uses: logical points, which
    /// is what `egui` reports and what the painter draws in.
    fn surface(ctx: &Context) -> (i32, i32) {
        let size = ctx.input(|input| input.screen_rect().size());
        (size.x.round() as i32, size.y.round() as i32)
    }

    fn point(_: &Context, pos: egui::Pos2) -> (i32, i32) {
        (pos.x.round() as i32, pos.y.round() as i32)
    }

    /// Builds the menu for an action, from the session and the platform.
    fn open_menu(&mut self, action: Action, anchor: RECT) {
        use Action::*;
        let mut items: Vec<MenuItem> = Vec::new();
        match action {
            Monitor => {
                if self.monitors > 1 {
                    let all = rcremote::proto::ALL_MONITORS;
                    items.push(MenuItem::new(
                        "全部屏幕",
                        self.monitor == all,
                        true,
                        Command::Monitor(all),
                    ));
                }
                for i in 0..self.monitors {
                    items.push(MenuItem::new(
                        format!("显示器 {}", i + 1),
                        i == self.monitor as usize,
                        true,
                        Command::Monitor(i as u8),
                    ));
                }
            }
            Resolution => {
                if let Some(display) = self.modes.as_ref().filter(|m| !m.modes.is_empty()) {
                    for &mode in &display.modes {
                        let current = self.screen_size == [u32::from(mode.0), u32::from(mode.1)];
                        items.push(MenuItem::new(
                            format!("{} × {}", mode.0, mode.1),
                            current,
                            !current && !self.view_only && !self.switching(),
                            Command::Resolution(display.monitor, mode),
                        ));
                    }
                } else {
                    let label = if self.monitor == rcremote::proto::ALL_MONITORS {
                        "请先选择单个屏幕"
                    } else if self.modes.is_some() {
                        "没有可切换的分辨率"
                    } else {
                        "正在读取远端分辨率"
                    };
                    items.push(MenuItem::new(label, false, false, Command::Action(Refresh)));
                }
            }
            Picture => {
                items.push(MenuItem::new(
                    "刷新画面",
                    false,
                    true,
                    Command::Action(Refresh),
                ));
                use rcremote::rate::adaptive::Profile;
                for (label, profile) in [
                    ("均衡", Profile::Balanced),
                    ("省流", Profile::DataSaver),
                    ("清晰优先", Profile::Sharp),
                ] {
                    items.push(MenuItem::new(
                        format!("画质 / {label}"),
                        self.stream_profile == profile,
                        true,
                        Command::StreamProfile(profile),
                    ));
                }
                for &fps in crate::frontend::FRAME_RATES {
                    items.push(MenuItem::new(
                        format!("{fps} FPS"),
                        self.goal == fps,
                        true,
                        Command::Fps(fps),
                    ));
                }
            }
            Operations => {
                items.push(MenuItem::new(
                    "自动同步文本剪贴板",
                    self.clipboard,
                    !self.view_only,
                    Command::Action(ClipboardSync),
                ));
                items.push(MenuItem::new(
                    "播放远端声音",
                    self.audio,
                    true,
                    Command::Action(Audio),
                ));
                items.push(MenuItem::new(
                    "仅观看",
                    self.view_only,
                    true,
                    Command::Action(ViewOnly),
                ));
                items.push(MenuItem::new(
                    "断开时锁定被控端",
                    self.lock_after_disconnect,
                    true,
                    Command::Action(LockAfterDisconnect),
                ));
            }
            Files => {
                let busy = self
                    .handle
                    .as_ref()
                    .is_some_and(|handle| handle.transferring());
                items.push(MenuItem::new(
                    "选择文件发送到远端…",
                    false,
                    !busy && !self.view_only,
                    Command::Action(SendFiles),
                ));
                if let Some(files) = &self.files {
                    for (i, (name, size)) in files.iter().enumerate() {
                        let mut label: String = name.chars().take(48).collect();
                        if name.chars().count() > 48 {
                            label.push('…');
                        }
                        items.push(MenuItem::new(
                            format!("下载 {label}  /  {size} B"),
                            false,
                            !busy && !self.view_only,
                            Command::Download(i),
                        ));
                    }
                }
                items.push(MenuItem::new(
                    "刷新远端共享文件",
                    false,
                    !self.view_only && self.files.is_some(),
                    Command::Action(RefreshFiles),
                ));
                items.push(MenuItem::new(
                    "取消当前传输",
                    false,
                    busy,
                    Command::Action(CancelFiles),
                ));
                items.push(MenuItem::new(
                    "打开本机接收文件夹",
                    false,
                    true,
                    Command::OpenFolder(0),
                ));
            }
            LocalOptions => {
                items.push(MenuItem::new(
                    "打开接收目录",
                    false,
                    true,
                    Command::OpenFolder(0),
                ));
                items.push(MenuItem::new(
                    "打开共享目录",
                    false,
                    true,
                    Command::OpenFolder(1),
                ));
            }
            _ => return,
        }
        if items.is_empty() {
            return;
        }
        self.menu = Some(Menu {
            items,
            anchor,
            hover: None,
        });
    }

    fn switching(&self) -> bool {
        false
    }
}

impl Controller {
    /// Runs one action. `at` is where the pointer was, so a control with
    /// several parts knows which part was pressed.
    fn run(&mut self, ctx: &Context, action: Action, at: Option<(i32, i32)>) {
        use Action::*;
        self.motion.press(action);
        self.motion.status();

        if action == Overlay {
            self.overlay = !self.overlay;
            return;
        }
        if action == SessionBar {
            self.session_bar = !self.session_bar;
            if !self.session_bar {
                self.rate_panel = false;
            }
            self.motion.enter();
            return;
        }
        if matches!(
            action,
            BandwidthPanel | BandwidthUp | BandwidthDown | BandwidthSlider | BandwidthPreset
        ) {
            match action {
                BandwidthPanel => self.rate_panel = !self.rate_panel,
                BandwidthUp => {
                    self.bitrate = if self.bitrate == 0 {
                        rcremote::rate::BITRATE_MAX_KBPS
                    } else {
                        rcremote::rate::snap_kbps(self.bitrate + 1_000)
                    };
                    self.tune();
                }
                BandwidthDown => {
                    self.bitrate = if self.bitrate == 0 {
                        rcremote::rate::BITRATE_MAX_KBPS
                    } else {
                        rcremote::rate::snap_kbps(self.bitrate.saturating_sub(1_000))
                    }
                    .max(rcremote::rate::BITRATE_MIN_KBPS);
                    self.tune();
                }
                BandwidthSlider => {
                    if let Some(point) = at {
                        let track = self.layout.rate_track;
                        let span = (track.right - track.left).max(1);
                        let position = ((point.0 - track.left) as f32 / span as f32).clamp(0.0, 1.0);
                        self.bitrate = rcremote::rate::slider_to_kbps(position);
                        self.tune();
                    }
                }
                BandwidthPreset => {
                    if let Some(point) = at {
                        let index = self.layout.preset_at(point);
                        self.bitrate = view::preset_kbps(index);
                        self.tune();
                    }
                }
                _ => {}
            }
            return;
        }
        // Navigation belongs to the shared controller, so every platform has
        // the same pages.
        match action {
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
                    _ => Page::Home,
                };
                self.set_page(page);
                return;
            }
            Organization => {
                if self.page != Page::Organization && self.route.is_none() {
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
                self.backend.field_changed(FIELD_INVITATION, &self.fields[FIELD_INVITATION], ctx);
                self.set_page(Page::RelayHost);
                return;
            }
            RelayNodePage => {
                self.set_page(Page::RelayNode);
                return;
            }
            Appearance => {
                let group = at.map_or(0, |point| self.layout.segment_of(action, point));
                let choice = theme::Appearance::of(group);
                match theme::save_appearance(choice) {
                    Ok(()) => {
                        theme::set_appearance(choice);
                        self.status.clear();
                    }
                    Err(error) => self.status = format!("无法保存外观设置 / {error}"),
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
        if matches!(action, Monitor | Resolution | Picture | Operations | Files) {
            if let Some(button) = self.layout.buttons.iter().find(|b| b.action == action) {
                let anchor = button.rect;
                self.open_menu(action, anchor);
            }
            return;
        }
        if action == LocalOptions {
            if let Some(button) = self.layout.buttons.iter().find(|b| b.action == action) {
                let anchor = button.rect;
                self.open_menu(action, anchor);
            }
            return;
        }
        if action == Fullscreen {
            let fullscreen = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fullscreen));
            self.snapshot.fullscreen = !fullscreen;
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
                    self.status = "剪贴板内容太长，请只复制连接码".into();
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
            if self.route.is_none() {
                self.stop();
                self.status.clear();
            }
            return;
        }
        if action == Disconnect {
            self.stop();
            self.start_disconnect_notice(ctx);
            return;
        }
        if action == SendFiles {
            let paths = self.backend.pick_files();
            if !paths.is_empty() {
                if let Some(handle) = &self.handle {
                    handle.send_files(paths);
                }
            }
            return;
        }
        if matches!(action, ReceivedFolder | SharedFolder) {
            self.command(ctx, Command::OpenFolder(usize::from(action == SharedFolder)));
            return;
        }

        // Everything else belongs to the session or to the platform.
        let mut session = false;
        {
            if action == ClipboardSync {
                self.clipboard = !self.clipboard;
                session = true;
            }
            if action == Audio {
                self.audio = !self.audio;
                session = true;
            }
            if action == ViewOnly {
                self.view_only = !self.view_only;
                session = true;
            }
            if action == RefreshFiles {
                self.status = "正在刷新远端共享文件".into();
                session = true;
            }
            match action {
                QualityUp => {
                    self.quality = (self.quality + 6).min(100);
                    session = true;
                }
                QualityDown => {
                    self.quality = self.quality.saturating_sub(6).max(20);
                    session = true;
                }
                TrueColor => {
                    self.true_color = !self.true_color;
                    session = true;
                }
                LockAfterDisconnect => {
                    self.lock_after_disconnect = !self.lock_after_disconnect;
                    session = true;
                }
                _ => {}
            }
            if session {
                self.tune();
            }
        }
        if let Some(handle) = &self.handle {
            match action {
                Refresh => handle.request_keyframe(),
                ClipboardSync | ViewOnly => {
                    handle.set_clipboard_sync(self.clipboard && !self.view_only);
                    if self.view_only {
                        handle.cancel_files();
                    } else if action == ViewOnly {
                        handle.query_shared_files();
                    }
                }
                RefreshFiles => handle.query_shared_files(),
                #[cfg(windows)]
                Audio => handle.set_audio(self.audio),
                CancelFiles => handle.cancel_files(),
                _ => {}
            }
        }
        let fields = &mut self.fields;
        let group = at.map_or(0, |point| self.layout.segment_of(action, point));
        self.backend.action(ctx, action, group, fields);
    }

    /// Runs one menu command.
    fn command(&mut self, ctx: &Context, command: Command) {
        match command {
            Command::Action(action) => self.run(ctx, action, None),
            Command::Monitor(index) => {
                if let Some(handle) = &self.handle {
                    handle.select_monitor(index);
                }
            }
            Command::Resolution(monitor, mode) => {
                if let Some(handle) = &self.handle {
                    handle.set_display_mode(monitor, mode);
                }
            }
            Command::Fps(fps) => {
                self.goal = fps;
                self.tune();
            }
            Command::StreamProfile(profile) => {
                self.stream_profile = profile;
                self.tune();
            }
            Command::Bandwidth(kbps) => {
                self.bitrate = kbps;
                self.tune();
            }
            Command::Download(index) => {
                if let (Some(handle), Some(files)) = (&self.handle, &self.files) {
                    if let Some((name, _)) = files.get(index) {
                        handle.download_file(name.clone());
                    }
                }
            }
            Command::OpenFolder(which) => {
                let path = if which == 0 {
                    crate::paths::received_dir()
                } else {
                    crate::paths::shared_dir()
                };
                if let Err(error) = super::open_folder(&path) {
                    self.status = format!("无法打开目录 / {error}");
                }
            }
        }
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
        ui.scope(|ui| {
            ui.set_clip_rect(ui.clip_rect().intersect(area));
            let pal = theme::palette();
            ui.visuals_mut().override_text_color = Some(theme::color(pal.ink));
            ui.visuals_mut().selection.bg_fill = theme::color(pal.accent);
            ui.visuals_mut().selection.stroke.color = theme::color(pal.on_accent);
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
                .interactive(!read_only);
            let response = ui.put(area, edit);
            if response.changed() {
                self.status.clear();
                let text = self.fields[index].clone();
                self.backend.field_changed(index, &text, ui.ctx());
            }
            if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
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
    /// The picture the remote machine is sending, scaled into the canvas.
    fn picture(&mut self, ui: &mut egui::Ui, canvas: RECT) {
        let Some(texture) = self.texture.clone() else {
            return;
        };
        let available = canvas.rect();
        let [width, height] = self.size.map(|value| value.max(1));
        let scale = (available.width() / width as f32).min(available.height() / height as f32);
        let area = egui::Rect::from_center_size(
            available.center(),
            egui::vec2(width as f32, height as f32) * scale,
        );
        let response = ui.allocate_rect(area, egui::Sense::click_and_drag());
        ui.painter().image(
            texture.id(),
            area,
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            Color32::WHITE,
        );
        let input_size = if self.screen_size.contains(&0) { self.size } else { self.screen_size };
        if let Some(handle) = self.handle.as_ref() {
            self.input
                .forward(ui, &response, handle, input_size, self.view_only);
        }
    }

    /// One frame: rebuild the snapshot, paint the page, then take input.
    fn frame(&mut self, ctx: &Context) {
        theme::refresh_system_theme(ctx.system_theme());
        self.refresh();
        self.update_code_preview();
        let (width, height) = Self::surface(ctx);
        let layout = Layout::new(theme::rc(0, 0, width, height), 96, &self.snapshot);
        let snapshot = self.snapshot.clone();
        let motion = self.motion.sample();
        // Hover is sampled before painting, so the block under the pointer
        // lights up in the same frame the pointer reaches it.
        let hover = ctx
            .input(|input| input.pointer.latest_pos())
            .map(|pos| Self::point(ctx, pos))
            .and_then(|point| layout.block_at(point));
        if hover != self.hover {
            self.hover = hover;
            self.motion.hover(hover);
        }
        let focus = None;
        let account_area = (!layout.remote()).then(|| {
            let width_to_right = width - 27 - scale(312, layout.dpi) - layout.crumb_width;
            let button_width = organization::Page::account_width(
                ctx,
                &self.organization.state,
                self.account.identity.as_ref(),
                width_to_right.clamp(106, 280) as f32,
            );
            egui::Rect::from_min_size(
                egui::pos2(width as f32 - button_width - 27.0, (layout.header.bottom as f32 - 36.0) / 2.0),
                egui::vec2(button_width, 37.0),
            )
        });

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ctx, |ui| {
                let painter = ui.painter().clone();
                if layout.remote() {
                    painter.rect_filled(layout.canvas.rect(), 0.0, theme::color(theme::CANVAS));
                    self.picture(ui, layout.canvas);
                }
                let canvas = Canvas::new(painter, ctx, width);
                let account_left = account_area.map_or(width, |area| area.left() as i32);
                view::chrome(&canvas, &layout, &snapshot, hover, focus, motion, account_left);
                if let Some(area) = account_area {
                    let action = ui.scope_builder(egui::UiBuilder::new().max_rect(area), |ui| {
                        self.organization_page.account(
                            ui,
                            &self.organization.state,
                            self.account.identity.as_ref(),
                            area.width(),
                        )
                    }).inner;
                    if let Some(action) = action {
                        self.organization_action(ctx, action);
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
                            self.organization_page.draw(ui, &mut self.organization)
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
                        );
                        if old_code != self.fields[FIELD_CODE] {
                            self.status.clear();
                        }
                        if let Some(action) = action {
                            self.organization_action(ctx, action);
                        }
                    });
                }
                if snapshot.overlay && layout.remote() {
                    view::draw_overlay(&canvas, &layout, &snapshot);
                }
            });

        // The fields are drawn after the chrome so they sit on top of it.
        egui::Area::new(egui::Id::new("fields"))
            .fixed_pos(egui::pos2(0.0, 0.0))
            .show(ctx, |ui| {
                if layout.home() && !snapshot.organization_home && self.motion.input_ready() {
                    self.field(ui, &layout, FIELD_CODE, true, "粘贴到这里");
                }
                for index in [FIELD_NODE_PORT, FIELD_NODE_ADDRESS, FIELD_INVITATION] {
                    let cue = match index {
                        FIELD_NODE_PORT => "9100",
                        FIELD_NODE_ADDRESS => "域名或 IP:端口",
                        _ => "粘贴节点接入信息",
                    };
                    if self.field_rect(&layout, index).is_some() {
                        self.field(ui, &layout, index, index == FIELD_INVITATION, cue);
                    }
                }
            });

        if let Some(menu) = self.menu.take() {
            self.draw_menu(ctx, &menu);
            self.menu = Some(menu);
        }
        let confirming = !layout.remote() && self.organization_page.confirming_logout();
        if confirming {
            if let Some(action) = self.organization_page.confirm_logout(ctx, self.organization.state.signed_in) {
                self.organization_action(ctx, action);
            }
        }
        self.layout = layout;
        if !confirming {
            self.input(ctx);
        }
        self.backend.finish(ctx);

        if self.preview.pending() {
            ctx.request_repaint_after(POLL_INTERVAL);
        }
        if self.motion.active(snapshot.connecting) || self.menu.is_some() {
            ctx.request_repaint();
        }
        if let Some(remaining) = self
            .toast_until
            .and_then(|until| until.checked_duration_since(Instant::now()))
        {
            self.draw_toast(ctx, width, height);
            ctx.request_repaint_after(remaining);
        } else {
            self.toast_until = None;
        }
        let paths = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect::<Vec<_>>()
        });
        if !paths.is_empty() && !self.view_only {
            if let Some(handle) = &self.handle {
                handle.send_files(paths);
            }
        }
    }

    fn draw_toast(&self, ctx: &Context, width: i32, height: i32) {
        let layout = Layout::new(theme::rc(0, 0, width, height), self.layout.dpi, &self.snapshot);
        egui::Area::new(egui::Id::new("disconnect-toast"))
            .fixed_pos(egui::pos2(0.0, 0.0))
            .interactable(false)
            .show(ctx, |ui| {
                let painter = ui.painter().clone();
                let canvas = Canvas::new(painter, ctx, width);
                view::disconnect_toast(&canvas, &layout);
            });
    }
}

/// The geometry of an open menu: a panel under its button with one row per
/// entry, the same cut-corner shape the buttons use.
fn menu_bounds(layout: &Layout, menu: &Menu) -> RECT {
    let p = |n| scale(n, layout.dpi);
    let row_h = p(34);
    let width = p(230);
    let height = row_h * menu.items.len() as i32 + p(12);
    let left = menu
        .anchor
        .left
        .clamp(p(8), (layout.window.right - width - p(8)).max(p(8)));
    let top = if menu.anchor.bottom + p(6) + height > layout.window.bottom {
        (menu.anchor.top - p(6) - height).max(p(8))
    } else {
        menu.anchor.bottom + p(6)
    };
    theme::rc(left, top, left + width, top + height)
}

impl Controller {
    fn draw_menu(&mut self, ctx: &Context, menu: &Menu) {
        let layout = &self.layout;
        let bounds = menu_bounds(layout, menu);
        let p = |n| scale(n, layout.dpi);
        let pal = theme::palette();
        egui::Area::new(egui::Id::new("menu"))
            .order(egui::Order::Foreground)
            .fixed_pos(egui::pos2(0.0, 0.0))
            .show(ctx, |ui| {
                let painter = ui.painter().clone();
                let canvas = Canvas::new(painter, ctx, layout.window.right);
                canvas.fill(bounds, pal.panel);
                canvas.frame(bounds, pal.ink);
                let row_h = p(34);
                let mut y = bounds.top + p(6);
                for (index, item) in menu.items.iter().enumerate() {
                    let row = theme::rc(
                        bounds.left + p(6),
                        y,
                        bounds.right - p(6),
                        y + row_h,
                    );
                    if menu.hover == Some(index) && item.enabled {
                        canvas.clipped_corner(row, p(6), pal.accent);
                    }
                    let text = if item.selected {
                        format!("✓ {}", item.label)
                    } else {
                        item.label.clone()
                    };
                    canvas.type_mixed(
                        theme::rc(row.left + p(10), row.top, row.right - p(8), row.bottom),
                        &text,
                        if item.enabled { pal.ink } else { pal.ink2 },
                        p(14),
                        Face::Ui,
                        Face::Bold,
                        0,
                        Align::Left,
                    );
                    y += row_h;
                }
            });
    }

    /// The entry of the open menu under a point.
    fn menu_entry_at(&self, point: (i32, i32)) -> Option<usize> {
        let menu = self.menu.as_ref()?;
        let bounds = menu_bounds(&self.layout, menu);
        let row_h = scale(34, self.layout.dpi);
        if point.0 < bounds.left || point.0 >= bounds.right {
            return None;
        }
        let top = bounds.top + scale(6, self.layout.dpi);
        if point.1 < top {
            return None;
        }
        let index = ((point.1 - top) / row_h) as usize;
        (index < menu.items.len()).then_some(index)
    }

    /// Pointer and keyboard input for this frame.
    fn input(&mut self, ctx: &Context) {
        let pointer = ctx.input(|i| i.pointer.clone());
        // latest_pos keeps the last place the pointer was, even while the
        // window is not focused; hover_pos is empty then.
        let position = pointer.latest_pos().map(|pos| Self::point(ctx, pos));
        let _ = position;
        let pressed = pointer.any_pressed();
        let released = pointer.any_released();
        let fullscreen = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
        self.snapshot.fullscreen = fullscreen;

        if self.menu.is_some() {
            let mut chosen = None;
            let mut close = false;
            if let Some(point) = position {
                let entry = self.menu_entry_at(point);
                if let Some(menu) = &mut self.menu {
                    menu.hover = entry;
                }
                if pressed && entry.is_none() && !self.layout.block_at(point).is_some() {
                    close = true;
                }
                if released {
                    if let Some(index) = entry {
                        if let Some(menu) = &self.menu {
                            if let Some(item) = menu.items.get(index) {
                                if item.enabled {
                                    chosen = Some(item.command.clone());
                                }
                            }
                        }
                    }
                }
            }
            if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
                close = true;
            }
            if close || chosen.is_some() {
                self.menu = None;
            }
            if let Some(command) = chosen {
                self.command(ctx, command);
            }
            return;
        }

        // Hover: only the block under the pointer lights up.
        let target = position.and_then(|point| self.layout.block_at(point));
        if target != self.hover {
            rcremote::info!("[gui] hover position={:?} target={:?} surface={:?}", position, target, (self.layout.window.right, self.layout.window.bottom));
        }
        if target != self.hover {
            self.hover = target;
            self.motion.hover(target);
        }

        if self.dragging_rate {
            if let Some(point) = position {
                self.run(ctx, Action::BandwidthSlider, Some(point));
            }
            if !pointer.any_down() {
                self.dragging_rate = false;
            }
            return;
        }

        if pressed {
            if let Some(point) = position {
                if let Some((action, _)) = self.layout.block_at(point) {
                    if action == Action::BandwidthSlider {
                        self.dragging_rate = true;
                    }
                    self.run(ctx, action, Some(point));
                    return;
                }
            }
        }

        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::F3)) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fullscreen));
        } else if fullscreen
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        } else if !self.snapshot.connected
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            if self.handle.is_some() || self.managed.is_some() {
                self.run(ctx, Action::CancelConnect, None);
            } else if self.page != Page::Home {
                self.run(ctx, Action::Back, None);
            }
        }
    }
}

#[derive(Default)]
struct PresentationStats {
    since: Option<Instant>,
    wait: Timing,
    prepare: Timing,
}

impl PresentationStats {
    fn record(&mut self, frame: &FrameInfo, start: Instant) {
        let since = *self.since.get_or_insert(start);
        self.wait
            .record(start.saturating_duration_since(frame.ready_at));
        self.prepare.record(start.elapsed());
        let elapsed = since.elapsed();
        if elapsed >= Duration::from_secs(2) {
            let fps = self.prepare.count() as f64 / elapsed.as_secs_f64();
            rcremote::info!(
                "[client:{:016x}] render window_ms={} frame={} submitted={} fps={fps:.1} ready_to_prepare_ms={} texture_prepare_ms={}",
                frame.session, elapsed.as_millis(), frame.frame_id, self.prepare.count(), self.wait, self.prepare,
            );
            *self = Self::default();
        }
    }
}

impl eframe::App for Controller {
    fn update(&mut self, ctx: &Context, _: &mut eframe::Frame) {
        self.update_account(ctx);
        self.update_organization(ctx);
        self.update_session(ctx);
        self.frame(ctx);
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input() -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(980.0, 610.0))),
            ..Default::default()
        }
    }

    #[test]
    fn session_paints_the_remote_texture_without_the_organization_home() {
        let ctx = Context::default();
        theme::load_fonts(&ctx);
        let mut controller = Controller::new(String::new(), Box::new(NoBackend));
        controller.organization.state.signed_in = true;
        controller.organization.state.online = true;
        let has_organization_home = |output: &egui::FullOutput| {
            output.shapes.iter().any(|shape| {
                matches!(&shape.shape, egui::Shape::Text(text)
                    if matches!(text.galley.text(), "我的设备" | "通过连接码连接"))
            })
        };

        let home = ctx.run(input(), |ctx| controller.frame(ctx));
        assert!(has_organization_home(&home));

        let (send, receive) = mpsc::channel();
        controller.events = Some(receive);
        send.send(NetEvent::Connected(
            TransportKind::Direct,
            PeerInfo::local(rcremote::quic::VERSION),
        ))
        .unwrap();
        controller.size = [2, 2];
        let texture = ctx.load_texture(
            "test-screen",
            egui::ColorImage::new([2, 2], Color32::WHITE),
            egui::TextureOptions::LINEAR,
        );
        let texture_id = texture.id();
        controller.texture = Some(texture);

        let output = ctx.run(input(), |ctx| {
            controller.update_session(ctx);
            controller.frame(ctx);
        });
        assert!(controller.layout.remote());
        assert!(
            !has_organization_home(&output),
            "organization controls covered the remote screen"
        );
        let (index, picture) = output
            .shapes
            .iter()
            .enumerate()
            .find_map(|(index, shape)| match &shape.shape {
                egui::Shape::Mesh(mesh) if mesh.texture_id == texture_id => Some((index, mesh.calc_bounds())),
                _ => None,
            })
            .expect("remote texture was drawn");
        let canvas = controller.layout.canvas.rect();
        assert_eq!(picture.center(), canvas.center());
        assert_eq!(picture.size(), egui::Vec2::splat(canvas.height()));
        assert!(output.shapes[..index].iter().any(|shape| {
            matches!(&shape.shape, egui::Shape::Rect(rect) if rect.rect == canvas && rect.fill == theme::color(theme::CANVAS))
        }));
        assert!(!output.shapes[index + 1..].iter().any(|shape| {
            matches!(&shape.shape, egui::Shape::Rect(rect) if rect.fill.a() == 255 && rect.rect.contains(picture.center()))
        }));

        send.send(NetEvent::Disconnected(String::new())).unwrap();
        let returned = ctx.run(input(), |ctx| {
            controller.update_session(ctx);
            controller.frame(ctx);
        });
        assert!(controller.layout.home());
        assert!(has_organization_home(&returned));
    }

    #[cfg(windows)]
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
