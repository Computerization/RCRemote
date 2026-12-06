#[cfg(windows)]
mod host;
pub(crate) mod profile;
#[cfg(test)]
mod tests;

#[cfg(windows)]
pub use host::DirectGrants;
#[cfg(windows)]
#[derive(Default)]
pub struct PlatformHost {
    pub grants: std::sync::Arc<DirectGrants>,
    pub controllers: std::sync::Arc<crate::server::ActiveControllers>,
}
#[cfg(not(windows))]
pub type PlatformHost = ();

use profile::{normalize_url, Profile};
use rcremote::hub::{
    ConnectRequest, Device, Dial, LoginChallenge, LoginPoll, LoginReply, Outgoing, Path, Phase,
    RelayNode, RelayPresets, Report, SessionKey, SyncReply, SyncRequest, API,
    MAX_OUTGOING_SESSIONS, MAX_SYNC_REPORTS,
};
use reqwest::blocking::{Client, RequestBuilder};
use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddrV4;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

const HEARTBEAT: Duration = Duration::from_secs(2);
const LEASE: Duration = Duration::from_secs(15);
const ROUTE_TIMEOUT: Duration = Duration::from_secs(48);
const PROBE_INTERVAL: Duration = Duration::from_secs(25);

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
    pub signed_in: bool,
    pub account: String,
    pub display_name: String,
    pub github_id: u64,
    pub service_version: String,
    pub online: bool,
    pub busy: bool,
    pub connecting: bool,
    pub challenge: Option<LoginChallenge>,
    pub devices: Vec<Device>,
    pub relay_presets: Option<RelayPresets>,
    pub multi_session: bool,
    pub status: String,
}

impl State {
    fn new(profile: &Profile, status: String) -> Self {
        Self {
            settings: profile.into(),
            signed_in: profile.token.is_some(),
            account: profile.account.clone(),
            display_name: profile.display_name.clone(),
            github_id: profile.github_id,
            service_version: String::new(),
            online: false,
            busy: false,
            connecting: false,
            challenge: None,
            devices: Vec::new(),
            relay_presets: None,
            multi_session: false,
            status,
        }
    }
}

enum Command {
    Apply(Settings),
    Login(Option<(String, Option<String>)>),
    CancelLogin,
    Logout,
    Connect {
        target: String,
        kbps: u32,
        relay_only: bool,
    },
    Cancel(String),
    Report {
        target: String,
        route_id: Option<String>,
        phase: Phase,
    },
    #[cfg(windows)]
    Addresses(Vec<SocketAddrV4>),
    #[cfg(windows)]
    HostReport(Report),
    Shutdown,
}

pub(crate) enum Event {
    Dial(String, Dial, String),
    Stop(String, String),
    LogoutFinished(bool),
}

enum Update {
    State(Box<State>),
    Event(Event),
}

pub(crate) struct Agent {
    pub state: State,
    commands: Sender<Command>,
    updates: Receiver<Update>,
    #[cfg(windows)]
    addresses: Vec<SocketAddrV4>,
}

