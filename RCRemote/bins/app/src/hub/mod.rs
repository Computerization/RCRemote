use crate::account::{PersonalSession, TicketError};
use crate::tr;
#[cfg(any(windows, target_os = "macos"))]
mod host;
mod device_cards;
#[cfg(test)]
pub(crate) use device_cards::Preview as TestDevicePreview;
pub(crate) mod profile;
pub(crate) mod punch;
#[cfg(test)]
mod tests;

#[cfg(windows)]
pub use host::DirectGrants;
#[cfg(target_os = "macos")]
pub use host::macos::PlatformHost;
#[cfg(windows)]
#[derive(Default)]
pub struct PlatformHost {
    pub grants: std::sync::Arc<DirectGrants>,
    pub controllers: std::sync::Arc<crate::server::ActiveControllers>,
}
#[cfg(not(any(windows, target_os = "macos")))]
pub type PlatformHost = ();
#[cfg(any(windows, target_os = "macos"))]
type Hosting = Arc<std::sync::Mutex<host::Hosting>>;
#[cfg(not(any(windows, target_os = "macos")))]
type Hosting = ();

pub(crate) use profile::LocalProfile;
use profile::{normalize_url, Profile};
use rcremote::hub::{
    switch_slot, BootDevice, ConnectRequest, ConnectionMethod, Device, DeviceUpdateReport, Dial,
    EgressLocation, LoginChallenge, LoginPoll, LoginReply, Outgoing, Path, Phase, RelayLoad,
    RelayNode, RelayPresets, Report, SessionKey, SyncReply, SyncRequest, API, MAX_OUTGOING_SESSIONS,
    MAX_SYNC_REPORTS,
};
use reqwest::blocking::{Client, RequestBuilder};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::Read;
use std::net::SocketAddrV4;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

const HEARTBEAT: Duration = Duration::from_secs(2);
const ROUTE_OFFER_POLL_INTERVAL: Duration = Duration::from_millis(500);
#[cfg(any(windows, target_os = "macos"))]
const ACTIVE_HOST_POLL_INTERVAL: Duration = Duration::from_millis(500);
const LEASE: Duration = Duration::from_secs(15);
const ROUTE_TIMEOUT: Duration = Duration::from_secs(48);
const PROBE_INTERVAL: Duration = Duration::from_secs(25);
pub(crate) const RELAY_SAMPLE_MAX_AGE: Duration = PROBE_INTERVAL.saturating_mul(2);

pub(crate) fn service_unresponsive() -> &'static str {
    tr!("组织服务连接未响应", "Organization service is not responding")
}

#[derive(Clone, PartialEq)]
pub(crate) struct Settings {
    pub url: String,
    pub name: String,
    pub region: String,
    pub can_host: bool,
    pub allow_cross_account: bool,
}

impl From<&Profile> for Settings {
    fn from(profile: &Profile) -> Self {
        Self {
            url: profile.url.clone(),
            name: profile.name.clone(),
            region: profile.region.clone(),
            can_host: profile.can_host,
            allow_cross_account: profile.allow_cross_account,
        }
    }
}

#[derive(Clone)]
pub(crate) struct State {
    pub settings: Settings,
    #[cfg(target_os = "macos")]
    pub mac_host_available: bool,
    #[cfg(target_os = "macos")]
    pub mac_host_active: bool,
    pub signed_in: bool,
    /// Granted only by the latest authenticated organization heartbeat.
    pub administrator: bool,
    pub account: String,
    pub display_name: String,
    pub github_id: u64,
    pub service_version: String,
    pub local_device_id: Option<String>,
    pub online: bool,
    pub connection_failed: bool,
    pub busy: bool,
    pub connecting: bool,
    pub challenge: Option<LoginChallenge>,
    pub legacy_login: bool,
    pub devices: Vec<Device>,
    pub offline_devices: Vec<rcremote::hub::OfflineDevice>,
    pub desktop_previews: BTreeMap<String, Arc<device_cards::Preview>>,
    pub boot_devices: Vec<BootDevice>,
    pub controlled_devices: Vec<String>,
    pub update_devices: Vec<String>,
    pub update_status: BTreeMap<String, String>,
    pub relay_presets: Option<RelayPresets>,
    pub multi_session: bool,
    pub status: String,
}

impl State {
    fn new(profile: &Profile, status: String) -> Self {
        Self {
            settings: profile.into(),
            #[cfg(target_os = "macos")]
            mac_host_available: false,
            #[cfg(target_os = "macos")]
            mac_host_active: false,
            signed_in: profile.token.is_some(),
            administrator: false,
            account: profile.account.clone(),
            display_name: profile.display_name.clone(),
            github_id: profile.github_id,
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
            desktop_previews: BTreeMap::new(),
            boot_devices: Vec::new(),
            controlled_devices: Vec::new(),
            update_devices: Vec::new(),
            update_status: BTreeMap::new(),
            relay_presets: None,
            multi_session: false,
            status,
        }
    }

    fn clear_device_update_state(&mut self) {
        self.controlled_devices.clear();
        self.update_devices.clear();
        self.update_status.clear();
    }
}

enum OrganizationJoin {
    Native(String, Option<String>),
    Rcu(String, String),
}

pub(crate) type ManagementResult = Result<Option<rcremote::hub::DeviceDetails>, String>;

