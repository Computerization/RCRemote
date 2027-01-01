use crate::boot_presence::Registrations;
use crate::relay_probes::{self, ProbeHistory, ProbeState, ProbeStatus, ProbeTime};
use crate::store::{token_hash, unix_time, Identity, Store, TokenRotation};
use rcremote::hub::{
    decode_desktop_preview, switch_slot, BootDevice, ConnectRequest, ConnectionMethod,
    DesktopPreview, DesktopPreviewReport, Device, DeviceCardRequest, DeviceCards, Dial, HostOffer,
    Outgoing, Path, Phase, RelayLoad, RelayNode, Report, SyncReply, SyncRequest,
    MAX_OUTGOING_SESSIONS, MAX_SYNC_REPORTS,
};
use rcremote::quic::relay::ManagedProbe;
use rcremote::relay::{random_secret, reserve_room, ManagedHealth};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::SocketAddrV4;
use std::time::{Duration, Instant};

mod accounts;
mod direct_candidate;
mod device_updates;
pub(crate) use direct_candidate::exchange_direct_candidate;
mod usage;
mod admin;
mod policy;
mod policy_override;
mod relay_overrides;
mod relay_removals;
pub(crate) use accounts::AccountPatchError;
pub(crate) use admin::AdminSession;
use admin::ADMIN_DISCONNECT_MESSAGE;
pub use policy::RelayPolicy;
pub(crate) use policy::AdminPolicy;
pub(crate) use policy_override::{PolicyPatch, PolicyPatchError};
pub(crate) use relay_overrides::{RelayPatch, RelayPatchError};
pub(crate) use relay_removals::{RemovalAction, RemovalError};
use relay_removals::RelayRemovals;

#[cfg(test)]
mod tests;

const OFFLINE_AFTER: Duration = Duration::from_secs(16);
const DESKTOP_PREVIEW_TTL: Duration = Duration::from_secs(25);
const BOOT_OFFLINE_AFTER: Duration = Duration::from_secs(65);
const ACTIVITY_SAVE_INTERVAL_SECONDS: u64 = 15;
const OFFER_TIMEOUT: Duration = Duration::from_secs(10);
const DIAL_TIMEOUT: Duration = Duration::from_secs(18);
const ROTATION_NOTICE_TIMEOUT: Duration = Duration::from_secs(60);
const ROTATED_MESSAGE: &str = "设备凭据已轮换，请重新连接";
const EPOCH_MISSING_MESSAGE: &str = "目标设备已启用凭据保护，请升级主控后重新连接";
const EPOCH_MISMATCH_MESSAGE: &str = "目标设备凭据已变化，请刷新设备列表并重新连接";

#[derive(Clone, Deserialize)]
pub struct NodeConfig {
    #[serde(flatten)]
    pub public: RelayNode,
    pub key_file: std::path::PathBuf,
    #[serde(default)]
    pub probe_address: Option<String>,
    pub capacity: usize,
    pub ingress_mbps: u32,
    pub egress_mbps: u32,
    #[serde(default)]
    pub priority: u16,
    #[serde(default = "enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub allow_updates: bool,
}

pub fn enabled() -> bool {
    true
}

#[derive(Deserialize)]
pub struct AccessRule {
    pub controller: u64,
    pub host_owner: u64,
    pub controller_device: Option<String>,
    pub host_device: Option<String>,
}

pub struct Node {
    pub config: NodeConfig,
    pub root_key: String,
    pub health: Option<ManagedHealth>,
}

impl Node {
    pub(crate) fn credential_fingerprint(&self) -> [u8; 32] {
        crate::store::relay_revocation(&self.config.public.id, &self.root_key)
    }
}

struct Session {
    owner: u64,
    controlled: bool,
    accepts_updates: bool,
    requested_update: Option<String>,
    device: Device,
    preview: Option<(DesktopPreview, Option<String>, Instant)>,
    updated: Instant,
    seen_at: u64,
    saved_seen_at: u64,
    region: String,
    latency: BTreeMap<String, Option<u32>>,
    allow_cross_account: bool,
    direct_addresses: Vec<SocketAddrV4>,
}

struct BootLease {
    device: Identity,
    updated: Instant,
    seen_at: u64,
}

