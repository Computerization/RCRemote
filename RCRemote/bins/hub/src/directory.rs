use crate::store::{token_hash, Store};
use rcremote::hub::{
    ConnectRequest, Device, Dial, HostOffer, Outgoing, Path, Phase, RelayNode, Report, SyncReply,
    SyncRequest,
};
use rcremote::relay::{random_secret, reserve_room};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::SocketAddrV4;
use std::time::{Duration, Instant};

mod policy;
pub use policy::RelayPolicy;

#[cfg(test)]
mod tests;

const OFFLINE_AFTER: Duration = Duration::from_secs(16);
const OFFER_TIMEOUT: Duration = Duration::from_secs(10);
const DIAL_TIMEOUT: Duration = Duration::from_secs(18);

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
    pub health: Option<rcremote::relay::ManagedHealth>,
}

struct Session {
    owner: u64,
    device: Device,
    updated: Instant,
    region: String,
    latency: BTreeMap<String, Option<u32>>,
    allow_cross_account: bool,
    direct_addresses: Vec<SocketAddrV4>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Offering,
    Ready,
    Dialing,
    Active,
}

struct Link {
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

#[derive(Serialize)]
pub struct NodeStatus<'a> {
    #[serde(flatten)]
    relay: &'a RelayNode,
    enabled: bool,
    healthy: bool,
    version: Option<&'a str>,
    ingress_mbps: u32,
    egress_mbps: u32,
    capacity: usize,
    node_capacity: Option<usize>,
    priority: u16,
    reserved_sessions: usize,
    reserved_kbps: u64,
    node_active: Option<usize>,
    node_waiting: Option<usize>,
}

pub struct Directory {
    pub nodes: Vec<Node>,
    pub store: Store,
    sessions: HashMap<String, Session>,
    links: Vec<Link>,
    notices: HashMap<String, String>,
    rules: Vec<AccessRule>,
    same_account: bool,
    max_session_kbps: u32,
    relay_policy: RelayPolicy,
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
            sessions: HashMap::new(),
            links: Vec::new(),
            notices: HashMap::new(),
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

    pub fn authorize(&mut self, account: u64, login: &str) -> rusqlite::Result<String> {
        let token = random_secret();
        self.store
            .enroll(&random_secret(), account, login, &token)?;
        Ok(token)
    }