enum Command {
    ManageDevice {
        owner: u64, origin: String, device: rcremote::hub::DeviceSelection,
        remove: bool, reply: Sender<ManagementResult>,
    },
    DirectChecked(String),
    Apply(Settings),
    Login(Option<OrganizationJoin>, Option<(PersonalSession, u64)>),
    CancelLogin,
    Logout(Profile),
    RequestUpdate(String),
    ReportUpdate(DeviceUpdateReport),
    Connect {
        target: String,
        kbps: u32,
        relay_only: bool,
    },
    Select {
        target: String,
        kbps: u32,
        method: ConnectionMethod,
        relay_only: bool,
        relay_node: Option<String>,
        purpose: JobPurpose,
    },
    SetRouteMethod {
        target: String,
        route_id: String,
        method: ConnectionMethod,
        relay_node: Option<String>,
    },
    CancelSwitch(Switch),
    AcceptSwitch(Switch, String),
    Cancel(String),
    Report {
        target: String,
        route_id: Option<String>,
        phase: Phase,
    },
    #[cfg(windows)]
    Addresses(Vec<SocketAddrV4>),
    #[cfg(target_os = "macos")]
    MacHost(bool),
    #[cfg(any(windows, target_os = "macos"))]
    HostReport(Report),
    Shutdown,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Switch {
    pub current_id: String,
    pub generation: u64,
}

enum JobPurpose {
    Open,
    Reconnect,
    Switch(Switch),
}

pub(crate) enum Event {
    SwitchDial(String, Switch, Dial, String),
    SwitchFailed(String, Switch, String),
    Dial(String, Dial, String),
    Stop(String, String),
    RemoteUpdate(String),
    PersonalSessionExpired,
    DeviceRemoved(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RelayLatency {
    Unmeasured,
    Unavailable,
    Measured(u32),
}

pub(crate) struct RelayStatus {
    pub node: RelayNode,
    pub load: RelayLoad,
    pub latency: RelayLatency,
    pub measured_at: Option<Instant>,
}

enum Update {
    RouteSupport(bool),
    RelayNodes(Option<Vec<RelayStatus>>),
    EgressLocation(Option<EgressLocation>),
    State(Box<State>),
    LeftOrganization,
    Event(Event),
}

pub(crate) struct Agent {
    pub state: State,
    pub supports_route_switch: bool,
    pub relay_nodes: Option<Arc<[RelayStatus]>>,
    pub egress_location: Option<EgressLocation>,
    commands: Sender<Command>,
    updates: Receiver<Update>,
    local_profile: Arc<LocalProfile>,
    http: Option<Client>,
    awaiting_logout: bool,
    #[cfg(target_os = "macos")]
    mac_host: PlatformHost,
    #[cfg(windows)]
    addresses: Vec<SocketAddrV4>,
    #[cfg(windows)]
    hosting: Hosting,
}

impl Agent {
    pub fn new(platform_host: PlatformHost) -> Self {
        Self::with_profile(platform_host, LocalProfile::default())
    }

    /// Pre-login hosting runs inside the console session's SYSTEM bridge with
    /// no user profile; the machine-scoped profile carries the signed-in user's
    /// Hub credentials so the device stays reachable before anyone signs in.
    #[cfg(windows)]
    pub(crate) fn with_machine_profile(platform_host: PlatformHost) -> Self {
        Self::with_profile(platform_host, LocalProfile::machine(crate::prelogin::profile_path()))
    }

    fn with_profile(platform_host: PlatformHost, local_profile: LocalProfile) -> Self {
        let local_profile = Arc::new(local_profile);
        let (tx, rx) = mpsc::channel();
        let (out, updates) = mpsc::channel();
        let (profile, status) = match local_profile.load() {
            Ok(profile) => {
                let status = if profile.token.is_some() {
                    tr!("正在连接组织服务", "Connecting to the organization service…")
                } else {
                    ""
                };
                (profile, status.into())
            }
            Err(error) => (
                Profile::default(),
                tr!(format!("无法读取组织接入配置 / {error}"), format!("Could not read the organization settings / {error}")),
            ),
        };
        #[cfg(target_os = "macos")]
        let mac_host = {
            platform_host.set_enabled(profile.token.is_some() && profile.can_host);
            platform_host.clone()
        };
        #[cfg(any(windows, target_os = "macos"))]
        let hosting = Arc::new(std::sync::Mutex::new(host::Hosting::new(platform_host)));
        #[cfg(not(any(windows, target_os = "macos")))]
        let hosting = platform_host;
        let mut state = State::new(&profile, status.clone());
        // Make the stored profile available to the pre-login host right away,
        // even if this session never saves again.
        local_profile.publish_existing();
        let sender = tx.clone();
        // All requests to the configured Hub, including pre-authentication, use this client.
        let http = match Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(12))
            .build()
        {
            Ok(http) => {
                let worker_http = http.clone();
                let local_profile = local_profile.clone();
                #[cfg(windows)]
                let hosting = hosting.clone();
                std::thread::spawn(move || {
                    let state = State::new(&profile, status);
                    Worker::new(worker_http, profile, state, out, hosting, sender, local_profile).run(rx);
                });
                Some(http)
            }
            Err(_) => {
                state.status = tr!("无法初始化组织服务的 HTTPS 客户端", "Could not initialize the HTTPS client").into();
                state.connection_failed = true;
                None
            }
        };
        Self {
            supports_route_switch: false,
            relay_nodes: None,
            egress_location: None,
            commands: tx,
            updates,
            http,
            #[cfg(target_os = "macos")]
            mac_host,
            state,
            local_profile,
            awaiting_logout: false,
            #[cfg(windows)]
            addresses: Vec::new(),
            #[cfg(windows)]
            hosting,
        }
    }

    #[cfg(test)]
    pub(crate) fn isolated() -> Self {
        Self {
            state: State::new(&Profile::default(), String::new()),
            supports_route_switch: true,
            relay_nodes: None,
            egress_location: None,
            commands: mpsc::channel().0,
            updates: mpsc::channel().1,
            http: None,
            local_profile: Arc::new(LocalProfile::new(
                std::env::temp_dir().join(format!("rcr-isolated-{}", rcremote::crypto::gen_token())),
            )),
            awaiting_logout: false,
            #[cfg(target_os = "macos")]
            mac_host: PlatformHost::default(),
            #[cfg(windows)]
            addresses: Vec::new(),
            #[cfg(windows)]
            hosting: Hosting::default(),
        }
    }

    pub fn poll(&mut self) -> Vec<Event> {
        let mut events = Vec::new();
        while let Ok(update) = self.updates.try_recv() {
            match update {
                Update::LeftOrganization => self.awaiting_logout = false,
                _ if self.awaiting_logout => continue,
                Update::RouteSupport(supported) => self.supports_route_switch = supported,
                Update::RelayNodes(nodes) => self.relay_nodes = nodes.map(Arc::from),
                Update::EgressLocation(location) => self.egress_location = location,
                Update::State(state) => {
                    if !state.signed_in {
                        events.retain(|event| !matches!(event, Event::RemoteUpdate(_)));
                    }
                    self.state = *state;
                }
                Update::Event(event) => events.push(event),
            }
        }
        events
    }

    pub fn relay_region(&self) -> &str {
        let configured = self.state.settings.region.trim();
        if configured.is_empty() {
            self.egress_location
                .as_ref()
                .map_or("", EgressLocation::relay_region_hint)
        } else {
            configured
        }
    }

    pub fn apply(&mut self, settings: Settings) {
        self.state.busy = true;
        self.send(Command::Apply(settings));
    }

    #[cfg(target_os = "macos")]
    pub fn set_mac_host(&mut self, enable: bool) {
        if !enable {
            // Stop live and pending grants even while the worker is waiting for HTTP.
            self.mac_host.set_enabled(false);
        }
        self.state.busy = true;
        self.send(Command::MacHost(enable));
    }

    pub fn login(&mut self, code: &str, session: Option<(PersonalSession, u64)>) {
        let code = if code.trim().is_empty() {
            None
        } else {
            let parsed = if code.trim_start().starts_with(rcremote::hub::RCU_ORGANIZATION_PREFIX) {
                rcremote::hub::parse_rcu_organization_code(code)
                    .map(|(origin, token)| OrganizationJoin::Rcu(origin, token))
            } else {
                rcremote::hub::parse_join_code(code)
                    .map(|(origin, key)| OrganizationJoin::Native(origin, key))
            };
            match parsed {
                Ok(code) => Some(code),
                Err(error) => {
                    self.state.status = error;
                    return;
                }
            }
        };
        self.state.busy = true;
        self.state.legacy_login = false;
        self.state.status = tr!("正在连接组织服务", "Connecting to the organization service…").into();
        self.send(Command::Login(code, session));
    }

    pub fn cancel_login(&mut self) {
        self.send(Command::CancelLogin);
    }

    pub(crate) fn admin_access(&self, origin: &str, account: u64) -> Option<(Client, String)> {
        if !self.state.signed_in || !self.state.online || !self.state.administrator || account != self.state.github_id {
            return None;
        }
        let profile = self.local_profile.load().ok()?;
        if profile.github_id != account || profile.url != origin {
            return None;
        }
        Some((self.http.as_ref()?.clone(), profile.token?))
    }

    pub fn logout(&mut self) -> Result<(), String> {
        let profile = self.local_profile.leave(&self.state.settings).map_err(local_profile_error)?;
        #[cfg(windows)]
        self.hosting.lock().unwrap().reconcile(Vec::new(), &self.commands, None);
        #[cfg(target_os = "macos")]
        self.mac_host.set_enabled(false);
        crate::telemetry::policy(false);
        crate::telemetry::logs::policy(false);
        self.state = State::new(&profile, String::new());
        self.supports_route_switch = false;
        self.relay_nodes = None;
        self.egress_location = None;
        self.awaiting_logout = self.commands.send(Command::Logout(profile)).is_ok();
        if !self.awaiting_logout {
            self.local_profile.finish_leave();
        }
        Ok(())
    }

    pub(crate) fn manage_device(&self, id: String, online: bool, remove: bool) -> Receiver<ManagementResult> {
        let (reply, receive) = mpsc::channel();
        self.send(Command::ManageDevice {
            owner: self.state.github_id, origin: self.state.settings.url.clone(),
            device: rcremote::hub::DeviceSelection { id, online }, remove, reply,
        });
        receive
    }

    pub fn request_update(&self, target: String) {
        self.send(Command::RequestUpdate(target));
    }

    pub fn report_update(&self, id: String, state: &str) {
        self.send(Command::ReportUpdate(DeviceUpdateReport {
            id,
            state: state.into(),
        }));
    }

    pub fn connect(&mut self, target: String, kbps: u32, relay_only: bool) {
        self.state.connecting = true;
        self.state.status = tr!("正在连接设备", "Connecting to the device…").into();
        self.send(Command::Connect {
            target,
            kbps,
            relay_only,
        });
    }

    pub fn switch_route_via(
        &self,
        current: Switch,
        target: &str,
        kbps: u32,
        method: ConnectionMethod,
        node: Option<String>,
    ) {
        self.send(Command::Select {
            target: target.into(),
            kbps,
            method,
            relay_only: method == ConnectionMethod::Relay,
            relay_node: node,
            purpose: JobPurpose::Switch(current),
        });
    }

    pub fn reconnect_via(
        &self,
        target: &str,
        kbps: u32,
        method: ConnectionMethod,
        prefer_relay: bool,
        node: Option<String>,
    ) {
        self.send(Command::Select {
            target: target.into(),
            kbps,
            method,
            relay_only: method == ConnectionMethod::Relay
                || (method == ConnectionMethod::Auto && prefer_relay),
            relay_node: node,
            purpose: JobPurpose::Reconnect,
        });
    }

    pub fn set_route_method(
        &self,
        target: &str,
        route_id: &str,
        method: ConnectionMethod,
        relay_node: Option<String>,
    ) {
        self.send(Command::SetRouteMethod {
            target: target.into(),
            route_id: route_id.into(),
            method,
            relay_node,
        });
    }

    pub fn cancel_switch(&self, switch: Switch) {
        self.send(Command::CancelSwitch(switch));
    }

    pub fn accept_switch(&self, switch: Switch, new_id: String) {
        self.send(Command::AcceptSwitch(switch, new_id));
    }

    pub fn cancel(&self, target: &str) {
        self.send(Command::Cancel(target.into()));
    }

    pub fn report(&self, target: &str, phase: Phase) {
        self.send(Command::Report {
            target: target.into(),
            route_id: None,
            phase,
        });
    }

    pub fn report_route(&self, target: &str, route_id: &str, phase: Phase) {
        self.send(Command::Report {
            target: target.into(),
            route_id: Some(route_id.into()),
            phase,
        });
    }

    #[cfg(windows)]
    pub fn update_addresses(&mut self, addresses: Vec<SocketAddrV4>) {
        if self.addresses != addresses {
            self.send(Command::Addresses(addresses.clone()));
            self.addresses = addresses;
        }
    }

    fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        self.mac_host.set_enabled(false);
        self.send(Command::Shutdown);
    }
}

struct DirectCheck {
    id: String,
    attempts: Vec<Arc<rcremote::transport::ConnectAttempt>>,
    result: Arc<std::sync::Mutex<Option<Vec<SocketAddrV4>>>>,
}

impl DirectCheck {
    fn start(id: String, addresses: Vec<SocketAddrV4>, wake: Sender<Command>) -> Self {
        let mut unique = Vec::with_capacity(4);
        for address in addresses.into_iter().take(4) {
            if !unique.contains(&address) { unique.push(address); }
        }
        let check = Self {
            id, attempts: (0..unique.len()).map(|_| Arc::default()).collect(),
            result: Default::default(),
        };
        let attempts = check.attempts.clone();
        let result = check.result.clone();
        let offer = check.id.clone();
        // Each preview needs its own cancellation handle. Publish the first
        // compatible route without waiting for unrelated silent interfaces.
        std::thread::spawn(move || {
            let (tx, rx) = mpsc::channel();
            for (address, attempt) in unique.into_iter().zip(attempts.iter().cloned()) {
                let tx = tx.clone();
                std::thread::spawn(move || {
                    if !attempt.is_cancelled() && crate::connection::direct_reachable(address, &attempt) {
                        let _ = tx.send(address);
                    }
                    attempt.finish();
                });
            }
            drop(tx);
            let reachable = rx.recv().ok().into_iter().collect();
            for attempt in attempts { attempt.cancel(); }
            *result.lock().unwrap() = Some(reachable);
            let _ = wake.send(Command::DirectChecked(offer));
        });
        check
    }
}

impl Drop for DirectCheck {
    fn drop(&mut self) {
        for attempt in &self.attempts { attempt.cancel(); }
    }
}

struct Job {
    target: String,
    method: ConnectionMethod,
    relay_node: Option<String>,
    switch: Option<Switch>,
    check: Option<DirectCheck>,
    punch: Option<punch::Permit>,
    offer_poll_until: Option<Instant>,
    request: Option<ConnectRequest>,
    key: SessionKey,
    id: Option<String>,
    started: Instant,
    active: bool,
    opening: bool,
}

struct RelaySample {
    address: String,
    measured_at: Instant,
    rtt_ms: Option<u32>,
}

struct Worker {
    http: Client,
    profile: Profile,
    local_profile: Arc<LocalProfile>,
    output: Sender<Update>,
    state: State,
    #[cfg(any(windows, target_os = "macos"))]
    hosting: Hosting,
    sender: Sender<Command>,
    addresses: Vec<SocketAddrV4>,
    login_at: Option<(Instant, Instant)>,
    next_sync: Instant,
    last_sync: Option<Instant>,
    device_cards: device_cards::Sync,
    codec_diagnostics_supported: bool,
    video_log_fields_supported: bool,
    sent_codec_diagnostics: Vec<rcremote::hub::CodecDiagnostic>,
    direct_candidates: bool,
    next_probe: Instant,
    probes: Option<Receiver<BTreeMap<String, RelaySample>>>,
    relay_samples: BTreeMap<String, RelaySample>,
    reports: Vec<Report>,
    jobs: BTreeMap<String, Job>,
    cancels: BTreeSet<String>,
    update_targets: VecDeque<String>,
    update_reports: VecDeque<DeviceUpdateReport>,
    seen_update_requests: BTreeSet<String>,
}

impl Worker {
    fn new(
        http: Client,
        profile: Profile,
        state: State,
        out: Sender<Update>,
        hosting: Hosting,
        sender: Sender<Command>,
        local_profile: Arc<LocalProfile>,
    ) -> Self {
        #[cfg(not(any(windows, target_os = "macos")))]
        let _ = hosting;
        Self {
            http,
            profile,
            local_profile,
            output: out,
            state,
            #[cfg(any(windows, target_os = "macos"))]
            hosting,
            sender,
            addresses: Vec::new(),
            login_at: None,
            next_sync: Instant::now(),
            last_sync: None,
            device_cards: Default::default(),
            codec_diagnostics_supported: false,
            video_log_fields_supported: false,
            sent_codec_diagnostics: Vec::new(),
            direct_candidates: false,
            next_probe: Instant::now(),
            probes: None,
            relay_samples: BTreeMap::new(),
            reports: Vec::new(),
            jobs: BTreeMap::new(),
            cancels: BTreeSet::new(),
            update_targets: VecDeque::new(),
            update_reports: VecDeque::new(),
            seen_update_requests: BTreeSet::new(),
        }
    }