impl Agent {
    pub fn new(platform_host: PlatformHost) -> Self {
        let (tx, rx) = mpsc::channel();
        let (out, updates) = mpsc::channel();
        let (profile, status) = match Profile::load() {
            Ok(profile) => {
                let status = if profile.token.is_some() {
                    "正在连接组织服务"
                } else {
                    ""
                };
                (profile, status.into())
            }
            Err(error) => (
                Profile::default(),
                format!("无法读取组织接入配置 / {error}"),
            ),
        };
        let mut state = State::new(&profile, status.clone());
        let sender = tx.clone();
        match Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(12))
            .build()
        {
            Ok(http) => {
                std::thread::spawn(move || {
                    let state = State::new(&profile, status);
                    Worker {
                        http,
                        profile,
                        output: out,
                        state,
                        #[cfg(windows)]
                        hosting: host::Hosting::new(platform_host),
                        #[cfg(windows)]
                        sender,
                        addresses: Vec::new(),
                        login_at: None,
                        next_sync: Instant::now(),
                        last_sync: None,
                        next_probe: Instant::now(),
                        probes: None,
                        latency: BTreeMap::new(),
                        reports: Vec::new(),
                        jobs: BTreeMap::new(),
                        cancels: BTreeSet::new(),
                    }
                    .run(rx);
                });
            }
            Err(_) => state.status = "无法初始化组织服务的 HTTPS 客户端".into(),
        }
        #[cfg(not(windows))]
        let _ = (platform_host, sender);
        Self {
            commands: tx,
            updates,
            state,
            #[cfg(windows)]
            addresses: Vec::new(),
        }
    }

    pub fn poll(&mut self) -> Vec<Event> {
        let mut events = Vec::new();
        while let Ok(update) = self.updates.try_recv() {
            match update {
                Update::State(state) => self.state = *state,
                Update::Event(event) => events.push(event),
            }
        }
        events
    }

    pub fn apply(&mut self, settings: Settings) {
        self.state.busy = true;
        self.send(Command::Apply(settings));
    }

    pub fn login(&mut self, code: &str) {
        let code = if code.trim().is_empty() {
            None
        } else {
            match rcremote::hub::parse_join_code(code) {
                Ok(code) => Some(code),
                Err(error) => {
                    self.state.status = error;
                    return;
                }
            }
        };
        self.state.busy = true;
        self.state.status = "正在连接组织服务".into();
        self.send(Command::Login(code));
    }

    pub fn cancel_login(&mut self) {
        self.send(Command::CancelLogin);
    }

    pub fn logout(&mut self) {
        self.state.busy = true;
        self.send(Command::Logout);
    }

    pub fn connect(&mut self, target: String, kbps: u32, relay_only: bool) {
        self.state.connecting = true;
        self.state.status = "正在连接设备".into();
        self.send(Command::Connect {
            target,
            kbps,
            relay_only,
        });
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
        self.send(Command::Shutdown);
    }
}

struct Job {
    request: Option<ConnectRequest>,
    key: SessionKey,
    id: Option<String>,
    started: Instant,
    active: bool,
}

struct Worker {
    http: Client,
    profile: Profile,
    output: Sender<Update>,
    state: State,
    #[cfg(windows)]
    hosting: host::Hosting,
    #[cfg(windows)]
    sender: Sender<Command>,
    addresses: Vec<SocketAddrV4>,
    login_at: Option<(Instant, Instant)>,
    next_sync: Instant,
    last_sync: Option<Instant>,
    next_probe: Instant,
    probes: Option<Receiver<BTreeMap<String, Option<u32>>>>,
    latency: BTreeMap<String, Option<u32>>,
    reports: Vec<Report>,
    jobs: BTreeMap<String, Job>,
    cancels: BTreeSet<String>,
}