    pub fn logout(&mut self, token: &str) -> rusqlite::Result<()> {
        if let Some(user) = self.store.user(&token_hash(token))? {
            self.store.revoke(&user.id, "device_logged_out")?;
            self.sessions.remove(&user.id);
            self.tick(Instant::now());
        }
        Ok(())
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
        let can_host = request.can_host && request.protocol == rcremote::quic::VERSION;
        self.sessions.insert(
            id.clone(),
            Session {
                owner: user.account,
                device: Device {
                    id: id.clone(),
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
                updated: now,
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
        if request.cancel {
            if let Some(index) = self.links.iter().position(|link| link.controller == id) {
                self.remove_link(index, "connection_cancelled");
            }
            self.notices.remove(&id);
        }
        for report in request.reports.iter().take(16) {
            self.report(&id, report, now);
        }
        if let Some(mut connect) = request.connect_to {
            if !self.links.iter().any(|link| link.controller == id) {
                connect.bitrate_kbps = connect.bitrate_kbps.clamp(500, self.max_session_kbps);
                self.allocate(&id, connect, Vec::new(), now);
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
        let offers = self
            .links
            .iter()
            .filter(|link| link.host == id)
            .map(|link| link.offer.clone())
            .collect();
        let outgoing = if let Some(link) = self.links.iter_mut().find(|link| link.controller == id)
        {
            match link.state {
                State::Offering => Some(Outgoing::Waiting),
                State::Ready | State::Dialing => {
                    link.state = State::Dialing;
                    link.host_key.map(|peer_key| Outgoing::Ready {
                        route: Dial {
                            id: link.offer.id.clone(),
                            path: link.offer.path.clone(),
                            bitrate_kbps: link.offer.bitrate_kbps,
                            peer_key,
                        },
                    })
                }
                State::Active => Some(Outgoing::Active {
                    id: link.offer.id.clone(),
                }),
            }
        } else {
            self.notices
                .get(&id)
                .cloned()
                .map(|message| Outgoing::Failed { message })
        };
        let relays = self
            .nodes
            .iter()
            .filter(|node| node.config.enabled)
            .map(|node| node.config.public.clone())
            .collect();
        Ok(Some(SyncReply {
            account: user.login,
            github_id: user.account,
            version: rcremote::VERSION_STR.into(),
            devices,
            relays,
            offers,
            outgoing,
        }))
    }

    fn report(&mut self, id: &str, report: &Report, now: Instant) {
        let Some(index) = self.links.iter().position(|link| {
            (link.host == id || link.controller == id) && link.offer.id == report.offer_id
        }) else {
            return;
        };
        let link = &mut self.links[index];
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
                self.store.audit(
                    "connection_started",
                    &link.controller,
                    &link.host,
                    link.offer.path.node_id(),
                );
            }
            Phase::Failed if link.state != State::Active || link.controller == id => {
                self.fail_link(index, now);
            }
            Phase::Finished => {
                self.remove_link(index, "connection_finished");
            }
            _ => {}
        }
    }

    pub fn refresh_authorizations(&mut self, now: Instant, allow: impl Fn(u64) -> bool) {
        match self.store.devices() {
            Ok(devices) => {
                let allowed: HashSet<_> = devices
                    .into_iter()
                    .filter(|user| allow(user.account))
                    .map(|user| user.id)
                    .collect();
                self.sessions.retain(|id, _| allowed.contains(id));
            }
            Err(error) => {
                eprintln!("无法读取设备授权 / {error}");
            }
        }
        self.tick(now);
    }

    pub fn tick(&mut self, now: Instant) {
        self.sessions
            .retain(|_, session| now.saturating_duration_since(session.updated) < OFFLINE_AFTER);
        self.notices.retain(|id, _| self.sessions.contains_key(id));
        let mut index = 0;
        while index < self.links.len() {
            let link = &self.links[index];
            if self.authorized_pair(&link.controller, &link.host).is_none() {
                let removed = self.remove_link(index, "connection_lease_ended");
                if self.sessions.contains_key(&removed.controller) {
                    self.notices
                        .insert(removed.controller, "设备离线或访问权限已撤销".into());
                }
            } else if link.state != State::Active && now >= link.deadline {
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

    fn fail_link(&mut self, index: usize, now: Instant) {
        let mut link = self.remove_link(index, "connection_route_failed");
        if link.state != State::Active {
            link.request.relay_only |= matches!(link.offer.path, Path::Direct { .. });
            self.allocate(&link.controller, link.request, link.tried, now);
        }
    }

    pub fn node_status(&self) -> Vec<NodeStatus<'_>> {
        self.nodes
            .iter()
            .map(|node| {
                let config = &node.config;
                let health = node.health.as_ref();
                let (reserved_sessions, reserved_kbps) = self.reserved(&config.public.id);
                NodeStatus {
                    relay: &config.public,
                    enabled: config.enabled,
                    healthy: health.is_some(),
                    version: health.map(|value| value.version.as_str()),
                    ingress_mbps: config.ingress_mbps,
                    egress_mbps: config.egress_mbps,
                    capacity: config.capacity,
                    reserved_sessions,
                    reserved_kbps,
                    node_capacity: health.map(|value| value.capacity),
                    priority: config.priority,
                    node_active: health.map(|value| value.active),
                    node_waiting: health.map(|value| value.waiting),
                }
            })
            .collect()
    }

    fn reserved(&self, node: &str) -> (usize, u64) {
        self.links
            .iter()
            .filter(|link| link.offer.path.node_id() == node)
            .fold((0, 0), |(count, used), link| {
                (count + 1, used + u64::from(link.reserved_kbps))
            })
    }

    fn allocate(
        &mut self,
        controller: &str,
        request: ConnectRequest,
        mut tried: Vec<String>,
        now: Instant,
    ) {
        let Some((from, to)) = self.authorized_pair(controller, &request.target) else {
            self.notices.insert(
                controller.into(),
                "目标设备离线、协议不兼容或未授权远程访问".into(),
            );
            return;
        };
        if self.links.iter().any(|link| link.host == request.target) {
            self.notices
                .insert(controller.into(), "目标设备正在处理另一条连接".into());
            return;
        }
        if !request.relay_only && !to.direct_addresses.is_empty() {
            let path = Path::Direct {
                addresses: to.direct_addresses.clone(),
            };
            self.offer(controller, request, tried, path, None, None, now);
            return;
        }
        let scheduling = &self.relay_policy.scheduling;
        let selected = self
            .nodes
            .iter()
            .filter_map(|node| {
                let health = node.health.as_ref()?;
                let relay = &node.config.public;
                let (count, used) = self.reserved(&relay.id);
                let capacity = node.config.capacity.min(health.capacity);
                let occupied = count.max(health.active.saturating_add(health.waiting));
                let budget =
                    1_000 * u64::from(node.config.ingress_mbps.min(node.config.egress_mbps));
                if !node.config.enabled || occupied >= capacity || tried.contains(&relay.id) {
                    return None;
                }
                let (granted, reserved) =
                    scheduling.grant(request.bitrate_kbps, budget.saturating_sub(used))?;
                let latency = |session: &Session| match session.latency.get(&relay.id) {
                    Some(sample) => *sample,
                    None if relay.region.eq_ignore_ascii_case(&session.region) => {
                        Some(scheduling.same_region_rtt_ms)
                    }
                    None if relay.country.eq_ignore_ascii_case(&session.region) => {
                        Some(scheduling.same_country_rtt_ms)
                    }
                    None => Some(scheduling.unknown_rtt_ms),
                };
                let delay = latency(from)? + latency(to)?;
                let weight = u64::from(scheduling.load_weight_ms);
                let load = (occupied as u64 * weight / capacity as u64).max(used * weight / budget);
                let score = u64::from(delay) + load;
                let rank = (
                    granted < request.bitrate_kbps,
                    score,
                    Reverse(granted),
                    node.config.priority,
                    &relay.id,
                );
                Some((rank, granted, reserved, node))
            })
            .min_by(|a, b| a.0.cmp(&b.0));
        let Some((_, granted_kbps, reserved_kbps, node)) = selected else {
            self.notices.insert(
                controller.into(),
                "没有双方可达且有带宽与会话余量的中继节点".into(),
            );
            self.store
                .audit("connection_no_capacity", controller, &request.target, "");
            return;
        };
        let (room, registration_key) = reserve_room(&node.root_key, reserved_kbps);
        let relay = node.config.public.clone();
        tried.push(relay.id.clone());
        self.offer(
            controller,
            request,
            tried,
            Path::Relay { relay, room },
            Some(registration_key),
            Some((granted_kbps, reserved_kbps)),
            now,
        );
    }

    fn offer(
        &mut self,
        controller: &str,
        request: ConnectRequest,
        tried: Vec<String>,
        path: Path,
        registration_key: Option<String>,
        relay_limits: Option<(u32, u32)>,
        now: Instant,
    ) {
        self.notices.remove(controller);
        self.store.audit(
            "connection_allocated",
            controller,
            &request.target,
            path.node_id(),
        );
        let media_policy = relay_limits.and(self.relay_policy.media.as_ref()).cloned();
        let (bitrate_kbps, reserved_kbps) = relay_limits.unwrap_or((request.bitrate_kbps, 0));
        self.links.push(Link {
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