impl BootLease {
    fn live(&self, now: Instant, unix_now: u64) -> bool {
        now.saturating_duration_since(self.updated) < BOOT_OFFLINE_AFTER
            && unix_now < self.device.expires_at
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Offering,
    Ready,
    Dialing,
    Active,
    Retiring,
}

struct Link {
    sampled: [Option<Instant>; 2],
    direct_candidates: [Option<SocketAddrV4>; 2],
    // A handover temporarily owns a second offer for the same device pair.
    // Only the controller can promote it after end-to-end authentication.
    slot: String,
    admin_id: String,
    active_since: Option<Instant>,
    direct_checked: bool,
    controller: String,
    host: String,
    offer: HostOffer,
    state: State,
    deadline: Instant,
    tried: Vec<String>,
    request: ConnectRequest,
    host_key: Option<[u8; 32]>,
    reserved_kbps: u32,
}

impl Link {
    fn outgoing(&mut self) -> Option<Outgoing> {
        match self.state {
            State::Retiring => None,
            State::Offering => Some(Outgoing::Waiting),
            State::Ready | State::Dialing => {
                if self.request.connection_method == ConnectionMethod::Direct
                    && !self.direct_checked
                {
                    if let Path::Direct { addresses } = &self.offer.path {
                        return Some(Outgoing::CheckDirect {
                            id: self.offer.id.clone(),
                            addresses: addresses.clone(),
                        });
                    }
                }
                self.state = State::Dialing;
                self.host_key.map(|peer_key| Outgoing::Ready {
                    route: Dial {
                        id: self.offer.id.clone(),
                        path: self.offer.path.clone(),
                        bitrate_kbps: self.offer.bitrate_kbps,
                        peer_key,
                    },
                })
            }
            State::Active => Some(Outgoing::Active {
                id: self.offer.id.clone(),
            }),
        }
    }
}

struct Notice {
    request_key: RequestKey,
    message: String,
    expires: Instant,
}

impl Notice {
    fn outgoing(&self) -> Outgoing {
        Outgoing::Failed {
            message: self.message.clone(),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct RequestKey {
    public_key: [u8; 32],
    target: [u8; 32],
    bitrate_kbps: u32,
    method: ConnectionMethod,
    relay_node: Option<[u8; 32]>,
    target_epoch: Option<[u8; 32]>,
}

impl From<&ConnectRequest> for RequestKey {
    fn from(request: &ConnectRequest) -> Self {
        // Keep failure notices bounded. The hub can change relay_only on retry.
        Self {
            public_key: request.public_key,
            target: token_hash(&request.target),
            bitrate_kbps: request.bitrate_kbps,
            method: request.connection_method,
            relay_node: request.relay_node.as_deref().map(token_hash),
            target_epoch: request.target_epoch.as_deref().map(token_hash),
        }
    }
}

struct RotationNotice {
    key: RequestKey,
    expires: Instant,
}

fn rotated_outgoing() -> Outgoing {
    Outgoing::Failed {
        message: ROTATED_MESSAGE.into(),
    }
}

#[derive(Serialize)]
pub struct NodeStatus<'a> {
    #[serde(flatten)]
    relay: &'a RelayNode,
    enabled: bool,
    allow_updates: bool,
    healthy: bool,
    version: Option<&'a str>,
    ingress_mbps: u32,
    egress_mbps: u32,
    capacity: usize,
    node_capacity: Option<usize>,
    priority: u16,
    #[serde(flatten)]
    admission: RelayAdmission,
    node_active: Option<usize>,
    node_waiting: Option<usize>,
    removal_ready: bool,
    removal_state: Option<crate::store::RemovalState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    removal_detail: Option<&'a str>,
    probe: ProbeStatus<'a>,
}

#[derive(Serialize)]
struct RelayAdmission {
    #[serde(flatten)]
    load: RelayLoad,
    bandwidth_kbps: u64,
    admission_limit_kbps: u64,
    effective_room_capacity: usize,
    occupied_rooms: usize,
    reserved_sessions: usize,
    reserved_kbps: u64,
    #[serde(skip)]
    blocker: Option<RelayRejection>,
}

impl RelayAdmission {
    fn available_kbps(&self, replaced_kbps: u32) -> u64 {
        let other_reservations = self.reserved_kbps.saturating_sub(u64::from(replaced_kbps));
        self.admission_limit_kbps.saturating_sub(other_reservations)
    }
}

#[derive(Clone, Copy)]
enum RelayRejection {
    UnknownNode,
    AlreadyTried,
    Disabled,
    Removing,
    Offline,
    RoomsFull { occupied: usize, capacity: usize },
    Bitrate(policy::GrantFailure),
    ProbeFailed(&'static str),
}

impl RelayRejection {
    fn message(self, requested: Option<u32>) -> String {
        match self {
            Self::UnknownNode => "Hub 的中继目录中找不到选定的中继节点".into(),
            Self::AlreadyTried => "选定的中继节点已尝试连接但未能建立会话".into(),
            Self::Disabled => "选定的中继节点已停用".into(),
            Self::Removing => "选定的中继节点正在移除，无法分配新会话".into(),
            Self::Offline => "选定的中继节点在 Hub 中离线（暂无有效的健康探测结果）".into(),
            Self::RoomsFull { occupied, capacity } => {
                format!("选定的中继节点会话数已满（已占用 {occupied}，容量 {capacity}）")
            }
            Self::ProbeFailed(endpoints) => {
                format!("选定的中继节点未通过{endpoints}最近上报的可达性探测，请待探测刷新后重试")
            }
            Self::Bitrate(policy::GrantFailure::BelowMinimum {
                desired_kbps,
                min_kbps,
            }) => {
                let label = if requested.is_some() {
                    "请求码率"
                } else {
                    "不限档的目标码率"
                };
                format!(
                    "选定的中继节点接入失败，{label} {} 低于会话下限 {}",
                    mbps(desired_kbps),
                    mbps(min_kbps),
                )
            }
            Self::Bitrate(policy::GrantFailure::RoomBitrateLimit {
                requested_kbps,
                max_kbps,
            }) => format!(
                "选定的中继节点接入失败，请求码率 {} 超出单个中继会话的协议上限 {}",
                mbps(requested_kbps),
                mbps(max_kbps),
            ),
            Self::Bitrate(policy::GrantFailure::InsufficientBandwidth {
                required_kbps,
                available_kbps,
                available_media_kbps,
            }) => {
                let demand = requested.map_or_else(
                    || "请求不限码率".into(),
                    |rate| format!("请求码率 {}", mbps(rate)),
                );
                format!(
                    "选定的中继节点带宽不足（{demand}，计入余量至少需预留 {}，当前可预留 {}，最高可用码率 {}）",
                    mbps(required_kbps),
                    mbps(available_kbps),
                    mbps(available_media_kbps),
                )
            }
        }
    }
}

fn mbps(kbps: impl Into<u64>) -> String {
    let rate = format!("{:.3}", kbps.into() as f64 / 1_000.0);
    format!("{} Mbps", rate.trim_end_matches('0').trim_end_matches('.'))
}

pub struct Directory {
    pub nodes: Vec<Node>,
    pub store: Store,
    sessions: HashMap<String, Session>,
    pub(crate) boot_registrations: Registrations,
    boot_leases: HashMap<String, BootLease>,
    device_updates: HashMap<String, device_updates::DeviceUpdate>,
    links: Vec<Link>,
    notices: HashMap<String, BTreeMap<String, Notice>>,
    // Terminal notices are temporary; the persisted target epoch enforces isolation.
    rotation_notices: HashMap<String, BTreeMap<String, Vec<RotationNotice>>>,
    admin_disconnects: HashMap<String, HashMap<String, Instant>>,
    rules: Vec<AccessRule>,
    same_account: bool,
    max_session_kbps: u32,
    relay_policy: RelayPolicy,
    removals: RelayRemovals,
    relay_probes: HashMap<String, ProbeHistory>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RotateStatus {
    Success,
    Unauthorized,
    Invalid,
}

#[derive(Serialize)]
pub struct AdminDevice {
    id: String,
    account: String,
    login: String,
    name: String,
    expires_at: u64,
    online: bool,
    boot_only: bool,
    version: Option<String>,
    protocol: Option<u16>,
    can_host: Option<bool>,
}

impl Directory {
    pub fn new(
        store: Store,
        nodes: Vec<Node>,
        rules: Vec<AccessRule>,
        same_account: bool,
        max_session_kbps: u32,
        relay_policy: RelayPolicy,
    ) -> Self {
        Self {
            store,
            nodes,
            rules,
            same_account,
            max_session_kbps,
            relay_policy,
            removals: RelayRemovals::default(),
            relay_probes: HashMap::new(),
            sessions: HashMap::new(),
            boot_registrations: Registrations::default(),
            boot_leases: HashMap::new(),
            device_updates: HashMap::new(),
            links: Vec::new(),
            notices: HashMap::new(),
            rotation_notices: HashMap::new(),
            admin_disconnects: HashMap::new(),
        }
    }

    fn permitted(&self, from: &Session, to: &Session) -> bool {
        if from.owner == to.owner {
            return self.same_account;
        }
        to.allow_cross_account
            && self.rules.iter().any(|rule| {
                rule.controller == from.owner
                    && rule.host_owner == to.owner
                    && rule
                        .controller_device
                        .as_ref()
                        .is_none_or(|id| id == &from.device.id)
                    && rule
                        .host_device
                        .as_ref()
                        .is_none_or(|id| id == &to.device.id)
            })
    }

    pub fn authorize(&mut self, account: u64, login: &str) -> rusqlite::Result<Option<String>> {
        let token = random_secret();
        let enrolled = self.store.enroll(&random_secret(), account, login, &token)?;
        Ok(enrolled.then_some(token))
    }

    pub(crate) fn boot_heartbeat(
        &mut self,
        token: &str,
        now: Instant,
        allow: impl FnOnce(u64) -> bool,
    ) -> rusqlite::Result<bool> {
        let Some(id) = self.boot_registrations.device(token) else {
            return Ok(false);
        };
        let Some(device) = self.store.boot_device(id)?.filter(|device| allow(device.account))
        else {
            self.boot_leases.remove(id);
            return Ok(false);
        };
        self.boot_leases.insert(
            device.id.clone(),
            BootLease {
                device,
                updated: now,
                seen_at: unix_time(),
            },
        );
        Ok(true)
    }

    fn boot_devices(&self, from: &str, account: u64, now: Instant) -> Vec<BootDevice> {
        if !self.same_account {
            return Vec::new();
        }
        let unix_now = unix_time();
        let mut devices: Vec<_> = self
            .boot_leases
            .values()
            .filter(|lease| {
                let device = &lease.device;
                // Cross-account hosting requires consent from a live desktop sync.
                device.account == account
                    && device.id != from
                    && !self.sessions.contains_key(&device.id)
                    && lease.live(now, unix_now)
            })
            .map(|lease| BootDevice {
                id: lease.device.id.clone(),
                name: lease.device.name.clone(),
            })
            .collect();
        devices.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
        devices
    }

    pub(crate) fn forced_signout(&self, token: &str) -> rusqlite::Result<bool> {
        self.store.forced_signout(&token_hash(token))
    }

    /// Both lookup and removal run under the directory lock. Never use a name,
    /// cross-account control permission or the caller's claimed owner as proof.
    pub(crate) fn manage_device(
        &mut self, token: &str, selection: &rcremote::hub::DeviceSelection, remove: bool,
        allow: impl FnOnce(u64) -> bool, now: Instant,
    ) -> rusqlite::Result<Option<rcremote::hub::DeviceDetails>> {
        let Some(user) = self.store.user(&token_hash(token))? else { return Ok(None) };
        if !self.same_account || !allow(user.account) || user.id == selection.id {
            return Ok(None);
        }
        let Some(mut details) = self.store.owned_device(user.account, &selection.id)? else { return Ok(None) };
        details.online = self.sessions.contains_key(&selection.id) || self.boot_leases.contains_key(&selection.id);
        if let Some(session) = self.sessions.get(&selection.id) {
            details.version.clone_from(&session.device.version);
            details.can_host = Some(session.device.can_host);
            details.protocol = Some(session.device.protocol);
        }
        if remove {
            if details.online != selection.online || !self.revoke_device(&selection.id, now, &format!("owner:{}", user.account))? {
                return Ok(None);
            }
            self.rotation_notices.remove(&selection.id);
        }
        Ok(Some(details))
    }

    pub fn logout(&mut self, token: &str) -> rusqlite::Result<()> {
        if let Some(user) = self.store.logout_identity(&token_hash(token))? {
            self.store.revoke(&user.id, "device_logged_out")?;
            self.sessions.remove(&user.id);
            self.forget_device_updates(&user.id);
            self.boot_leases.remove(&user.id);
            self.rotation_notices.remove(&user.id);
            self.tick(Instant::now());
        }
        Ok(())
    }

    pub(crate) fn rotate_token(
        &mut self,
        current: &str,
        replacement: &str,
        allow: impl FnOnce(u64) -> bool,
    ) -> rusqlite::Result<RotateStatus> {
        // Entropy depends on how the caller generates the token; only its format is observable.
        if !rcremote::relay::valid_secret(replacement) {
            return Ok(RotateStatus::Invalid);
        }
        match self
            .store
            .rotate_token(&token_hash(current), &token_hash(replacement), allow)?
        {
            TokenRotation::Unauthorized => Ok(RotateStatus::Unauthorized),
            TokenRotation::Conflict => Ok(RotateStatus::Invalid),
            TokenRotation::Unchanged => Ok(RotateStatus::Success),
            TokenRotation::Rotated(id) => {
                self.sessions.remove(&id);
                self.forget_device_updates(&id);
                self.notices.remove(&id);
                self.rotation_notices.remove(&id);
                let mut terminated = Vec::new();
                while let Some(index) = self
                    .links
                    .iter()
                    .position(|link| link.controller == id || link.host == id)
                {
                    let link = self.remove_link(index, "connection_token_rotated");
                    if link.host == id && link.controller != id {
                        terminated.push((
                            link.controller,
                            link.slot,
                            RequestKey::from(&link.request),
                        ));
                    }
                }
                let target = token_hash(&id);
                self.notices.retain(|controller, notices| {
                    notices.retain(|slot, notice| {
                        if notice.request_key.target == target {
                            terminated.push((
                                controller.clone(),
                                slot.clone(),
                                notice.request_key.clone(),
                            ));
                            false
                        } else {
                            true
                        }
                    });
                    !notices.is_empty()
                });
                let expires = Instant::now() + ROTATION_NOTICE_TIMEOUT;
                for (controller, slot, key) in terminated {
                    let keys = self
                        .rotation_notices
                        .entry(controller)
                        .or_default()
                        .entry(slot)
                        .or_default();
                    if !keys.iter().any(|notice| notice.key == key) {
                        keys.push(RotationNotice { key, expires });
                    }
                }
                Ok(RotateStatus::Success)
            }
        }
    }

    pub fn sync(
        &mut self,
        token: &str,
        request: SyncRequest,
        now: Instant,
        allow: impl FnOnce(u64) -> bool,
    ) -> rusqlite::Result<Option<SyncReply>> {
        let Some(user) = self
            .store
            .user(&token_hash(token))?
            .filter(|user| allow(user.account))
        else {
            return Ok(None);
        };
        let id = user.id;
        let name: String = request
            .name
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(64)
            .collect();
        let name = if name.is_empty() {
            "RCRemote".into()
        } else {
            name
        };
        if name != user.name {
            self.store.rename(&id, &name);
        }
        let seen_at = unix_time();
        let can_host = request.can_host && request.protocol == rcremote::quic::VERSION;
        let saved_seen_at = match self.sessions.get(&id) {
            Some(session)
                if seen_at.saturating_sub(session.saved_seen_at) < ACTIVITY_SAVE_INTERVAL_SECONDS =>
            {
                session.saved_seen_at
            }
            _ => {
                self.store.record_device_activity(&id, seen_at);
                if self.same_account {
                    if let Err(error) = self.store.save_inventory(&id, &request, can_host) {
                        eprintln!("Device inventory unavailable: {error}");
                    }
                }
                seen_at
            }
        };
        let mut preview = self.sessions.get_mut(&id)
            .filter(|session| now.saturating_duration_since(session.updated) < OFFLINE_AFTER)
            .and_then(|session| session.preview.take());
        let report = request.device_cards.as_ref().and_then(|cards| cards.wallpaper.as_ref());
        if !can_host || !self.same_account || request.device_cards.is_none() {
            preview = None;
        } else {
            match report {
                Some(DesktopPreviewReport::Clear) => preview = None,
                Some(DesktopPreviewReport::Image(jpeg)) if decode_desktop_preview(jpeg).is_some() => {
                    let hd = request.device_cards.as_ref().and_then(|c| c.hd_wallpaper.as_ref())
                        .filter(|data| rcremote::hub::decode_hd_preview(data).is_some());
                    if let Some((old, cached, updated)) = preview.as_mut().filter(|(old, _, _)| old.jpeg == *jpeg) {
                        if hd.is_some() && cached.as_ref() != hd {
                            *cached = hd.cloned();
                            old.revision = random_secret();
                        }
                        *updated = now;
                    } else {
                        preview = Some((DesktopPreview {
                            revision: random_secret(), jpeg: jpeg.clone(), wallpaper: true,
                        }, hd.cloned(), now));
                    }
                }
                Some(DesktopPreviewReport::Image(_)) => preview = None,
                None => {}
            }
        }
        // Remove requests whose owner or target went offline before refreshing this lease.
        self.prune_device_updates(now);
        let requested_update = request
            .update_target
            .filter(|target| target != &id && rcremote::relay::valid_secret(target));
        let previous_update = self
            .sessions
            .get(&id)
            .and_then(|session| session.requested_update.clone());
        let fresh_update = requested_update
            .as_deref()
            .filter(|target| previous_update.as_deref() != Some(*target));
        self.sessions.insert(
            id.clone(),
            Session {
                owner: user.account,
                controlled: request.controlled,
                accepts_updates: request.accepts_updates,
                requested_update: previous_update,
                device: Device {
                    id: id.clone(),
                    host_epoch: user.host_epoch,
                    name,
                    can_host,
                    account: user.login.clone(),
                    version: request
                        .version
                        .chars()
                        .filter(|c| !c.is_control())
                        .take(32)
                        .collect(),
                    protocol: request.protocol,
                },
                preview,
                updated: now,
                seen_at,
                saved_seen_at,
                region: request.region.trim().chars().take(32).collect(),
                latency: request
                    .latency
                    .into_iter()
                    .filter(|(id, sample)| {
                        self.nodes.iter().any(|node| &node.config.public.id == id)
                            && sample.is_none_or(|ms| ms <= 5_000)
                    })
                    .collect(),
                allow_cross_account: request.allow_cross_account,
                direct_addresses: request
                    .direct_addresses
                    .into_iter()
                    .filter(valid_direct)
                    .take(4)
                    .collect(),
            },
        );

        self.tick(now);
        let updates =
            self.sync_device_updates(&id, fresh_update, request.update_report.as_ref(), now)?;
        self.sessions.get_mut(&id).unwrap().requested_update = requested_update;
        // Attribute the final window before processing cancellations and route retirement.
        let telemetry_enabled = self.store.telemetry_enabled().unwrap_or(false);
        let mut codec_diagnostics_saved = false;
        let mut diagnostic_logs_received = None;
        if telemetry_enabled {
            for sample in request.usage.iter().take(4) {
                self.accept_usage(&id, sample, now);
            }
            if !request.codec_diagnostics.is_empty() {
                let version = &self.sessions[&id].device.version;
                match self.store.record_codec_diagnostics(&id, version, &request.codec_diagnostics) {
                    Ok(()) => codec_diagnostics_saved = true,
                    Err(error) => { crate::database_error(error); }
                }
            }
            if let Some(batch) = request.diagnostic_logs.as_ref() {
                let version = &self.sessions[&id].device.version;
                match self.store.record_diagnostic_logs(&id, version, batch) {
                    Ok(true) => diagnostic_logs_received = Some(batch.id.clone()),
                    Ok(false) => {}
                    Err(error) => { crate::database_error(error); }
                }
            }
        }
        let mut terminated_slots = HashMap::new();
        if request.multi_session {
            for target in request.cancel_targets.iter().take(MAX_OUTGOING_SESSIONS) {
                let replacement = request
                    .connect_many
                    .iter()
                    .take(MAX_OUTGOING_SESSIONS)
                    .find(|connect| &connect.target == target);
                if replacement
                    .is_some_and(|connect| self.request_rejection(&id, connect).is_some())
                {
                    continue;
                }
                if replacement
                    .is_none_or(|connect| !self.has_request(&id, &connect.target, connect))
                {
                    self.cancel_target(&id, target);
                }
            }
        } else if request.cancel {
            while let Some(i) = self.links.iter().position(|link| link.controller == id) {
                self.remove_link(i, "connection_cancelled");
            }
            self.notices.remove(&id);
        }
        for report in request.reports.iter().take(MAX_SYNC_REPORTS) {
            self.report(&id, report, now);
        }
        for (offer, reachable) in request.direct_checks.iter().take(MAX_OUTGOING_SESSIONS * 2) {
            self.confirm_direct(&id, offer, reachable, request.can_rendezvous, now);
        }
        if request.multi_session {
            self.reconcile_switches(&id, &request.route_switches, now, &mut terminated_slots);
            for connect in request.connect_many.into_iter().take(MAX_OUTGOING_SESSIONS) {
                if let Some(message) = self.request_rejection(&id, &connect) {
                    terminated_slots.insert(connect.target.clone(), message);
                    continue;
                }
                if self.has_request(&id, &connect.target, &connect) {
                    continue;
                }
                self.cancel_target(&id, &connect.target);
                self.allocate(&id, connect.target.clone(), connect, Vec::new(), now);
            }
        } else if let Some(connect) = request.connect_to {
            if let Some(message) = self.request_rejection(&id, &connect) {
                terminated_slots.insert(connect.target.clone(), message);
            } else if !self.links.iter().any(|link| link.controller == id) {
                self.notices.remove(&id);
                self.allocate(&id, connect.target.clone(), connect, Vec::new(), now);
            }
        }

        let from = &self.sessions[&id];
        let mut devices: Vec<_> = self
            .sessions
            .values()
            .filter(|session| session.device.id != id && self.permitted(from, session))
            .map(|session| session.device.clone())
            .collect();
        devices.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
        let controlled_devices = self.controlled_devices(&devices);
        let offers = self
            .links
            .iter()
            .filter(|link| link.host == id)
            .map(|link| link.offer.clone())
            .collect();
        let mut outgoing_many = BTreeMap::new();
        let mut links = self
            .links
            .iter_mut()
            .filter(|link| link.controller == id && link.state != State::Retiring);
        let notices = self.notices.get(&id).into_iter().flatten();
        let rotation_notices = self.rotation_notices.get(&id).into_iter().flatten();
        let outgoing = if request.multi_session {
            outgoing_many
                .extend(notices.map(|(target, notice)| (target.clone(), notice.outgoing())));
            for (slot, _) in rotation_notices {
                outgoing_many
                    .entry(slot.clone())
                    .or_insert_with(rotated_outgoing);
            }
            for link in links {
                if let Some(outgoing) = link.outgoing() {
                    outgoing_many.insert(link.slot.clone(), outgoing);
                }
            }
            for (slot, message) in &terminated_slots {
                outgoing_many.insert(
                    slot.clone(),
                    Outgoing::Failed {
                        message: (*message).into(),
                    },
                );
            }
            None
        } else if !terminated_slots.is_empty() {
            Some(Outgoing::Failed {
                message: (*terminated_slots.values().next().unwrap()).into(),
            })
        } else {
            links
                .next()
                .and_then(Link::outgoing)
                .or_else(|| {
                    notices
                        .max_by_key(|(_, notice)| notice.expires)
                        .map(|(_, notice)| notice.outgoing())
                })
                .or_else(|| rotation_notices.into_iter().next().map(|_| rotated_outgoing()))
        };
        let boot_devices = self.boot_devices(&id, user.account, now);
        let device_cards = request.device_cards
            .as_ref()
            .map(|request| self.device_cards(from, &devices, &boot_devices, request, now))
            .transpose()?;
        let (relays, relay_loads) = self
            .nodes
            .iter()
            .filter(|node| node.config.enabled)
            .map(|node| {
                let relay = &node.config.public;
                (
                    relay.clone(),
                    (relay.id.clone(), self.relay_admission(node).load),
                )
            })
            .unzip();
        Ok(Some(SyncReply {
            device_cards,
            local_device_id: can_host.then_some(id),
            administrator: false,
            controlled_devices,
            update_devices: updates.devices,
            update_status: updates.status,
            update_request: updates.request,
            telemetry_enabled,
            supports_codec_diagnostics: true,
            supports_video_log_fields: true,
            codec_diagnostics_saved,
            diagnostic_logs_received,
            account: user.login,
            github_id: user.account,
            version: rcremote::VERSION_STR.into(),
            devices,
            boot_devices,
            relays,
            offers,
            outgoing,
            supports_multi_session: true,
            supports_route_switch: true,
            supports_host_epoch: true,
            supports_direct_candidates: false, // Set by the HTTP layer only for verified public peers.
            outgoing_many,
            relay_loads: Some(relay_loads),
            relay_presets: Some(
                self.relay_policy
                    .presets(user.account, self.max_session_kbps),
            ),
            egress_location: None,
        }))
    }

    fn device_cards(
        &self,
        from: &Session,
        online: &[Device],
        boot: &[BootDevice],
        request: &DeviceCardRequest,
        now: Instant,
    ) -> rusqlite::Result<DeviceCards> {
        if !self.same_account {
            return Ok(DeviceCards::default());
        }
        let mut offline_devices = self.store.seen_account_devices(from.owner, &from.device.id)?;
        offline_devices.retain(|device| {
            !self.sessions.contains_key(&device.id) && !boot.iter().any(|lease| lease.id == device.id)
        });
        let mut cards = DeviceCards { offline_devices, supports_hd: true, supports_wallpaper: true, ..Default::default() };
        for device in online {
            let session = &self.sessions[&device.id];
            if session.owner != from.owner {
                continue;
            }
            let Some((preview, hd, _)) = session.preview.as_ref().filter(|(_, _, at)| {
                now.saturating_duration_since(*at) < DESKTOP_PREVIEW_TTL
            }) else { continue };
            cards.preview_devices.push(device.id.clone());
            let mut item = preview.clone();
            if let Some(hd) = hd.as_ref().filter(|_| request.wants_hd) {
                item.revision.push_str("-hd");
                if request.known_previews.get(&device.id) == Some(&item.revision) { continue; }
                item.jpeg.clone_from(hd);
            }
            if cards.previews.len() < 3 && request.known_previews.get(&device.id) != Some(&item.revision) {
                cards.previews.insert(device.id.clone(), item);
            }
        }
        Ok(cards)
    }

    fn confirm_direct(
        &mut self,
        controller: &str,
        id: &str,
        reachable: &[SocketAddrV4],
        can_rendezvous: bool,
        now: Instant,
    ) {
        let Some(i) = self.links.iter().position(|l| {
            l.controller == controller
                && l.offer.id == id
                && l.state == State::Ready
                && l.request.connection_method == ConnectionMethod::Direct
                && !l.direct_checked
        }) else {
            return;
        };
        let link = &self.links[i];
        let allow_nat_attempt = reachable.is_empty()
            // An empty route does not grant access or disclose any endpoint.
            // Both sides still have to pass the authenticated candidate checks.
            && (can_rendezvous || link.direct_candidates[1].is_some())
            && self.authorized_pair(&link.controller, &link.host).is_some_and(|(controller, host)| {
                direct_candidate::supports_nat_attempt(&controller.device.version)
                    && direct_candidate::supports_nat_attempt(&host.device.version)
            });
        let link = &mut self.links[i];
        if let Path::Direct { addresses } = &mut link.offer.path {
            addresses.retain(|a| reachable.iter().take(4).any(|r| r == a));
            if addresses.is_empty() && !allow_nat_attempt {
                self.fail_link(i, now);
            } else {
                link.direct_checked = true;
                link.deadline = now + DIAL_TIMEOUT;
            }
        }
    }

    fn reconcile_switches(
        &mut self,
        controller: &str,
        desired: &BTreeMap<String, ConnectRequest>,
        now: Instant,
        terminated_slots: &mut HashMap<String, &'static str>,
    ) {
        let wanted: BTreeMap<_, _> = desired
            .iter()
            .take(MAX_OUTGOING_SESSIONS)
            .filter(|(id, _)| rcremote::relay::valid_secret(id))
            .map(|(id, req)| (switch_slot(id), (id, req, RequestKey::from(req))))
            .collect();
        let rejected: HashMap<_, _> = wanted
            .iter()
            .filter_map(|(slot, (_, req, _))| {
                self.request_rejection(controller, req)
                    .map(|message| (slot.clone(), message))
            })
            .collect();
        self.links.retain(|link| {
            link.controller != controller
                || link.slot == link.host
                || rejected.contains_key(&link.slot)
                || wanted
                    .get(&link.slot)
                    .is_some_and(|(_, _, key)| *key == RequestKey::from(&link.request))
        });
        if let Some(notices) = self.notices.get_mut(controller) {
            notices.retain(|slot, notice| {
                !slot.starts_with("switch:")
                    || rejected.contains_key(slot)
                    || wanted
                        .get(slot)
                        .is_some_and(|(_, _, key)| *key == notice.request_key)
            });
        }
        for (slot, (id, req, _)) in wanted {
            if let Some(message) = rejected.get(&slot) {
                terminated_slots.insert(slot, *message);
                continue;
            }
            if self.has_request(controller, &slot, req) {
                continue;
            }
            if self.switch_original(controller, &req.target, id).is_some() {
                self.allocate(controller, slot, req.clone(), Vec::new(), now);
            } else {
                self.notice(controller, &slot, req, "原连接已结束，请重新连接设备", now);
            }
        }
    }

    fn report(&mut self, id: &str, report: &Report, now: Instant) {
        let Some(index) = self.links.iter().position(|link| {
            (link.host == id || link.controller == id) && link.offer.id == report.offer_id
        }) else {
            return;
        };
        let link = &mut self.links[index];
        if link.state == State::Retiring {
            if matches!(report.phase, Phase::Finished | Phase::Failed) {
                self.remove_link(index, "connection_finished");
            }
            return;
        }
        if report.phase == Phase::Active
            && link.controller == id
            && link.slot != link.host
            && matches!(link.state, State::Dialing | State::Active)
        {
            let old_slot = std::mem::replace(&mut link.slot, link.host.clone());
            link.state = State::Active;
            link.direct_candidates = [None; 2];
            let started = *link.active_since.get_or_insert(now);
            if let Some(i) = self.links.iter().position(|previous| {
                previous.controller == id && switch_slot(&previous.offer.id) == old_slot
            }) {
                self.links[index].active_since = Some(self.links[i].active_since.unwrap_or(started));
                // Let the controller flush key releases, the lock flag, and its
                // graceful disconnect before the host revokes the old grant.
                self.links[i].state = State::Retiring;
                self.links[i].direct_candidates = [None; 2];
                self.links[i].deadline = now + OFFER_TIMEOUT;
                self.store.audit(
                    "connection_route_replaced",
                    id,
                    &self.links[i].host,
                    self.links[i].offer.path.node_id(),
                );
            }
            return;
        }
        match report.phase {
            Phase::Ready
                if link.host == id
                    && link.state == State::Offering
                    && report.public_key.is_some() =>
            {
                link.host_key = report.public_key;
                link.state = State::Ready;
                link.deadline = now + DIAL_TIMEOUT;
            }
            Phase::Active if link.host == id && link.state == State::Dialing => {
                link.state = State::Active;
                link.direct_candidates = [None; 2];
                link.active_since = Some(now);
                self.store.audit(
                    "connection_started",
                    &link.controller,
                    &link.host,
                    link.offer.path.node_id(),
                );
            }
            Phase::Failed
                if link.state != State::Active
                    || link.slot != link.host
                    || link.controller == id =>
            {
                self.fail_link(index, now);
            }
            Phase::Finished if link.slot != link.host => {
                let link = self.remove_link(index, "connection_candidate_finished");
                self.notice(
                    &link.controller,
                    &link.slot,
                    &link.request,
                    "候选线路已断开",
                    now,
                );
            }
            Phase::Finished => {
                self.remove_link(index, "connection_finished");
            }
            _ => {}
        }
    }

    pub fn refresh_authorizations(&mut self, now: Instant, allow: impl Fn(u64) -> bool) {
        let ids: Vec<_> = self
            .sessions
            .keys()
            .chain(self.boot_leases.keys())
            .chain(self.device_updates.keys())
            .collect();
        let ids = serde_json::to_string(&ids).expect("device IDs serialize as strings");
        match self.store.active_devices(&ids) {
            Ok(devices) => {
                let allowed: HashSet<_> = devices
                    .into_iter()
                    .filter(|(_, account)| allow(*account))
                    .map(|(id, _)| id)
                    .collect();
                self.retain_authorized_device_updates(&allowed);
                self.sessions.retain(|id, _| allowed.contains(id));
                self.boot_leases.retain(|id, _| allowed.contains(id));
            }
            Err(error) => {
                eprintln!("无法读取设备授权 / {error}");
            }
        }
        self.tick(now);
    }

    pub fn tick(&mut self, now: Instant) {
        let store = &self.store;
        self.sessions.retain(|id, session| {
            if now.saturating_duration_since(session.updated) < OFFLINE_AFTER {
                return true;
            }
            if session.seen_at > session.saved_seen_at {
                store.record_device_activity(id, session.seen_at);
            }
            false
        });
        self.prune_device_updates(now);
        let unix_now = unix_time();
        self.boot_leases
            .retain(|_, lease| lease.live(now, unix_now));
        self.notices.retain(|id, notices| {
            notices.retain(|_, notice| now < notice.expires);
            self.sessions.contains_key(id) && !notices.is_empty()
        });
        self.rotation_notices.retain(|_, slots| {
            slots.retain(|_, notices| {
                notices.retain(|notice| now < notice.expires);
                !notices.is_empty()
            });
            !slots.is_empty()
        });
        self.admin_disconnects.retain(|_, targets| {
            targets.retain(|_, expires| now < *expires);
            !targets.is_empty()
        });
        let mut index = 0;
        while index < self.links.len() {
            let link = &self.links[index];
            if link.state == State::Retiring
                && (now >= link.deadline
                    || self.authorized_pair(&link.controller, &link.host).is_none())
            {
                self.remove_link(index, "connection_finished");
            } else if self.authorized_pair(&link.controller, &link.host).is_none() {
                let removed = self.remove_link(index, "connection_lease_ended");
                if self.sessions.contains_key(&removed.controller) {
                    self.notice(
                        &removed.controller,
                        &removed.slot,
                        &removed.request,
                        "设备离线或访问权限已撤销",
                        now,
                    );
                }
            } else if (link.state != State::Active || link.slot != link.host)
                && now >= link.deadline
            {
                self.fail_link(index, now);
            } else {
                index += 1;
            }
        }
    }

    fn authorized_pair(&self, from: &str, to: &str) -> Option<(&Session, &Session)> {
        let controller = self.sessions.get(from)?;
        let host = self.sessions.get(to)?;
        (from != to
            && host.device.can_host
            && controller.device.protocol == host.device.protocol
            && self.permitted(controller, host))
        .then_some((controller, host))
    }

    fn remove_link(&mut self, index: usize, action: &str) -> Link {
        let link = self.links.swap_remove(index);
        self.store.audit(
            action,
            &link.controller,
            &link.host,
            link.offer.path.node_id(),
        );
        link
    }

    fn cancel_target(&mut self, controller: &str, target: &str) {
        while let Some(index) = self
            .links
            .iter()
            .position(|link| link.controller == controller && link.host == target)
        {
            self.remove_link(index, "connection_cancelled");
        }
        if let Some(notices) = self.notices.get_mut(controller) {
            notices.remove(target);
        }
    }

    fn has_request(&self, controller: &str, slot: &str, request: &ConnectRequest) -> bool {
        let key = RequestKey::from(request);
        self.links.iter().any(|link| {
            link.controller == controller
                && link.slot == slot
                && RequestKey::from(&link.request) == key
        }) || self
            .notices
            .get(controller)
            .and_then(|notices| notices.get(slot))
            .is_some_and(|notice| notice.request_key == key)
            || self.rotation_blocked(controller, request)
    }

    fn rotation_blocked(&self, controller: &str, request: &ConnectRequest) -> bool {
        let key = RequestKey::from(request);
        self.rotation_notices
            .get(controller)
            .into_iter()
            .flatten()
            .flat_map(|(_, keys)| keys)
            .any(|notice| {
                notice.key.target == key.target && notice.key.public_key == key.public_key
            })
    }

    fn request_rejection(
        &self,
        controller: &str,
        request: &ConnectRequest,
    ) -> Option<&'static str> {
        if let Some((_, host)) = self.authorized_pair(controller, &request.target) {
            match (
                host.device.host_epoch.as_deref(),
                request.target_epoch.as_deref(),
            ) {
                (Some(_), None) => return Some(EPOCH_MISSING_MESSAGE),
                (expected, supplied) if expected != supplied => {
                    return Some(EPOCH_MISMATCH_MESSAGE)
                }
                _ => {}
            }
        }
        self.rotation_blocked(controller, request)
            .then_some(ROTATED_MESSAGE)
    }

    fn notice(
        &mut self,
        controller: &str,
        slot: &str,
        request: &ConnectRequest,
        message: &str,
        now: Instant,
    ) {
        let notices = self.notices.entry(controller.into()).or_default();
        if notices.len() >= 2 * MAX_OUTGOING_SESSIONS && !notices.contains_key(slot) {
            if let Some(target) = notices
                .iter()
                .min_by_key(|(_, notice)| notice.expires)
                .map(|(target, _)| target.clone())
            {
                notices.remove(&target);
            }
        }
        notices.insert(
            slot.into(),
            Notice {
                request_key: RequestKey::from(request),
                message: message.into(),
                expires: now + DIAL_TIMEOUT,
            },
        );
    }

    fn fail_link(&mut self, index: usize, now: Instant) {
        let mut link = self.remove_link(index, "connection_route_failed");
        if link.request.connection_method == ConnectionMethod::Direct {
            self.notice(
                &link.controller,
                &link.slot,
                &link.request,
                "直连失败，双方之间没有可用的直连线路",
                now,
            );
        } else if (link.state != State::Active || link.slot != link.host)
            && link.request.relay_node.is_some()
        {
            self.notice(
                &link.controller,
                &link.slot,
                &link.request,
                "选定的中继节点连接失败，请检查网络或选择其他节点",
                now,
            );
        } else if link.state != State::Active {
            link.request.relay_only |= matches!(link.offer.path, Path::Direct { .. });
            self.allocate(&link.controller, link.slot, link.request, link.tried, now);
        } else {
            self.notice(
                &link.controller,
                &link.slot,
                &link.request,
                "远程会话已断开",
                now,
            );
        }
    }

    pub(crate) fn record_relay_probe(
        &mut self,
        target: &relay_probes::Target,
        result: Option<ManagedProbe>,
    ) -> bool {
        let Some(node) = self.nodes.iter_mut().find(|node| target.matches(node)) else {
            return false;
        };
        let (time, rtt, health, metrics) = match result {
            Some(probe) => (
                ProbeTime::at(probe.received_at),
                Some(probe.rtt),
                Some(probe.health),
                probe.metrics,
            ),
            None => (ProbeTime::at(Instant::now()), None, None, None),
        };
        if health.is_some() != node.health.is_some() {
            println!(
                "relay={} health={}",
                target.id,
                if health.is_some() { "up" } else { "down" }
            );
        }
        node.health = health;
        self.relay_probes
            .entry(target.id.clone())
            .or_default()
            .record(time, rtt, metrics);
        true
    }

    pub fn node_status(&self) -> Vec<NodeStatus<'_>> {
        self.node_status_at(Instant::now())
    }

    pub(crate) fn relay_health(&self) -> Vec<serde_json::Value> {
        self.node_status()
            .into_iter()
            .map(|node| {
                serde_json::json!({
                    "id": node.relay.id,
                    "enabled": node.enabled,
                    "healthy": node.healthy,
                    "version": node.version,
                    "percent": node.admission.load.percent,
                    "online": node.admission.load.online,
                    "accepting": node.admission.load.accepting,
                    "effective_room_capacity": node.admission.effective_room_capacity,
                    "occupied_rooms": node.admission.occupied_rooms,
                    "reserved_sessions": node.admission.reserved_sessions,
                    "reserved_kbps": node.admission.reserved_kbps,
                    "probe_state": node.probe.state,
                })
            })
            .collect()
    }

    fn node_status_at(&self, now: Instant) -> Vec<NodeStatus<'_>> {
        let empty_history = ProbeHistory::default();
        self.nodes
            .iter()
            .map(|node| {
                let config = &node.config;
                let probe = self
                    .relay_probes
                    .get(&config.public.id)
                    .unwrap_or(&empty_history)
                    .status(relay_probes::address(node), now);
                let health = node.health.as_ref().filter(|_| probe.state != ProbeState::Stale);
                let admission = self.relay_admission_with_health(node, health);
                let job = self.removals.job(&config.public.id);
                NodeStatus {
                    relay: &config.public,
                    enabled: config.enabled,
                    allow_updates: config.allow_updates,
                    healthy: admission.load.online,
                    version: health.map(|value| value.version.as_str()),
                    ingress_mbps: config.ingress_mbps,
                    egress_mbps: config.egress_mbps,
                    capacity: config.capacity,
                    admission,
                    node_capacity: health.map(|value| value.capacity),
                    priority: config.priority,
                    node_active: health.map(|value| value.active),
                    node_waiting: health.map(|value| value.waiting),
                    removal_ready: self.removals.ready(&config.public.id, now),
                    removal_state: job.map(|job| job.state),
                    removal_detail: job.and_then(|job| job.detail.as_deref()),
                    probe,
                }
            })
            .collect()
    }

    pub(crate) fn owner_github_user(&self) -> Option<u64> {
        self.relay_policy.accounts.owner_github_user
    }

    pub(crate) fn admin_policy(&self) -> AdminPolicy {
        self.relay_policy.admin_policy(self.max_session_kbps)
    }

    pub(crate) fn admin_devices(&self) -> rusqlite::Result<Vec<AdminDevice>> {
        let now = Instant::now();
        let unix_now = unix_time();
        Ok(self
            .store
            .devices()?
            .into_iter()
            .map(|device| {
                let live = self
                    .sessions
                    .get(&device.id)
                    .filter(|session| now.saturating_duration_since(session.updated) < OFFLINE_AFTER);
                let boot_only = live.is_none()
                    && self
                        .boot_leases
                        .get(&device.id)
                        .is_some_and(|lease| lease.live(now, unix_now));
                AdminDevice {
                    online: live.is_some() || boot_only,
                    boot_only,
                    version: live.map(|session| session.device.version.clone()),
                    protocol: live.map(|session| session.device.protocol),
                    can_host: live.map(|session| session.device.can_host),
                    id: device.id,
                    account: device.account.to_string(),
                    login: device.login,
                    name: device.name,
                    expires_at: device.expires_at,
                }
            })
            .collect())
    }

    fn relay_admission(&self, node: &Node) -> RelayAdmission {
        self.relay_admission_with_health(node, node.health.as_ref())
    }

    fn relay_admission_with_health(
        &self,
        node: &Node,
        health: Option<&ManagedHealth>,
    ) -> RelayAdmission {
        let config = &node.config;
        let (reserved_sessions, reserved_kbps) = self.reserved(&config.public.id);
        let bandwidth_kbps = 1_000 * u64::from(config.ingress_mbps.min(config.egress_mbps));
        let admission_limit_kbps = self
            .relay_policy
            .scheduling
            .admission_limit_kbps(bandwidth_kbps);
        let (effective_room_capacity, occupied_rooms) =
            health.map_or((config.capacity, reserved_sessions), |health| {
                // The relay's sample can include rooms already counted by the hub.
                (
                    config.capacity.min(health.capacity),
                    reserved_sessions.max(health.active.saturating_add(health.waiting)),
                )
            });
        let online = health.is_some();
        let blocker = if self.relay_removal_pending(&config.public.id) {
            Some(RelayRejection::Removing)
        } else if !config.enabled {
            Some(RelayRejection::Disabled)
        } else if !online {
            Some(RelayRejection::Offline)
        } else if occupied_rooms >= effective_room_capacity {
            Some(RelayRejection::RoomsFull {
                occupied: occupied_rooms,
                capacity: effective_room_capacity,
            })
        } else {
            None
        };
        let accepting = blocker.is_none()
            && self
                .relay_policy
                .scheduling
                .has_bandwidth(admission_limit_kbps.saturating_sub(reserved_kbps));
        RelayAdmission {
            load: RelayLoad {
                percent: (reserved_kbps * 100 / bandwidth_kbps).min(100) as u8,
                online,
                accepting,
            },
            bandwidth_kbps,
            admission_limit_kbps,
            effective_room_capacity,
            occupied_rooms,
            reserved_sessions,
            reserved_kbps,
            blocker,
        }
    }

    fn reserved(&self, node: &str) -> (usize, u64) {
        let mut rooms = 0;
        let mut bandwidth = HashMap::<(&str, &str), u32>::new();
        for link in self
            .links
            .iter()
            .filter(|link| link.offer.path.node_id() == node)
        {
            // A handover can keep two rooms open for the same session. Each room
            // still takes a room slot, while the session holds the larger grant.
            rooms += 1;
            let peak = bandwidth.entry((&link.controller, &link.host)).or_default();
            *peak = (*peak).max(link.reserved_kbps);
        }
        (rooms, bandwidth.into_values().map(u64::from).sum())
    }

    fn switch_original(&self, controller: &str, target: &str, id: &str) -> Option<&Link> {
        self.links.iter().find(|link| {
            link.offer.id == id
                && link.controller == controller
                && link.slot == target
                && link.host == target
                && matches!(link.state, State::Dialing | State::Active)
        })
    }

    fn allocate(
        &mut self,
        controller: &str,
        slot: String,
        request: ConnectRequest,
        mut tried: Vec<String>,
        now: Instant,
    ) {
        if let Some(message) = self.request_rejection(controller, &request) {
            self.notice(controller, &slot, &request, message, now);
            return;
        }
        if self
            .admin_disconnects
            .get(controller)
            .is_some_and(|targets| targets.contains_key(&request.target))
        {
            self.notice(controller, &slot, &request, ADMIN_DISCONNECT_MESSAGE, now);
            return;
        }
        if request.relay_node.is_some() && request.connection_method != ConnectionMethod::Relay {
            self.notice(
                controller,
                &slot,
                &request,
                "请在使用中继连接方式时选择中继节点",
                now,
            );
            return;
        }
        let Some((from, to)) = self.authorized_pair(controller, &request.target) else {
            self.notice(
                controller,
                &slot,
                &request,
                "目标设备离线、协议不兼容或未授权远程访问",
                now,
            );
            return;
        };
        // Block both startup and active overlaps. Both directions are authorized and
        // allocated under the same directory lock before either host gets its offer.
        if self
            .links
            .iter()
            .any(|link| link.controller == request.target && link.host == controller)
        {
            self.notice(controller, &slot, &request, "正在接受该设备的远程控制", now);
            return;
        }
        if self
            .links
            .iter()
            .filter(|link| {
                link.controller == controller
                    && link.state != State::Retiring
                    && (link.slot == link.host) == (slot == request.target)
            })
            .count()
            >= MAX_OUTGOING_SESSIONS
        {
            self.notice(controller, &slot, &request, "远程会话数已达到上限", now);
            return;
        }
        if self.links.iter().any(|link| {
            link.host == request.target
                && !(link.controller == controller
                    && (link.state == State::Retiring || slot == switch_slot(&link.offer.id)))
        }) {
            self.notice(
                controller,
                &slot,
                &request,
                "目标设备正在处理另一条连接",
                now,
            );
            return;
        }
        let direct = match request.connection_method {
            ConnectionMethod::Auto => !request.relay_only,
            ConnectionMethod::Direct => true,
            ConnectionMethod::Relay => false,
        };
        if direct && !to.direct_addresses.is_empty() {
            let path = Path::Direct {
                addresses: to.direct_addresses.clone(),
            };
            self.offer(controller, slot, request, tried, path, None, None, now);
            return;
        }
        if request.connection_method == ConnectionMethod::Direct {
            self.notice(
                controller,
                &slot,
                &request,
                "目标设备没有发布可用的直连地址",
                now,
            );
            return;
        }
        let rate_policy = self
            .relay_policy
            .presets(from.owner, self.max_session_kbps);
        let max_kbps = rate_policy
            .custom_max_kbps
            .filter(|_| !rate_policy.allow_unlimited)
            .unwrap_or(u32::MAX);
        let requested = match request.bitrate_kbps {
            0 if rate_policy.allow_unlimited => None,
            0 => Some(
                rate_policy
                    .presets_kbps
                    .first()
                    .copied()
                    .unwrap_or(max_kbps),
            ),
            rate => Some(rate),
        };
        let scheduling = &self.relay_policy.scheduling;
        if let Some(rate) =
            requested.filter(|&rate| !scheduling.allow_reduced_bitrate && rate > max_kbps)
        {
            let message = if request.relay_node.is_some() {
                format!(
                    "请求码率 {} 超出当前账号的中继码率上限 {}",
                    mbps(rate),
                    mbps(max_kbps),
                )
            } else {
                "所选码率超出当前账号的中继码率上限".into()
            };
            self.notice(controller, &slot, &request, &message, now);
            return;
        }
        let manual = request.relay_node.as_deref();
        let original = slot
            .strip_prefix("switch:")
            .and_then(|id| self.switch_original(controller, &request.target, id));
        let mut rejection = RelayRejection::UnknownNode;
        let selected = self
            .nodes
            .iter()
            .filter(|node| manual.is_none_or(|id| id == node.config.public.id))
            .map(|node| {
                let relay = &node.config.public;
                if tried.contains(&relay.id) {
                    return Err(RelayRejection::AlreadyTried);
                }
                let admission = self.relay_admission(node);
                if let Some(blocker) = admission.blocker {
                    return Err(blocker);
                }
                let replaced_kbps = original
                    .filter(|link| link.offer.path.node_id() == relay.id)
                    .map_or(0, |link| {
                        self.links
                            .iter()
                            .filter(|other| {
                                other.controller == link.controller
                                    && other.host == link.host
                                    && other.offer.path.node_id() == relay.id
                            })
                            .map(|other| other.reserved_kbps)
                            .max()
                            .unwrap_or(link.reserved_kbps)
                    });
                // The grant checks the bandwidth floor used by relay telemetry as well as this request.
                let allocation = scheduling
                    .grant(
                        requested,
                        max_kbps,
                        admission.bandwidth_kbps,
                        admission.available_kbps(replaced_kbps),
                    )
                    .map_err(RelayRejection::Bitrate)?;
                let latency = |session: &Session| match session.latency.get(&relay.id) {
                    Some(sample) => *sample,
                    None if relay.region.eq_ignore_ascii_case(&session.region) => {
                        Some(scheduling.same_region_rtt_ms)
                    }
                    None if relay.country.eq_ignore_ascii_case(
                        session.region.split('-').next().unwrap_or_default(),
                    ) => {
                        Some(scheduling.same_country_rtt_ms)
                    }
                    None => Some(scheduling.unknown_rtt_ms),
                };
                let delay = match (latency(from), latency(to)) {
                    (Some(from_ms), Some(to_ms)) => from_ms + to_ms,
                    (None, Some(_)) => return Err(RelayRejection::ProbeFailed("主控端")),
                    (Some(_), None) => return Err(RelayRejection::ProbeFailed("被控端")),
                    (None, None) => return Err(RelayRejection::ProbeFailed("主控端和被控端")),
                };
                let weight = u64::from(scheduling.load_weight_ms);
                let room_load = admission.occupied_rooms as u64 * weight
                    / admission.effective_room_capacity as u64;
                let bandwidth_load = admission.reserved_kbps * weight / admission.bandwidth_kbps;
                let load = room_load.max(bandwidth_load);
                // Ranking only: never change a grant or veto a manual selection.
                let penalty = self
                    .relay_probes
                    .get(&relay.id)
                    .and_then(|history| history.metrics(now))
                    .map_or(0, |metrics| metrics.penalty_ms);
                let score = u64::from(delay) + load + penalty;
                let rank = (
                    requested.is_some_and(|rate| allocation.media_kbps < rate),
                    score,
                    Reverse(allocation.media_kbps),
                    node.config.priority,
                    &relay.id,
                );
                Ok((rank, allocation, node))
            })
            .filter_map(|candidate| match candidate {
                Ok(candidate) => Some(candidate),
                Err(reason) => {
                    rejection = reason;
                    None
                }
            })
            .min_by(|a, b| a.0.cmp(&b.0));
        let Some((_, allocation, node)) = selected else {
            let message = if manual.is_some() {
                rejection.message(requested)
            } else {
                "没有双方可达且有带宽与会话余量的中继节点".into()
            };
            self.notice(controller, &slot, &request, &message, now);
            self.store
                .audit("connection_no_capacity", controller, &request.target, "");
            return;
        };
        let (room, registration_key) = reserve_room(&node.root_key, allocation.reserved_kbps);
        let relay = node.config.public.clone();
        tried.push(relay.id.clone());
        self.offer(
            controller,
            slot,
            request,
            tried,
            Path::Relay { relay, room },
            Some(registration_key),
            Some(allocation),
            now,
        );
    }

    fn offer(
        &mut self,
        controller: &str,
        slot: String,
        request: ConnectRequest,
        tried: Vec<String>,
        path: Path,
        registration_key: Option<String>,
        relay_limits: Option<policy::Allocation>,
        now: Instant,
    ) {
        if let Some(notices) = self.notices.get_mut(controller) {
            notices.remove(&slot);
        }
        self.store.audit(
            "connection_allocated",
            controller,
            &request.target,
            path.node_id(),
        );
        let media_policy = relay_limits
            .as_ref()
            .and(self.relay_policy.media.as_ref())
            .cloned();
        let initial_bitrate_kbps = relay_limits
            .as_ref()
            .map(|allocation| allocation.media_kbps);
        let bitrate_kbps = initial_bitrate_kbps.unwrap_or(0);
        let reserved_kbps = relay_limits.map_or(0, |allocation| allocation.reserved_kbps);
        let admin_id = slot
            .strip_prefix("switch:")
            .and_then(|id| self.switch_original(controller, &request.target, id))
            .map_or_else(random_secret, |link| link.admin_id.clone());
        self.links.push(Link {
            sampled: [None; 2],
            direct_candidates: [None; 2],
            slot,
            admin_id,
            active_since: None,
            direct_checked: false,
            controller: controller.into(),
            host: request.target.clone(),
            tried,
            state: State::Offering,
            deadline: now + OFFER_TIMEOUT,
            offer: HostOffer {
                id: random_secret(),
                path,
                peer_key: request.public_key,
                bitrate_kbps,
                initial_bitrate_kbps,
                registration_key,
                media_policy,
            },
            request,
            host_key: None,
            reserved_kbps,
        });
    }
}

fn valid_direct(address: &SocketAddrV4) -> bool {
    let ip = address.ip();
    address.port() != 0
        && !ip.is_unspecified()
        && !ip.is_loopback()
        && !ip.is_multicast()
        && !ip.is_broadcast()
        && !ip.is_link_local()
}

#[cfg(test)]
#[test]
fn sync_returns_local_device_id_only_for_authenticated_hosts() {
    let mut directory = Directory::new(
        Store::open(std::path::Path::new(":memory:")).unwrap(),
        Vec::new(),
        Vec::new(),
        true,
        150_000,
        RelayPolicy::default(),
    );
    let token = directory.authorize(42, "host").unwrap().unwrap();
    let request = |can_host, protocol| SyncRequest {
        can_host,
        protocol,
        ..Default::default()
    };
    let current_protocol = rcremote::quic::VERSION;
    let now = Instant::now();
    assert!(directory
        .sync("invalid", request(true, current_protocol), now, |_| true)
        .unwrap()
        .is_none());

    for (can_host, protocol) in [(false, current_protocol), (true, 0)] {
        let reply = directory
            .sync(&token, request(can_host, protocol), now, |_| true)
            .unwrap()
            .unwrap();
        assert!(reply.local_device_id.is_none());
        assert!(serde_json::to_value(reply).unwrap().get("local_device_id").is_none());
    }

    let reply = directory
        .sync(&token, request(true, current_protocol), now, |_| true)
        .unwrap()
        .unwrap();
    let id = reply.local_device_id.as_deref().unwrap();
    assert_eq!(id, directory.sessions.values().next().unwrap().device.id);
    assert_ne!(id, token);
    assert!(reply.devices.iter().all(|device| device.id != id));
    assert_eq!(serde_json::to_value(&reply).unwrap()["local_device_id"], id);
}