impl Worker {
    fn run(mut self, commands: Receiver<Command>) {
        self.publish();
        loop {
            let now = Instant::now();
            if self.login_at.is_some_and(|(next, _)| now >= next) {
                self.poll_login();
                self.publish();
            }
            if self.profile.token.is_some() && now >= self.next_sync {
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
                Ok(Command::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Ok(command) => {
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
            Command::Apply(settings) => {
                self.state.status = match self.apply(settings) {
                    Ok(()) => "组织接入设置已保存".into(),
                    Err(error) => error,
                };
            }
            Command::Login(code) => {
                if let Err(error) = self.begin_login(code) {
                    self.state.status = error;
                }
            }
            Command::CancelLogin => {
                self.login_at = None;
                self.state.challenge = None;
                self.state.status = "已取消登录".into();
            }
            Command::Logout => {
                let result = self.logout();
                let success = result.is_ok();
                self.state.status = match result {
                    Ok(()) => "已退出组织服务".into(),
                    Err(error) => error,
                };
                self.emit(Event::LogoutFinished(success));
            }
            Command::Connect {
                target,
                kbps,
                relay_only,
            } => {
                if self.jobs.contains_key(&target) {
                    return;
                }
                if !self.state.online {
                    self.failed(&target, "组织服务尚未连接".into());
                    return;
                }
                if !self.state.multi_session && !self.jobs.is_empty() {
                    self.failed(&target, "当前组织服务版本仅支持一个远程会话".into());
                    return;
                }
                if self.jobs.len() >= MAX_OUTGOING_SESSIONS {
                    self.failed(&target, "远程会话数已达到上限".into());
                    return;
                }
                let key = SessionKey::new();
                self.jobs.insert(
                    target.clone(),
                    Job {
                        request: Some(ConnectRequest {
                            target,
                            public_key: key.public_key(),
                            bitrate_kbps: kbps,
                            relay_only,
                        }),
                        key,
                        id: None,
                        started: Instant::now(),
                        active: false,
                    },
                );
                self.state.status = "正在连接设备".into();
                self.next_sync = Instant::now();
            }
            Command::Cancel(target) => {
                if self.jobs.remove(&target).is_some() {
                    self.cancels.insert(target);
                    self.state.status = "已取消连接".into();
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
                    self.state.status = "已接入组织服务".into();
                }
                if phase == Phase::Finished {
                    if job.id.is_none() {
                        self.cancels.insert(target.clone());
                    }
                    self.jobs.remove(&target);
                    self.state.status = "已断开远程会话".into();
                }
                self.next_sync = Instant::now();
            }
            #[cfg(windows)]
            Command::Addresses(addresses) => {
                self.addresses = addresses;
                self.next_sync = Instant::now();
            }
            #[cfg(windows)]
            Command::HostReport(report) => {
                if matches!(report.phase, Phase::Finished | Phase::Failed) {
                    self.hosting.finish(&report.offer_id);
                }
                self.reports.push(report);
                self.next_sync = Instant::now();
            }
            Command::Shutdown => unreachable!(),
        }
    }

    fn publish(&mut self) {
        self.state.settings = Settings::from(&self.profile);
        self.state.signed_in = self.profile.token.is_some();
        self.state.connecting = self.jobs.values().any(|job| !job.active);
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
            return Err("更换组织服务前请先退出当前账号".into());
        }
        let host = cfg!(windows) && settings.can_host && self.profile.token.is_some();
        let profile = Profile {
            url,
            name: settings.name.trim().chars().take(64).collect(),
            region: settings.region.trim().chars().take(32).collect(),
            can_host: host,
            allow_cross_account: host && settings.allow_cross_account,
            ..self.profile.clone()
        };
        profile
            .save()
            .map_err(|error| format!("无法保存组织设置 / {error}"))?;
        self.profile = profile;
        if !host {
            self.set_offers(Vec::new());
        }
        self.next_sync = Instant::now();
        Ok(())
    }

    fn begin_login(&mut self, code: Option<(String, Option<String>)>) -> Result<(), String> {
        if self.login_at.is_some() {
            return Ok(());
        }
        if self.profile.token.is_some() {
            return Err("切换组织服务前请先退出当前账号".into());
        }
        let (url, join_secret) =
            code.unwrap_or_else(|| (self.profile.url.clone(), self.profile.join_secret.clone()));
        if url.is_empty() {
            return Err("请输入管理员提供的组织接入码".into());
        }
        let mut request = self.http.post(format!("{url}{API}/login"));
        if let Some(key) = &join_secret {
            request = request.header(rcremote::hub::JOIN_HEADER, key);
        }
        let response = request
            .send()
            .map_err(|_| "无法连接组织服务，请核对组织接入码")?;
        if response.status() == reqwest::StatusCode::FORBIDDEN {
            return Err("组织接入码已失效或不匹配，请向管理员获取新码".into());
        }
        let challenge: LoginChallenge = response_json(response)?;
        if challenge.verification_uri != "https://github.com/login/device" {
            return Err("组织服务返回了无效的 GitHub 登录地址".into());
        }
        let now = Instant::now();
        self.login_at = Some((
            now + Duration::from_secs(challenge.interval.clamp(5, 120)),
            now + Duration::from_secs(challenge.expires_in.min(900)),
        ));
        self.state.challenge = Some(challenge);
        self.state.status = "等待 GitHub 授权".into();
        self.profile.url = url;
        self.profile.join_secret = join_secret;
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
            Ok(LoginReply::Authorized {
                token,
                account,
                display_name,
                github_id,
            }) if rcremote::relay::valid_secret(&token) => {
                self.profile.token = Some(token);
                self.profile.can_host = cfg!(windows);
                self.profile.account = account;
                self.profile.display_name = display_name;
                self.profile.github_id = github_id;
                match self.profile.save() {
                    Ok(()) => {
                        self.update_identity();
                        self.state.status = "已登录，正在同步设备".into();
                        self.next_sync = Instant::now();
                    }
                    Err(error) => {
                        let _ = self.request("/logout").send();
                        self.profile.token = None;
                        self.state.status = format!("无法保存登录凭据 / {error}");
                    }
                }
            }
            Ok(_) => self.state.status = "登录已失效，请重新登录".into(),
            Err(error) => self.state.status = error,
        }
        self.login_at = None;
        self.state.challenge = None;
    }

    fn logout(&mut self) -> Result<(), String> {
        if self.profile.token.is_some() {
            let response = self
                .request("/logout")
                .timeout(Duration::from_secs(4))
                .send()
                .map_err(|_| "无法连接组织服务")?;
            if !response.status().is_success()
                && response.status() != reqwest::StatusCode::UNAUTHORIZED
            {
                return Err(http_message(response.status()));
            }
        }
        self.forget_login()
    }

    fn forget_login(&mut self) -> Result<(), String> {
        self.profile.token = None;
        self.profile.can_host = false;
        self.profile.allow_cross_account = false;
        self.profile.account.clear();
        self.profile.display_name.clear();
        self.profile.github_id = 0;
        self.update_identity();
        self.state.service_version.clear();
        self.state.devices.clear();
        self.state.online = false;
        self.state.relay_presets = None;
        self.state.multi_session = false;
        self.reports.clear();
        self.latency.clear();
        self.probes = None;
        self.next_probe = Instant::now();
        self.cancels.clear();
        self.set_offers(Vec::new());
        self.stop_all("组织登录已结束");
        self.profile
            .save()
            .map_err(|error| format!("无法更新本机登录记录 / {error}"))
    }

    fn sync_request(&self) -> SyncRequest {
        let can_host = cfg!(windows) && self.profile.can_host;
        let multi_session = self.state.multi_session;
        let cancel_targets: Vec<_> = self
            .cancels
            .iter()
            .take(MAX_OUTGOING_SESSIONS)
            .cloned()
            .collect();
        let pending = self.jobs.values().filter_map(|job| job.request.as_ref());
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
        SyncRequest {
            name: self.profile.name.clone(),
            can_host,
            allow_cross_account: can_host && self.profile.allow_cross_account,
            version: rcremote::VERSION_STR.into(),
            protocol: rcremote::quic::VERSION,
            direct_addresses: if can_host {
                self.addresses.clone()
            } else {
                Vec::new()
            },
            region: self.profile.region.clone(),
            latency: self.latency.clone(),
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
            self.failed(&target, "连接超时".into());
            self.cancels.insert(target);
        }
        if let Some(result) = self.probes.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.latency = result;
            self.probes = None;
        }
        let request = self.sync_request();
        let response = self
            .request("/sync")
            .timeout(Duration::from_secs(4))
            .json(&request)
            .send();
        self.next_sync = Instant::now() + HEARTBEAT;
        let reply = match response {
            Ok(response) if response.status() == reqwest::StatusCode::UNAUTHORIZED => {
                self.state.status = self
                    .forget_login()
                    .err()
                    .unwrap_or_else(|| "设备授权已到期或已被撤销".into());
                return;
            }
            Ok(response) if response.status().is_success() => response.json::<SyncReply>().ok(),
            _ => None,
        };
        let Some(reply) = reply else {
            self.state.online = false;
            self.state.devices.clear();
            self.state.status = "组织服务暂不可达，正在重试".into();
            if self.last_sync.is_none_or(|last| last.elapsed() >= LEASE) {
                self.set_offers(Vec::new());
                self.cancels.extend(self.jobs.keys().cloned());
                self.stop_all("组织服务失去连接");
            }
            return;
        };
        if !self.state.online && self.jobs.is_empty() {
            self.state.status = "已接入组织服务".into();
        }
        self.last_sync = Some(Instant::now());
        self.state.online = true;
        if self.profile.account != reply.account
            || self.profile.github_id != reply.github_id && reply.github_id != 0
        {
            self.profile.account = reply.account;
            if reply.github_id != 0 {
                self.profile.github_id = reply.github_id;
            }
            let _ = self.profile.save();
            self.update_identity();
        }
        self.state.service_version = reply.version;
        self.state.devices = reply.devices;
        self.state.relay_presets = reply.relay_presets;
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
        self.start_probes(reply.relays);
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
                if self.jobs[&target].request.is_none() {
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
                self.failed(&target, "组织服务已切换至仅支持单会话的版本".into());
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
        let Some(job) = self.jobs.get_mut(target) else {
            return;
        };
        match outgoing {
            Some(Outgoing::Waiting) => {}
            Some(Outgoing::Ready { mut route }) if job.id.as_ref() != Some(&route.id) => {
                match job.key.derive(route.peer_key, &route.id) {
                    Ok(token) => {
                        job.id = Some(route.id.clone());
                        if matches!(route.path, Path::Direct { .. }) {
                            route.bitrate_kbps = 0;
                        }
                        self.emit(Event::Dial(target.into(), route, token));
                    }
                    Err(error) => {
                        self.failed(target, error.into());
                        self.cancels.insert(target.into());
                    }
                }
            }
            Some(Outgoing::Active { id }) if job.id.as_ref() == Some(&id) => job.active = true,
            Some(Outgoing::Failed { message }) => self.failed(target, message),
            None => self.failed(target, "组织连接已结束".into()),
            _ => {}
        }
    }

    fn failed(&mut self, target: &str, message: String) {
        self.jobs.remove(target);
        self.state.status = message.clone();
        self.emit(Event::Stop(target.into(), message));
    }

    fn stop_all(&mut self, message: &str) {
        for target in std::mem::take(&mut self.jobs).into_keys() {
            self.emit(Event::Stop(target, message.into()));
        }
    }

    fn set_offers(&mut self, offers: Vec<rcremote::hub::HostOffer>) {
        #[cfg(windows)]
        self.hosting.reconcile(offers, &self.sender);
        #[cfg(not(windows))]
        let _ = offers;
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
                                let elapsed =
                                    matches!(result, Ok(RelayInspection::Detected { node, .. })
                            if node.compatible_with(VERSION))
                                    .then(|| start.elapsed().as_millis() as u32);
                                (node.id.clone(), elapsed)
                            })
                        })
                        .collect();
                    for task in tasks {
                        if let Ok((id, latency)) = task.join() {
                            samples.insert(id, latency);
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
        .map_err(|_| "无法连接组织服务，请核对地址和 HTTPS 证书")?;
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
        .map_err(|_| "组织服务返回了无效响应，请核对客户端和服务端版本".into())
}

fn http_message(status: reqwest::StatusCode) -> String {
    match status.as_u16() {
        403 => "此 GitHub 账号没有组织接入权限".into(),
        429 => "登录请求过多，请稍后重试".into(),
        502 => "组织服务暂时无法完成 GitHub 授权".into(),
        value => format!("组织服务请求失败 / HTTP {value}"),
    }
}