    fn run(mut self, commands: Receiver<Command>) {
        self.publish();
        loop {
            let now = Instant::now();
            if !self.local_profile.is_leaving() && self.login_at.is_some_and(|(next, _)| now >= next) {
                self.poll_login();
                self.publish();
            }
            if !self.local_profile.is_leaving() && self.profile.token.is_some() && now >= self.next_sync {
                self.sync();
                self.publish();
            }
            let next = self.login_at.map_or(Duration::from_secs(60), |(at, _)| {
                at.saturating_duration_since(Instant::now())
            });
            let wait = if self.profile.token.is_some() {
                next.min(self.next_sync.saturating_duration_since(Instant::now()))
            } else {
                next
            };
            match commands.recv_timeout(wait) {
                Ok(Command::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    crate::telemetry::policy(false);
                    crate::telemetry::logs::policy(false);
                    break;
                }
                Ok(command) => {
                    if self.local_profile.is_leaving() && !matches!(command, Command::Logout(_)) {
                        continue;
                    }
                    self.command(command);
                    self.publish();
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
        self.set_offers(Vec::new());
    }

    fn command(&mut self, command: Command) {
        match command {
            Command::DirectChecked(id) => {
                if self.jobs.values().any(|job| job.check.as_ref().is_some_and(|c| c.id == id)) {
                    self.next_sync = Instant::now();
                }
            }
            Command::Apply(settings) => {
                self.state.status = match self.apply(settings) {
                    Ok(()) => tr!("组织接入设置已保存", "Organization settings saved").into(),
                    Err(error) => error,
                };
            }
            Command::Login(code, session) => {
                self.state.legacy_login = false;
                if let Err(error) = self.begin_login(code, session) {
                    self.state.status = error;
                }
            }
            Command::CancelLogin => {
                self.login_at = None;
                self.state.challenge = None;
                self.state.status = tr!("已取消登录", "Sign-in cancelled").into();
            }
            Command::Logout(profile) => self.logout(profile),
            Command::ManageDevice { owner, origin, device, remove, reply } => {
                let result = if self.profile.github_id != owner || self.profile.url != origin
                    || self.profile.token.is_none() || self.local_profile.is_leaving() {
                    Err(tr!("账号状态已变化，请重新打开设备管理。", "Account changed. Reopen device management.").into())
                } else {
                    let path = if remove { "/device/remove" } else { "/device/details" };
                    match self.request(path).json(&device).send() {
                        Ok(response) if remove && response.status() == reqwest::StatusCode::NO_CONTENT => {
                            self.next_sync = Instant::now();
                            Ok(None)
                        }
                        Ok(response) if !remove && response.status() == reqwest::StatusCode::OK => {
                            response.json::<rcremote::hub::DeviceDetails>().ok().filter(|d| d.id == device.id)
                                .map(Some).ok_or_else(|| tr!("设备信息无效", "Invalid device details").into())
                        }
                        Ok(response) if response.status() == reqwest::StatusCode::CONFLICT =>
                            Err(tr!("设备状态已变化，请刷新后重新确认。", "Device state changed. Refresh and confirm again.").into()),
                        Ok(response) if response.status() == reqwest::StatusCode::NOT_FOUND =>
                            Err(tr!("设备不存在、无管理权限或组织服务需要升级。", "Device unavailable. Check ownership or upgrade the Hub.").into()),
                        _ => Err(tr!("无法确认操作结果，请刷新设备列表。", "Could not confirm the result. Refresh the device list.").into()),
                    }
                };
                let _ = reply.send(result);
                crate::gui::wake();
            }
            Command::RequestUpdate(target) => {
                if self.profile.token.is_some() && !self.update_targets.contains(&target) {
                    self.update_targets.push_back(target);
                    self.next_sync = Instant::now();
                }
            }
            Command::ReportUpdate(report) => {
                if self.profile.token.is_some() {
                    self.update_reports.push_back(report);
                    self.next_sync = Instant::now();
                }
            }
            Command::Connect {
                target,
                kbps,
                relay_only,
            } => {
                self.start_job(
                    target,
                    kbps,
                    ConnectionMethod::Auto,
                    relay_only,
                    None,
                    JobPurpose::Open,
                );
            }
            Command::Select {
                target,
                kbps,
                method,
                relay_only,
                relay_node,
                purpose,
            } => {
                self.start_job(target, kbps, method, relay_only, relay_node, purpose);
            }
            Command::SetRouteMethod {
                target,
                route_id,
                method,
                relay_node,
            } => {
                if let Some(job) = self.jobs.get_mut(&target) {
                    if job.active && job.id.as_deref() == Some(&route_id) {
                        job.method = method;
                        job.relay_node = relay_node.filter(|_| method == ConnectionMethod::Relay);
                    }
                }
            }
            Command::CancelSwitch(switch) => {
                let slot = switch_slot(&switch.current_id);
                if self.jobs.get(&slot).and_then(|j| j.switch.as_ref()) == Some(&switch) {
                    self.jobs.remove(&slot);
                    self.next_sync = Instant::now();
                }
            }
            Command::AcceptSwitch(switch, id) => {
                let slot = switch_slot(&switch.current_id);
                if self.jobs.get(&slot).is_some_and(|j| {
                    j.switch.as_ref() == Some(&switch) && j.id.as_ref() == Some(&id)
                }) {
                    let mut job = self.jobs.remove(&slot).unwrap();
                    job.request = None;
                    job.switch = None;
                    job.active = true;
                    self.jobs.insert(job.target.clone(), job);
                    // Commit before withdrawing this proposal, even when ordinary reports fill a batch.
                    self.reports.insert(
                        0,
                        Report {
                            offer_id: id,
                            phase: Phase::Active,
                            public_key: None,
                        },
                    );
                    self.next_sync = Instant::now();
                }
            }
            Command::Cancel(target) => {
                if self.jobs.remove(&target).is_some() {
                    self.jobs.retain(|_, job| job.target != target);
                    self.cancels.insert(target);
                    self.state.status = tr!("已取消连接", "Connection cancelled").into();
                    self.next_sync = Instant::now();
                }
            }
            Command::Report {
                target,
                route_id,
                phase,
            } => {
                let Some(job) = self.jobs.get_mut(&target) else {
                    return;
                };
                if route_id
                    .as_ref()
                    .is_some_and(|id| job.id.as_ref() != Some(id))
                {
                    return;
                }
                if let Some(id) = &job.id {
                    self.reports.push(Report {
                        offer_id: id.clone(),
                        phase,
                        public_key: None,
                    });
                }
                if phase == Phase::Active {
                    job.active = true;
                    self.state.status = tr!("已接入组织服务", "Connected to the organization service").into();
                }
                if phase == Phase::Finished {
                    if job.id.is_none() {
                        self.cancels.insert(target.clone());
                    }
                    self.jobs.remove(&target);
                    self.state.status = tr!("已断开远程会话", "Remote session disconnected").into();
                }
                self.next_sync = Instant::now();
            }
            #[cfg(windows)]
            Command::Addresses(addresses) => {
                self.addresses = addresses;
                self.next_sync = Instant::now();
            }
            #[cfg(target_os = "macos")]
            Command::MacHost(enabled) => {
                self.state.status = match self.set_mac_host(enabled) {
                    Ok(()) if enabled => tr!("已开启组织被控", "Organization hosting enabled").into(),
                    Ok(()) => tr!("已关闭组织被控", "Organization hosting disabled").into(),
                    Err(error) => error,
                };
            }
            #[cfg(any(windows, target_os = "macos"))]
            Command::HostReport(report) => {
                if self.hosting.lock().unwrap().report(&report) {
                    self.reports.push(report);
                    self.next_sync = Instant::now();
                }
            }
            Command::Shutdown => unreachable!(),
        }
    }

    fn start_job(
        &mut self,
        target: String,
        kbps: u32,
        method: ConnectionMethod,
        relay_only: bool,
        relay_node: Option<String>,
        purpose: JobPurpose,
    ) {
        let opening = matches!(purpose, JobPurpose::Open);
        let switch = match purpose {
            JobPurpose::Switch(s) => Some(s),
            _ => None,
        };
        let slot = switch
            .as_ref()
            .map_or_else(|| target.clone(), |s| switch_slot(&s.current_id));
        let error = if !self.state.online {
            Some(tr!("组织服务尚未连接", "Organization service offline"))
        } else if let Some(s) = &switch {
            (!self
                .jobs
                .get(&target)
                .is_some_and(|job| job.active && job.id.as_ref() == Some(&s.current_id)))
            .then_some(tr!("原连接已结束", "The original connection ended"))
        } else if self.jobs.contains_key(&target) {
            return;
        } else if !self.state.multi_session && !self.jobs.is_empty() {
            Some(tr!("当前组织服务版本仅支持一个远程会话", "This organization service version supports one remote session"))
        } else {
            (self
                .jobs
                .values()
                .filter(|job| job.switch.is_none())
                .count()
                >= MAX_OUTGOING_SESSIONS)
                .then_some(tr!("远程会话数已达到上限", "Remote session limit reached"))
        };
        if let Some(error) = error {
            match switch {
                Some(s) => self.emit(Event::SwitchFailed(target, s, error.into())),
                None => self.failed(&target, error.into()),
            }
            return;
        }
        let key = SessionKey::new();
        let relay_node = if method == ConnectionMethod::Relay {
            relay_node
        } else {
            None
        };
        // Keep the epoch from job creation when retrying the same request.
        let target_epoch = self
            .state
            .devices
            .iter()
            .find(|device| device.id == target)
            .and_then(|device| device.host_epoch.clone());
        let request = ConnectRequest {
            target: target.clone(),
            target_epoch,
            bitrate_kbps: kbps,
            relay_only,
            public_key: key.public_key(),
            connection_method: method,
            relay_node: relay_node.clone(),
        };
        self.jobs.insert(
            slot,
            Job {
                target,
                method,
                relay_node,
                switch,
                check: None,
                punch: None,
                offer_poll_until: None,
                request: Some(request),
                key,
                id: None,
                active: false,
                opening,
                started: Instant::now(),
            },
        );
        if opening {
            self.state.status = tr!("正在连接设备", "Connecting to the device…").into();
        }
        self.next_sync = Instant::now();
    }

    fn publish(&mut self) {
        #[cfg(target_os = "macos")]
        {
            self.state.mac_host_active = self.hosting.lock().unwrap().is_controlled();
        }
        self.state.settings = Settings::from(&self.profile);
        self.state.signed_in = self.profile.token.is_some();
        self.state.connecting = self.jobs.values().any(|job| job.opening && !job.active);
        let _ = self
            .output
            .send(Update::State(Box::new(self.state.clone())));
        crate::gui::wake();
    }

    fn emit(&self, event: Event) {
        let _ = self.output.send(Update::Event(event));
        crate::gui::wake();
    }

    fn request(&self, path: &str) -> RequestBuilder {
        let request = self.http.post(format!("{}{API}{path}", self.profile.url));
        match &self.profile.token {
            Some(token) => request.bearer_auth(token),
            None => request,
        }
    }

    fn apply(&mut self, settings: Settings) -> Result<(), String> {
        let url = normalize_url(&settings.url)?;
        if self.profile.token.is_some() && url != self.profile.url {
            return Err(tr!("更换组织服务前请先退出当前账号", "Sign out before switching organization services").into());
        }
        #[cfg(target_os = "macos")]
        let host = self.profile.can_host;
        #[cfg(not(target_os = "macos"))]
        let host = cfg!(windows) && settings.can_host && self.profile.token.is_some();
        let profile = Profile {
            url,
            name: settings.name.trim().chars().take(64).collect(),
            region: settings.region.trim().chars().take(32).collect(),
            can_host: host,
            allow_cross_account: cfg!(windows) && host && settings.allow_cross_account,
            ..self.profile.clone()
        };
        self.local_profile.save(&profile)
            .map_err(|error| tr!(format!("无法保存组织设置 / {error}"), format!("Could not save organization settings / {error}")))?;
        self.profile = profile;
        if !host {
            self.state.local_device_id = None;
            self.set_offers(Vec::new());
        }
        self.next_sync = Instant::now();
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn set_mac_host(&mut self, enabled: bool) -> Result<(), String> {
        if self.profile.token.is_none() {
            return Err(tr!("请先登录组织服务", "Sign in to your organization first").into());
        }
        if enabled {
            crate::macos_host::permissions(false).map_err(|permission| permission.message().to_owned())?;
        } else {
            self.hosting.lock().unwrap().set_enabled(false);
            self.refresh_mac_host();
            self.next_sync = Instant::now();
        }
        let profile = Profile {
            can_host: enabled,
            allow_cross_account: false,
            ..self.profile.clone()
        };
        self.local_profile.save(&profile).map_err(local_profile_error)?;
        self.profile = profile;
        self.hosting.lock().unwrap().set_enabled(enabled);
        self.refresh_mac_host();
        self.next_sync = Instant::now();
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn refresh_mac_host(&mut self) {
        let enabled = !self.local_profile.is_leaving() && self.hosting.lock().unwrap().enabled();
        let available = self.profile.token.is_some()
            && enabled
            && crate::macos_host::permissions(false).is_ok();
        self.state.mac_host_available = available;
        self.addresses = self.hosting.lock().unwrap().addresses(available);
        if !available {
            self.set_offers(Vec::new());
        }
    }

    fn begin_login(
        &mut self,
        code: Option<OrganizationJoin>,
        personal: Option<(PersonalSession, u64)>,
    ) -> Result<(), String> {
        if self.login_at.is_some() {
            return Ok(());
        }
        if self.profile.token.is_some() {
            return Err(tr!("更换组织服务前请先退出当前账号", "Sign out before switching organization services").into());
        }
        let (url, join_secret) = match code {
            Some(OrganizationJoin::Native(origin, key)) => (origin, key),
            Some(OrganizationJoin::Rcu(origin, token)) => self.resolve_organization(&origin, &token)?,
            None => (self.profile.url.clone(), self.profile.join_secret.clone()),
        };
        if url.is_empty() {
            return Err(tr!("请输入管理员提供的组织接入码", "Enter your administrator's organization code").into());
        }
        if let Some((session, github_id)) = personal.filter(|_| url.starts_with("https://")) {
            return self.join_with_account(url, join_secret, &session, github_id);
        }
        let mut request = self.http.post(format!("{url}{API}/login"));
        if let Some(key) = &join_secret {
            request = request.header(rcremote::hub::JOIN_HEADER, key);
        }
        let response = request
            .send()
            .map_err(|_| service_unresponsive())?;
        if response.status() == reqwest::StatusCode::FORBIDDEN {
            return Err(tr!("组织接入码已失效或不匹配，请向管理员获取新码", "The organization code is invalid or expired. Request a new code from your administrator.").into());
        }
        let challenge: LoginChallenge = response_json(response)?;
        if challenge.verification_uri != "https://github.com/login/device" {
            return Err(tr!("组织服务返回了无效的 GitHub 登录地址", "The organization service returned an invalid GitHub sign-in URL").into());
        }
        let now = Instant::now();
        self.login_at = Some((
            now + Duration::from_secs(challenge.interval.clamp(5, 120)),
            now + Duration::from_secs(challenge.expires_in.min(900)),
        ));
        self.state.challenge = Some(challenge);
        self.state.status = tr!("等待 GitHub 授权", "Waiting for GitHub authorization").into();
        self.profile.url = url;
        self.profile.join_secret = join_secret;
        Ok(())
    }

    fn resolve_organization(&self, origin: &str, token: &str) -> Result<(String, Option<String>), String> {
        let invalid = || tr!("RCU 返回的 RCRemote 组织邀请无效", "RCU returned an invalid RCRemote invitation").to_owned();
        let response = self.http.post(format!("{origin}/rcu/organization/v1/rcremote"))
            .bearer_auth(token)
            .send()
            .map_err(|_| tr!("无法连接 RCU 组织服务", "Could not reach RCU organization service"))?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            return Err(tr!("RCU 组织码已失效，请向管理员获取当前组织码", "The RCU organization code is invalid. Ask your administrator for the current code.").into());
        }
        if response.status() != reqwest::StatusCode::OK {
            return Err(tr!("RCU 暂未提供 RCRemote 接入信息", "RCU has no RCRemote invitation available").into());
        }
        let mut body = Vec::new();
        response.take(1025).read_to_end(&mut body).map_err(|_| invalid())?;
        if body.len() > 1024 {
            return Err(invalid());
        }
        let code: String = serde_json::from_slice(&body).map_err(|_| invalid())?;
        let (url, key) = rcremote::hub::parse_join_code(&code).map_err(|_| invalid())?;
        if !url.starts_with("https://") {
            return Err(invalid());
        }
        Ok((url, key))
    }

    fn join_with_account(
        &mut self,
        url: String,
        join_secret: Option<String>,
        session: &PersonalSession,
        github_id: u64,
    ) -> Result<(), String> {
        let ticket = match session.ticket(&url) {
            Ok(ticket) => ticket,
            Err(TicketError::Expired) => {
                self.emit(Event::PersonalSessionExpired);
                return Err(tr!("GitHub 登录已过期，请重新验证后接入。", "GitHub sign-in has expired. Sign in again to join.").into());
            }
            Err(_) => return Err(tr!("暂时无法验证 GitHub 账号，请稍后重试。", "Could not verify your GitHub account. Try again shortly.").into()),
        };
        let mut request = self.http.post(format!("{url}{API}/login/ticket"))
            .json(&serde_json::json!({"ticket": ticket, "issuer": session.issuer()}));
        if let Some(key) = &join_secret {
            request = request.header(rcremote::hub::JOIN_HEADER, key);
        }
        let response = request.send().map_err(|_| service_unresponsive())?;
        match response.status() {
            reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::METHOD_NOT_ALLOWED => {
                self.state.legacy_login = true;
                return Err(tr!("此组织服务需要单独授权，请联系管理员升级。", "This organization requires separate authorization until its administrator updates it.").into());
            }
            reqwest::StatusCode::FORBIDDEN => {
                return Err(tr!("组织未接受此账号、身份签发方或接入码，请联系组织管理员。", "The organization did not accept this account, identity issuer or join code. Contact your administrator.").into());
            }
            _ => {}
        }
        let reply: LoginReply = response_json(response)?;
        if !matches!(&reply, LoginReply::Authorized { github_id: id, .. } if *id == github_id) {
            return Err(tr!("组织服务返回了不匹配的账号，请联系组织管理员。", "The organization returned a different account. Contact your administrator.").into());
        }
        self.profile.url = url;
        self.profile.join_secret = join_secret;
        self.complete_login(reply)
    }

    fn complete_login(&mut self, reply: LoginReply) -> Result<(), String> {
        let LoginReply::Authorized { token, account, display_name, github_id } = reply else {
            return Err(tr!("登录已失效，请重新登录", "Your sign-in expired. Sign in again.").into());
        };
        if !rcremote::relay::valid_secret(&token) {
            return Err(tr!("组织服务返回了无效的登录凭据", "The organization returned an invalid session credential").into());
        }
        crate::telemetry::policy(false);
        self.reset_diagnostics();
        self.profile.token = Some(token);
        self.profile.can_host = cfg!(windows);
        self.profile.account = account;
        self.profile.display_name = display_name;
        self.profile.github_id = github_id;
        if let Err(error) = self.local_profile.save(&self.profile) {
            let _ = self.request("/logout").send();
            self.profile.token = None;
            return Err(tr!(format!("无法保存登录凭据 / {error}"), format!("Could not save sign-in credentials / {error}")));
        }
        self.update_identity();
        self.state.status = tr!("已登录，正在同步设备", "Signed in. Syncing devices…").into();
        self.next_sync = Instant::now();
        Ok(())
    }

    fn poll_login(&mut self) {
        let (Some((_, expires)), Some(challenge)) = (self.login_at, &self.state.challenge) else {
            return;
        };
        let now = Instant::now();
        let reply = if now >= expires {
            Ok(LoginReply::Expired)
        } else {
            json(self.request("/login/poll").json(&LoginPoll {
                id: challenge.id.clone(),
            }))
        };
        match reply {
            Ok(LoginReply::Pending { interval }) => {
                self.login_at = Some((
                    Instant::now() + Duration::from_secs(interval.clamp(5, 120)),
                    expires,
                ));
                return;
            }
            Ok(reply) => {
                if let Err(error) = self.complete_login(reply) {
                    self.state.status = error;
                }
            }
            Err(error) => self.state.status = error,
        }
        self.login_at = None;
        self.state.challenge = None;
    }

    fn logout(&mut self, profile: Profile) {
        let revoke = self.profile.token.as_ref().map(|_| self.request("/logout"));
        self.profile = profile;
        self.clear_session();
        self.state = State::new(&self.profile, String::new());
        self.local_profile.finish_leave();
        let _ = self.output.send(Update::LeftOrganization);
        if let Some(request) = revoke {
            let _ = std::thread::Builder::new().spawn(move || {
                let _ = request.timeout(Duration::from_secs(4)).send();
            });
        }
    }

    fn reset_diagnostics(&mut self) {
        self.codec_diagnostics_supported = false;
        self.sent_codec_diagnostics.clear();
        crate::telemetry::logs::policy(false);
    }

    fn forget_login(&mut self) -> Result<(), String> {
        self.profile.token = None;
        self.profile.can_host = false;
        self.profile.allow_cross_account = false;
        self.profile.account.clear();
        self.profile.display_name.clear();
        self.profile.github_id = 0;
        self.clear_session();
        self.local_profile.save(&self.profile).map_err(local_profile_error)
    }

    fn clear_session(&mut self) {
        crate::telemetry::policy(false);
        self.reset_diagnostics();
        self.login_at = None;
        self.last_sync = None;
        self.state.challenge = None;
        self.update_identity();
        self.state.service_version.clear();
        self.state.administrator = false;
        self.state.devices.clear();
        self.state.offline_devices.clear();
        self.state.desktop_previews.clear();
        self.device_cards = Default::default();
        self.state.boot_devices.clear();
        self.state.clear_device_update_state();
        self.update_targets.clear();
        self.update_reports.clear();
        self.seen_update_requests.clear();
        self.state.online = false;
        self.state.connection_failed = false;
        self.state.local_device_id = None;
        self.state.relay_presets = None;
        self.state.multi_session = false;
        let _ = self.output.send(Update::RelayNodes(None));
        let _ = self.output.send(Update::EgressLocation(None));
        self.reports.clear();
        self.relay_samples.clear();
        self.probes = None;
        self.next_probe = Instant::now();
        self.cancels.clear();
        #[cfg(target_os = "macos")]
        {
            self.hosting.lock().unwrap().set_enabled(false);
            self.refresh_mac_host();
        }
        self.set_offers(Vec::new());
        self.stop_all(tr!("组织登录已结束", "Organization sign-in ended"));
        self.direct_candidates = false;
    }

    fn sync_request(&self) -> SyncRequest {
        #[cfg(target_os = "macos")]
        let can_host = self.state.mac_host_available;
        #[cfg(not(target_os = "macos"))]
        let can_host = cfg!(windows) && self.profile.can_host;
        let multi_session = self.state.multi_session;
        let cancel_targets: Vec<_> = self
            .cancels
            .iter()
            .take(MAX_OUTGOING_SESSIONS)
            .cloned()
            .collect();
        let pending = self
            .jobs
            .values()
            .filter(|job| job.switch.is_none())
            .filter_map(|job| job.request.as_ref());
        let connect_many = if multi_session {
            pending
                .clone()
                .filter(|request| {
                    !self.cancels.contains(&request.target)
                        || cancel_targets.contains(&request.target)
                })
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        let connect_to = if multi_session {
            None
        } else {
            pending.into_iter().next().cloned().map(|mut request| {
                // Older hubs interpret zero as a tiny budget rather than unlimited.
                if request.bitrate_kbps == 0 {
                    request.bitrate_kbps = 150_000;
                }
                request
            })
        };
        let route_switches = self
            .jobs
            .values()
            .filter_map(|job| {
                Some((
                    job.switch.as_ref()?.current_id.clone(),
                    job.request.clone()?,
                ))
            })
            .collect();
        let direct_checks = self
            .jobs
            .values()
            .filter_map(|job| {
                let check = job.check.as_ref()?;
                Some((check.id.clone(), check.result.lock().unwrap().clone()?))
            })
            .collect();
        SyncRequest {
            device_cards: None,
            usage: Vec::new(),
            codec_diagnostics: Vec::new(),
            diagnostic_logs: None,
            #[cfg(windows)]
            controlled: self.hosting.lock().unwrap().is_controlled(),
            #[cfg(target_os = "macos")]
            controlled: can_host && self.hosting.lock().unwrap().is_controlled(),
            #[cfg(not(any(windows, target_os = "macos")))]
            controlled: false,
            accepts_updates: cfg!(all(windows, target_arch = "x86_64")) && !self.local_profile.is_machine(),
            update_target: self.update_targets.front().cloned(),
            update_report: self.update_reports.front().cloned(),
            route_switches,
            direct_checks,
            can_rendezvous: self.direct_candidates && punch::enabled(),
            name: self.profile.name.clone(),
            can_host,
            allow_cross_account: cfg!(windows) && can_host && self.profile.allow_cross_account,
            version: rcremote::VERSION_STR.into(),
            protocol: rcremote::quic::VERSION,
            direct_addresses: if can_host {
                self.addresses.clone()
            } else {
                Vec::new()
            },
            region: self.profile.region.clone(),
            latency: self
                .relay_samples
                .iter()
                .map(|(id, sample)| (id.clone(), sample.rtt_ms))
                .collect(),
            reports: self
                .reports
                .iter()
                .take(MAX_SYNC_REPORTS)
                .cloned()
                .collect(),
            connect_to,
            cancel: !multi_session && !self.cancels.is_empty(),
            multi_session,
            connect_many,
            cancel_targets: if multi_session {
                cancel_targets
            } else {
                Vec::new()
            },
        }
    }

    fn sync(&mut self) {
        let now = Instant::now();
        let expired: Vec<_> = self
            .jobs
            .iter()
            .filter(|(_, job)| !job.active && now.duration_since(job.started) >= ROUTE_TIMEOUT)
            .map(|(target, _)| target.clone())
            .collect();
        for target in expired {
            let Some(job) = self.jobs.get(&target) else {
                continue;
            };
            if job.switch.is_none() {
                self.cancels.insert(target.clone());
            }
            self.failed(&target, tr!("连接超时", "Connection timed out").into());
        }
        if let Some(result) = self.probes.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.relay_samples = result;
            self.probes = None;
        }
        #[cfg(target_os = "macos")]
        self.refresh_mac_host();
        let mut request = self.sync_request();
        request.usage = crate::telemetry::take_usage(&request.reports);
        if self.codec_diagnostics_supported {
            let diagnostics = crate::telemetry::codec_snapshot();
            if diagnostics != self.sent_codec_diagnostics {
                request.codec_diagnostics = diagnostics;
            }
            if !crate::telemetry::opted_out() {
                request.diagnostic_logs = crate::telemetry::logs::batch(self.video_log_fields_supported);
            }
        }
        // Optional diagnostics must never displace routing reports.
        if request.diagnostic_logs.is_some()
            && serde_json::to_vec(&request).map_or(true, |v| v.len() > 16 * 1024)
        {
            request.diagnostic_logs = None;
        }
        if !request.codec_diagnostics.is_empty()
            && serde_json::to_vec(&request).map_or(true, |v| v.len() > 16 * 1024)
        {
            request.codec_diagnostics.clear();
        }
        if !request.usage.is_empty() && serde_json::to_vec(&request).map_or(true, |v| v.len() > 16 * 1024) {
            request.usage.clear();
        }
        if !self.local_profile.is_machine() {
            self.device_cards.prepare(&mut request, &self.state);
        }
        let response = self
            .request("/sync")
            .timeout(Duration::from_secs(4))
            .json(&request)
            .send();
        self.next_sync = Instant::now() + HEARTBEAT;
        if self.local_profile.is_leaving() {
            return;
        }
        let reply = match response {
            Ok(response) if response.status() == reqwest::StatusCode::UNAUTHORIZED => {
                if response.headers().get("x-rcr-device-removed").is_some_and(|v| v == "1") {
                    self.emit(Event::DeviceRemoved(self.profile.github_id));
                }
                self.state.status = self
                    .forget_login()
                    .err()
                    .unwrap_or_else(|| tr!("设备授权已到期或已被撤销", "Device authorization expired or was revoked").into());
                return;
            }
            Ok(response) if response.status().is_success() => response.json::<SyncReply>().ok(),
            _ => None,
        };
        if self.local_profile.is_leaving() {
            return;
        }
        crate::telemetry::policy(reply.as_ref().is_some_and(|r| r.telemetry_enabled));
        self.codec_diagnostics_supported =
            reply.as_ref().is_some_and(|r| r.supports_codec_diagnostics && r.telemetry_enabled);
        self.video_log_fields_supported = reply.as_ref().is_some_and(|r| r.supports_video_log_fields);
        if !self.codec_diagnostics_supported || crate::telemetry::opted_out() {
            self.sent_codec_diagnostics.clear();
        } else if reply.as_ref().is_some_and(|r| r.codec_diagnostics_saved) {
            self.sent_codec_diagnostics = std::mem::take(&mut request.codec_diagnostics);
        }
        if let Some(reply) = &reply {
            crate::telemetry::logs::policy(
                self.codec_diagnostics_supported && !crate::telemetry::opted_out(),
            );
            if let Some(received) = &reply.diagnostic_logs_received {
                crate::telemetry::logs::acknowledge(received);
            }
        }
        let Some(mut reply) = reply else {
            self.state.administrator = false;
            self.state.online = false;
            self.state.connection_failed = true;
            self.state.local_device_id = None;
            self.state.clear_device_update_state();
            let _ = self.output.send(Update::RelayNodes(None));
            let _ = self.output.send(Update::EgressLocation(None));
            self.state.status = service_unresponsive().into();
            if self.last_sync.is_none_or(|last| last.elapsed() >= LEASE) {
                self.set_offers(Vec::new());
                self.cancels.extend(
                    self.jobs
                        .values()
                        .filter(|j| j.switch.is_none())
                        .map(|j| j.target.clone()),
                );
                self.stop_all(tr!("组织服务失去连接", "Lost connection to the organization service"));
            }
            return;
        };
        if !self.state.online && self.jobs.is_empty() {
            self.state.status = tr!("已接入组织服务", "Connected to the organization service").into();
        }
        self.last_sync = Some(Instant::now());
        self.state.online = true;
        self.state.connection_failed = false;
        self.apply_device_update_reply(&request, &mut reply);
        if self.profile.account != reply.account
            || self.profile.github_id != reply.github_id && reply.github_id != 0
        {
            self.profile.account = reply.account;
            if reply.github_id != 0 {
                self.profile.github_id = reply.github_id;
            }
            let _ = self.local_profile.save(&self.profile);
            self.update_identity();
        }
        let _ = self
            .output
            .send(Update::RouteSupport(reply.supports_route_switch));
        if !reply.supports_route_switch {
            let candidates: Vec<_> = self
                .jobs
                .iter()
                .filter(|(_, job)| job.switch.is_some())
                .map(|(slot, _)| slot.clone())
                .collect();
            for slot in candidates {
                self.failed(&slot, tr!("当前组织服务版本不支持切换连接方式", "This organization service version cannot change connection methods").into());
            }
        }
        self.direct_candidates = reply.supports_direct_candidates && punch::enabled();
        self.state.service_version = reply.version;
        self.state.local_device_id = if request.can_host { reply.local_device_id } else { None };
        self.state.administrator = reply.administrator;
        self.state.devices = reply.devices;
        self.state.boot_devices = reply.boot_devices;
        self.device_cards.receive(request.device_cards.as_ref(), reply.device_cards, &mut self.state);
        self.state.relay_presets = reply.relay_presets;
        let _ = self.output.send(Update::EgressLocation(reply.egress_location));
        self.reports.drain(..request.reports.len());
        if request.can_host {
            self.set_offers(reply.offers);
        }
        self.sync_routes(
            request,
            reply.supports_multi_session,
            reply.outgoing,
            reply.outgoing_many,
        );
        self.sync_relays(reply.relays, reply.relay_loads);
        if !self.update_targets.is_empty() || !self.update_reports.is_empty() {
            self.next_sync = Instant::now();
        }
    }

    fn apply_device_update_reply(&mut self, request: &SyncRequest, reply: &mut SyncReply) {
        // Keep unsent messages queued until an authenticated sync returns a valid reply.
        if request.update_target.is_some() {
            self.update_targets.pop_front();
        }
        if request.update_report.is_some() {
            self.update_reports.pop_front();
        }
        self.state.controlled_devices = std::mem::take(&mut reply.controlled_devices);
        self.state.update_devices = std::mem::take(&mut reply.update_devices);
        self.state.update_status = std::mem::take(&mut reply.update_status);
        if request.accepts_updates && self.profile.token.is_some() {
            if let Some(id) = reply.update_request.take().filter(|id| !id.is_empty()) {
                if self.seen_update_requests.insert(id.clone()) {
                    self.emit(Event::RemoteUpdate(id));
                }
            }
        }
    }

    fn sync_routes(
        &mut self,
        request: SyncRequest,
        supports_multi_session: bool,
        outgoing: Option<Outgoing>,
        mut outgoing_many: BTreeMap<String, Outgoing>,
    ) {
        self.state.multi_session = supports_multi_session;
        if request.multi_session && !supports_multi_session {
            self.cancels.clear();
            self.keep_legacy_pending();
            self.next_sync = Instant::now();
        } else if request.multi_session {
            for target in &request.cancel_targets {
                self.cancels.remove(target);
            }
            for connect in request.connect_many {
                if let Some(job) = self.jobs.get_mut(&connect.target) {
                    job.request = None;
                }
            }
            for target in self.jobs.keys().cloned().collect::<Vec<_>>() {
                // A host can finish the old grant while our GUI's accept command
                // is queued behind this heartbeat. The local transport reports a
                // genuine old-route disconnect independently.
                if !outgoing_many.contains_key(&target)
                    && self
                        .jobs
                        .values()
                        .any(|j| j.target == target && j.switch.is_some())
                {
                    continue;
                }
                if self
                    .jobs
                    .get(&target)
                    .is_some_and(|job| job.request.is_none() || job.switch.is_some())
                {
                    self.handle_route(&target, outgoing_many.remove(&target));
                }
            }
        } else {
            self.cancels.clear();
            if let Some(target) = self.jobs.keys().next().cloned() {
                self.jobs.get_mut(&target).unwrap().request = None;
                self.handle_route(&target, outgoing);
            }
        }
        if !self.reports.is_empty() || !self.cancels.is_empty() {
            self.next_sync = Instant::now();
        }
    }

    fn keep_legacy_pending(&mut self) {
        let pending = self
            .jobs
            .iter()
            .filter(|(_, job)| job.request.is_some())
            .min_by_key(|(_, job)| job.started)
            .map(|(target, _)| target.clone());
        for target in self.jobs.keys().cloned().collect::<Vec<_>>() {
            if pending.as_ref() != Some(&target) {
                self.failed(&target, tr!("组织服务已切换至仅支持单会话的版本", "The organization service now supports a single session").into());
            }
        }
    }

    fn update_identity(&mut self) {
        self.state.account.clone_from(&self.profile.account);
        self.state
            .display_name
            .clone_from(&self.profile.display_name);
        self.state.github_id = self.profile.github_id;
    }

    fn handle_route(&mut self, target: &str, outgoing: Option<Outgoing>) {
        let candidate = (self.direct_candidates && matches!(&outgoing, Some(Outgoing::Ready { route }) if matches!(route.path, Path::Direct { .. })))
            .then(|| self.request("/direct-candidate"));
        let Some(job) = self.jobs.get_mut(target) else {
            return;
        };
        match outgoing {
            Some(Outgoing::Waiting) => {
                // Follow up while the host prepares the offer, for at most one heartbeat.
                let now = Instant::now();
                let until = *job.offer_poll_until.get_or_insert(now + HEARTBEAT);
                if now < until {
                    self.next_sync = self.next_sync.min((now + ROUTE_OFFER_POLL_INTERVAL).min(until));
                }
            }
            Some(Outgoing::CheckDirect { id, addresses }) => {
                job.offer_poll_until = None;
                if job.method == ConnectionMethod::Direct
                    && job.check.as_ref().is_none_or(|c| c.id != id)
                {
                    job.check = Some(DirectCheck::start(id, addresses, self.sender.clone()));
                }
            }
            Some(Outgoing::Ready { mut route }) if job.id.as_ref() != Some(&route.id) => {
                job.offer_poll_until = None;
                job.check = None;
                let error = if !job.method.allows(&route.path) {
                    Some(tr!("组织服务返回的线路与所选连接方式不符", "The organization service returned a different connection method"))
                } else if job
                    .relay_node
                    .as_deref()
                    .is_some_and(|node| route.path.node_id() != node)
                {
                    Some(tr!("组织服务返回的中继节点与所选节点不符", "The organization service returned a different relay"))
                } else {
                    None
                };
                if let Some(error) = error {
                    if job.switch.is_none() {
                        self.cancels.insert(target.into());
                    }
                    self.failed(target, error.into());
                    return;
                }
                match job.key.derive(route.peer_key, &route.id) {
                    Ok(token) => {
                        job.punch = candidate.map(|request| punch::Permit::new(&token, request));
                        job.id = Some(route.id.clone());
                        if matches!(route.path, Path::Direct { .. }) {
                            route.bitrate_kbps = 0;
                        }
                        let event = match job.switch.clone() {
                            Some(s) => Event::SwitchDial(job.target.clone(), s, route, token),
                            None => Event::Dial(target.into(), route, token),
                        };
                        self.emit(event);
                    }
                    Err(error) => {
                        if job.switch.is_none() {
                            self.cancels.insert(target.into());
                        }
                        self.failed(target, error.into());
                    }
                }
            }
            Some(Outgoing::Active { id })
                if job.id.as_ref() == Some(&id) && job.switch.is_none() =>
            {
                job.active = true
            }
            Some(Outgoing::Failed { message }) => self.failed(target, message),
            None => self.failed(target, tr!("组织连接已结束", "The organization connection ended").into()),
            _ => {}
        }
    }

    fn failed(&mut self, target: &str, message: String) {
        if let Some(job) = self.jobs.remove(target) {
            if let Some(s) = job.switch {
                self.emit(Event::SwitchFailed(job.target, s, message));
                self.next_sync = Instant::now();
                return;
            }
            self.jobs.retain(|_, candidate| candidate.target != target);
        }
        self.state.status = message.clone();
        self.emit(Event::Stop(target.into(), message));
    }

    fn stop_all(&mut self, message: &str) {
        for job in std::mem::take(&mut self.jobs)
            .into_values()
            .filter(|j| j.switch.is_none())
        {
            self.emit(Event::Stop(job.target, message.into()));
        }
    }

    fn set_offers(&mut self, offers: Vec<rcremote::hub::HostOffer>) {
        #[cfg(any(windows, target_os = "macos"))]
        {
            let candidate = self.direct_candidates.then(|| self.request("/direct-candidate"));
            let mut hosting = self.hosting.lock().unwrap();
            let offers = if self.local_profile.is_leaving() { Vec::new() } else { offers };
            hosting.reconcile(offers, &self.sender, candidate.as_ref());
            // Replacement grants arrive on the host's next sync.
            if hosting.has_active_offer() {
                self.next_sync = self.next_sync.min(Instant::now() + ACTIVE_HOST_POLL_INTERVAL);
            }
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        let _ = offers;
    }

    fn sync_relays(&mut self, relays: Vec<RelayNode>, loads: Option<BTreeMap<String, RelayLoad>>) {
        let nodes = loads.map(|mut loads| {
            relays
                .iter()
                .filter_map(|node| {
                    let load = loads.remove(&node.id)?;
                    let sample = self.relay_samples.get(&node.id).filter(|sample| {
                        load.online && sample.address == node.address
                            && sample.measured_at.elapsed() <= RELAY_SAMPLE_MAX_AGE
                    });
                    let latency = if !load.online {
                        RelayLatency::Unavailable
                    } else {
                        sample.map_or(RelayLatency::Unmeasured, |sample| {
                            sample.rtt_ms.map_or(RelayLatency::Unavailable, RelayLatency::Measured)
                        })
                    };
                    Some(RelayStatus {
                        node: node.clone(),
                        load,
                        latency,
                        measured_at: sample.map(|sample| sample.measured_at),
                    })
                })
                .collect()
        });
        let _ = self.output.send(Update::RelayNodes(nodes));
        self.start_probes(relays);
    }

    fn start_probes(&mut self, relays: Vec<RelayNode>) {
        if self.probes.is_some() || relays.is_empty() || Instant::now() < self.next_probe {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        self.probes = Some(receiver);
        self.next_probe = Instant::now() + PROBE_INTERVAL;
        std::thread::spawn(move || {
            use rcremote::quic::relay::{inspect, VERSION};
            use rcremote::relay::RelayInspection;
            use rcremote::transport::ConnectAttempt;
            let mut samples = BTreeMap::new();
            for chunk in relays.chunks(8) {
                std::thread::scope(|scope| {
                    let tasks: Vec<_> = chunk
                        .iter()
                        .map(|node| {
                            scope.spawn(move || {
                                let start = Instant::now();
                                let result = inspect(
                                    &node.address,
                                    None,
                                    Duration::from_millis(900),
                                    &ConnectAttempt::default(),
                                );
                                let measured_at = Instant::now();
                                let rtt_ms = matches!(
                                    result, Ok(RelayInspection::Detected { node, .. })
                                        if node.compatible_with(VERSION)
                                )
                                .then(|| measured_at.duration_since(start).as_millis() as u32);
                                (
                                    node.id.clone(),
                                    RelaySample {
                                        address: node.address.clone(),
                                        measured_at,
                                        rtt_ms,
                                    },
                                )
                            })
                        })
                        .collect();
                    for task in tasks {
                        if let Ok((id, sample)) = task.join() {
                            samples.insert(id, sample);
                        }
                    }
                });
            }
            let _ = sender.send(samples);
        });
    }
}

fn json<T: serde::de::DeserializeOwned>(request: RequestBuilder) -> Result<T, String> {
    let response = request
        .send()
        .map_err(|_| tr!("无法连接组织服务，请核对地址和 HTTPS 证书", "Could not reach the organization service. Check its address and HTTPS certificate."))?;
    response_json(response)
}

fn response_json<T: serde::de::DeserializeOwned>(
    response: reqwest::blocking::Response,
) -> Result<T, String> {
    if !response.status().is_success() {
        return Err(http_message(response.status()));
    }
    response
        .json()
        .map_err(|_| tr!("组织服务返回了无效响应，请核对客户端和服务端版本", "Invalid organization service response. Check the client and server versions.").into())
}

fn local_profile_error(error: String) -> String {
    tr!(format!("无法更新本机登录记录 / {error}"), format!("Could not update the local sign-in record / {error}"))
}

fn http_message(status: reqwest::StatusCode) -> String {
    match status.as_u16() {
        403 => tr!("组织服务拒绝授权。请确认接入码有效，且账号未被停用或限制接入。", "The organization denied authorization. Check that the join code is valid and the account is not suspended or restricted.").into(),
        429 => tr!("登录请求过多，请稍后重试", "Too many sign-in requests. Try again later.").into(),
        502 => tr!("组织服务暂时无法完成 GitHub 授权", "The organization service cannot complete GitHub authorization right now").into(),
        value => tr!(format!("组织服务请求失败 / HTTP {value}"), format!("Organization service request failed / HTTP {value}")),
    }
}

#[cfg(test)]
mod route_tests {
    use super::*;

    #[test]
    fn egress_location_is_optional_on_sync_reply() {
        let legacy = serde_json::json!({
            "account": "alice", "devices": [], "relays": [], "offers": [], "outgoing": null
        });
        let mut response: SyncReply = serde_json::from_value(legacy).unwrap();
        assert_eq!(response.account, "alice");
        assert_eq!(response.egress_location, None);
        let value = serde_json::to_value(&response).unwrap();
        assert!(value.get("egress_location").is_none());

        response.egress_location = EgressLocation::from_iso_codes("JP", Some("13"));
        let value = serde_json::to_value(&response).unwrap();
        assert_eq!(
            value["egress_location"],
            serde_json::json!({ "country": "JP", "region": "JP-13" })
        );
        let decoded: SyncReply = serde_json::from_value(value).unwrap();
        assert_eq!(
            decoded.egress_location.unwrap().relay_region_hint(),
            "JP-13"
        );
    }

    fn fixture() -> (Worker, Receiver<Update>) {
        let (out, rx) = mpsc::channel();
        let profile = Profile::default();
        let mut state = State::new(&profile, String::new());
        state.online = true;
        state.multi_session = true;
        let mut worker = Worker::new(
            Client::new(),
            profile,
            state,
            out,
            Default::default(),
            mpsc::channel().0,
            Arc::default(),
        );
        worker.start_job(
            "pc".into(),
            20_000,
            ConnectionMethod::Auto,
            false,
            None,
            JobPurpose::Open,
        );
        assert_eq!(worker.state.status, "正在连接设备");
        let old = worker.jobs.get_mut("pc").unwrap();
        old.request = None;
        old.active = true;
        old.id = Some("old".into());
        worker.command(Command::Report {
            target: "pc".into(),
            route_id: Some("old".into()),
            phase: Phase::Active,
        });
        (worker, rx)
    }

    fn offer(id: &str, path: Path) -> Outgoing {
        Outgoing::Ready {
            route: Dial {
                id: id.into(),
                path,
                peer_key: SessionKey::new().public_key(),
                bitrate_kbps: 30_000,
            },
        }
    }

    fn relay_offer(id: &str, node: &str) -> Outgoing {
        offer(
            id,
            Path::Relay {
                relay: RelayNode {
                    id: node.into(),
                    address: "127.0.0.1:9000".into(),
                    region: String::new(),
                    country: String::new(),
                    city: String::new(),
                    display: Default::default(),
                },
                room: "room".into(),
            },
        )
    }

    #[test]
    fn changing_policy_on_an_active_route_keeps_its_grant_and_ignores_stale_ids() {
        let (mut worker, _) = fixture();
        for (route_id, method) in [("old", ConnectionMethod::Relay), ("stale", ConnectionMethod::Direct)] {
            worker.command(Command::SetRouteMethod {
                target: "pc".into(), route_id: route_id.into(), method,
                relay_node: Some("east".into()),
            });
            assert_eq!(worker.jobs.len(), 1);
            assert_eq!(worker.jobs["pc"].method, ConnectionMethod::Relay);
            assert_eq!(worker.jobs["pc"].relay_node.as_deref(), Some("east"));
            assert_eq!(worker.jobs["pc"].id.as_deref(), Some("old"));
            let heartbeat = worker.sync_request();
            assert!(heartbeat.connect_many.is_empty() && heartbeat.route_switches.is_empty());
        }
    }

    #[test]
    fn reconnect_uses_selected_method_without_publishing_an_initial_connection() {
        let (mut worker, _) = fixture();
        let mut agent = Agent::isolated();
        let (tx, rx) = mpsc::channel();
        agent.commands = tx;
        for (method, prefer_relay, relay_only) in [
            (ConnectionMethod::Relay, false, true),
            (ConnectionMethod::Direct, true, false),
            (ConnectionMethod::Auto, true, true),
            (ConnectionMethod::Auto, false, false),
        ] {
            worker.jobs.remove("pc");
            agent.reconnect_via("pc", 30_000, method, prefer_relay, None);
            worker.command(rx.try_recv().unwrap());
            worker.publish();
            let request = worker.sync_request();
            let [route] = request.connect_many.as_slice() else { panic!("expected one reconnect") };
            assert_eq!(route.connection_method, method);
            assert_eq!(route.relay_only, relay_only);
            assert!(route.relay_node.is_none());
            assert_eq!(route.bitrate_kbps, 30_000);
            assert!(request.route_switches.is_empty());
            assert!(!worker.state.connecting);
            assert_eq!(worker.state.status, "已接入组织服务");
        }
    }

    #[test]
    fn pinned_reconnect_rejects_legacy_hub_that_ignores_the_node() {
        let (mut worker, updates) = fixture();
        worker.jobs.remove("pc");
        worker.state.multi_session = false;
        let mut agent = Agent::isolated();
        let (tx, rx) = mpsc::channel();
        agent.commands = tx;

        agent.reconnect_via("pc", 30_000, ConnectionMethod::Relay, false, Some("manual".into()));
        worker.command(rx.try_recv().unwrap());
        let request = worker.sync_request();
        let connect = request.connect_to.as_ref().unwrap();
        assert_eq!(connect.connection_method, ConnectionMethod::Relay);
        assert!(connect.relay_only);
        assert_eq!(connect.relay_node.as_deref(), Some("manual"));

        let legacy: SyncReply = serde_json::from_value(serde_json::json!({
            "account": "u",
            "devices": [],
            "relays": [],
            "offers": [],
            "outgoing": relay_offer("wrong", "automatic"),
        }))
        .unwrap();
        assert!(legacy.relay_loads.is_none());
        worker.sync_routes(
            request,
            legacy.supports_multi_session,
            legacy.outgoing,
            legacy.outgoing_many,
        );
        assert!(
            matches!(updates.try_recv(), Ok(Update::Event(Event::Stop(target, reason)))
                if target == "pc" && reason.contains("中继节点"))
        );
        assert!(worker.sync_request().cancel);
    }

    #[test]
    fn pinned_switch_accepts_only_the_selected_relay_and_keeps_the_original_on_failure() {
        let (mut worker, updates) = fixture();
        let mut agent = Agent::isolated();
        let (tx, rx) = mpsc::channel();
        agent.commands = tx;
        let slot = switch_slot("old");

        for (generation, node) in [(1, "automatic"), (2, "manual")] {
            let current = Switch {
                current_id: "old".into(),
                generation,
            };
            agent.switch_route_via(
                current.clone(),
                "pc",
                20_000,
                ConnectionMethod::Relay,
                Some("manual".into()),
            );
            worker.command(rx.try_recv().unwrap());
            let request = worker.sync_request();
            assert_eq!(
                request.route_switches["old"].relay_node.as_deref(),
                Some("manual")
            );
            worker.sync_routes(
                request,
                true,
                None,
                BTreeMap::from([(slot.clone(), relay_offer("candidate", node))]),
            );
            let event = updates.try_recv().unwrap();
            if node == "manual" {
                assert!(
                    matches!(event, Update::Event(Event::SwitchDial(target, switch, route, _))
                        if target == "pc" && switch == current && route.path.node_id() == "manual")
                );
            } else {
                assert!(
                    matches!(event, Update::Event(Event::SwitchFailed(target, switch, reason))
                        if target == "pc" && switch == current && reason.contains("中继节点"))
                );
                assert!(worker.sync_request().route_switches.is_empty());
            }
            assert_eq!(worker.jobs["pc"].id.as_deref(), Some("old"));
            assert!(worker.jobs["pc"].active);
            assert!(worker.sync_request().cancel_targets.is_empty());
        }
    }

    #[test]
    fn cancelled_and_failed_candidates_leave_original_active_and_ignore_stale_events() {
        let (mut w, rx) = fixture();
        let first = Switch {
            current_id: "old".into(),
            generation: 1,
        };
        let slot = switch_slot(&first.current_id);
        let start = |w: &mut Worker, s: &Switch| {
            w.start_job(
                "pc".into(),
                20_000,
                ConnectionMethod::Relay,
                true,
                None,
                JobPurpose::Switch(s.clone()),
            )
        };
        start(&mut w, &first);
        w.publish();
        assert!(matches!(rx.try_recv(), Ok(Update::State(state)) if !state.connecting && state.status == "已接入组织服务"));
        let req = w.sync_request();
        assert!(req.connect_many.is_empty() && req.cancel_targets.is_empty());
        assert_eq!(
            req.route_switches["old"].connection_method,
            ConnectionMethod::Relay
        );
        let legacy: SyncReply = serde_json::from_str(
            r#"{"account":"u","devices":[],"relays":[],"offers":[],"outgoing":null}"#,
        )
        .unwrap();
        assert!(!legacy.supports_route_switch);
        w.command(Command::CancelSwitch(first.clone()));
        assert!(w.sync_request().route_switches.is_empty());
        let second = Switch {
            generation: 2,
            ..first.clone()
        };
        start(&mut w, &second);
        w.command(Command::CancelSwitch(first.clone()));
        w.command(Command::AcceptSwitch(first, "stale".into()));
        assert_eq!(w.jobs[&slot].switch, Some(second.clone()));
        w.handle_route(
            &slot,
            Some(offer("wrong", Path::Direct { addresses: vec![] })),
        );
        assert!(
            matches!(rx.try_recv(), Ok(Update::Event(Event::SwitchFailed(_, s, reason))) if s == second && reason.contains("不符"))
        );
        assert_eq!(w.jobs.len(), 1);
        assert!(w.jobs["pc"].active);
        assert_eq!(w.jobs["pc"].id.as_deref(), Some("old"));
        assert!(w.sync_request().cancel_targets.is_empty());
        assert_eq!(w.state.status, "已接入组织服务");
    }

    #[test]
    fn authenticated_handover_promotes_only_the_matching_dial_and_commits_before_withdrawal() {
        let (mut w, rx) = fixture();
        let s = Switch {
            current_id: "old".into(),
            generation: 1,
        };
        let slot = switch_slot(&s.current_id);
        w.start_job(
            "pc".into(),
            20_000,
            ConnectionMethod::Direct,
            false,
            None,
            JobPurpose::Switch(s.clone()),
        );
        let req = w.sync_request();
        // A heartbeat may see the old transport finish just before the GUI's accept command arrives.
        w.sync_routes(
            req,
            true,
            None,
            BTreeMap::from([(
                slot.clone(),
                offer("new", Path::Direct { addresses: vec![] }),
            )]),
        );
        assert!(
            matches!(rx.try_recv(), Ok(Update::Event(Event::SwitchDial(target, version, d, _)))
            if target == "pc" && version == s && d.id == "new" && d.bitrate_kbps == 0)
        );
        w.command(Command::AcceptSwitch(s.clone(), "wrong".into()));
        assert!(w.jobs.contains_key(&slot));
        w.reports = vec![
            Report {
                offer_id: "unrelated".into(),
                phase: Phase::Ready,
                public_key: None
            };
            MAX_SYNC_REPORTS
        ];
        w.command(Command::AcceptSwitch(s, "new".into()));
        let req = w.sync_request();
        assert!(req.route_switches.is_empty() && req.connect_many.is_empty() && !req.cancel);
        assert!(req
            .reports
            .iter()
            .any(|r| r.offer_id == "new" && r.phase == Phase::Active));
        assert_eq!(w.jobs["pc"].id.as_deref(), Some("new"));
        assert_eq!(w.jobs["pc"].method, ConnectionMethod::Direct);
        assert_eq!(w.state.status, "已接入组织服务");
        w.command(Command::Report {
            target: "pc".into(),
            route_id: Some("old".into()),
            phase: Phase::Finished,
        });
        assert!(w.jobs["pc"].active);
    }

    #[test]
    fn direct_check_probes_a_quic_peer_and_reports_only_reachable_candidates() {
        use rcremote::{net::Conn, quic::Listener, transport::TransportKind};
        let listener = Listener::bind("127.0.0.1:0").unwrap();
        let std::net::SocketAddr::V4(address) = listener.local_addr().unwrap() else {
            unreachable!()
        };
        let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let std::net::SocketAddr::V4(unreachable) = silent.local_addr().unwrap() else {
            unreachable!()
        };
        let (mut w, _) = fixture();
        let s = Switch {
            current_id: "old".into(),
            generation: 3,
        };
        let slot = switch_slot(&s.current_id);
        w.start_job(
            "pc".into(),
            0,
            ConnectionMethod::Direct,
            false,
            None,
            JobPurpose::Switch(s),
        );
        w.handle_route(
            &slot,
            Some(Outgoing::CheckDirect {
                id: "probe".into(),
                addresses: vec![address, unreachable],
            }),
        );
        let (transport, _) = listener
            .accept(Duration::from_secs(5))
            .unwrap()
            .establish(TransportKind::Direct)
            .unwrap();
        let mut conn = Conn::new(Box::new(transport)).unwrap();
        assert!(rcremote::session::authenticate_host(
            &mut conn,
            &std::sync::Mutex::new("test".into()),
            true
        )
        .unwrap()
        .is_none());
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if let Some(result) = w.sync_request().direct_checks.get("probe") {
                assert_eq!(result, &[address]);
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
