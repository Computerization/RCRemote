//! Connection input parsing and read-only previews shared by the desktop apps.

use crate::tr;
use rcremote::net::Conn;
use rcremote::peer::PeerInfo;
use rcremote::quic::{self, relay as udp_relay};
use rcremote::relay::{self, RelayInspection, WaitingHost};
use rcremote::transport::{ConnectAttempt, Endpoint};
use std::net::{IpAddr, SocketAddrV4};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const DEBOUNCE: Duration = Duration::from_millis(350);
const TIMEOUT: Duration = Duration::from_millis(1600);
pub const POLL_INTERVAL: Duration = Duration::from_millis(60);

/// 中继或手工地址需要在地址后明确提供令牌；两者分开传给网络层。
pub fn parse_target(input: &str) -> Result<(String, String), String> {
    let raw = input.trim();
    let compact: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    if let Some((addr, token)) = compact.rsplit_once('/').filter(|(addr, _)| {
        addr.strip_prefix("rcr-relay://").is_some_and(|rest| rest.contains('/'))
    }) {
        build_endpoints(addr)?;
        if !relay::valid_secret(token) {
            return Err(tr!("中继连接码不完整，请重新复制", "The relay code is incomplete. Copy the full code.").into());
        }
        return Ok((addr.into(), token.into()));
    }
    if raw.starts_with("rcr-relay://") || raw.starts_with("relay://") || raw.starts_with("auto://")
    {
        let mut words = raw.split_whitespace();
        let addr = words.next().unwrap();
        let token = words.next().ok_or(tr!("在中继地址后输入空格和连接令牌", "Enter a space and the connection token after the relay address."))?;
        if words.next().is_some() {
            return Err(tr!("连接令牌不能含空格", "The connection token cannot contain spaces.").into());
        }
        build_endpoints(addr)?;
        if addr.starts_with("rcr-relay://") && !rcremote::relay::valid_secret(token) {
            return Err(tr!("中继连接码不完整，请重新复制", "The relay code is incomplete. Copy the full code.").into());
        }
        return Ok((addr.into(), token.into()));
    }
    if let Some((addr, token)) = raw.split_once(char::is_whitespace).filter(|(addr, _)| {
        !addr.to_ascii_uppercase().starts_with("RCR-") && *addr != "RCR"
    }) {
        let dst = rcremote::conncode::decode(addr)?;
        let token = token.trim();
        if !dst.plain_addr || token.is_empty() || token.contains(char::is_whitespace) {
            return Err(tr!("请输入连接码，或输入 地址:端口 令牌", "Enter a connection code, or address:port token.").into());
        }
        return Ok((format!("{}:{}", dst.host, dst.port), token.into()));
    }
    let info = rcremote::conncode::decode(&compact)?;
    if info.plain_addr {
        return Err(tr!("仅输入地址不能鉴权；请在地址后加空格和令牌", "Add a space and the connection token after the address.").into());
    }
    let addr = if info.host.is_empty() {
        "127.0.0.1:9000".into()
    } else {
        format!("{}:{}", info.host, info.port)
    };
    Ok((addr, info.token))
}

pub(crate) fn build_endpoints(addr: &str) -> Result<Vec<rcremote::transport::Endpoint>, String> {
    use rcremote::transport::Endpoint;
    let relay = |a: &str, room: &str| {
        if a.is_empty() || room.is_empty() || room.len() > 63 || room.contains('/') {
            return Err(tr!("中继格式：relay://地址:端口/房间 令牌", "Relay format: relay://address:port/room token").to_string());
        }
        Ok(Endpoint::Relay {
            addr: a.into(),
            room: room.into(),
        })
    };
    if let Some(rest) = addr.strip_prefix("rcr-relay://") {
        let (address, room) = rest.split_once('/').ok_or(tr!("中继连接码不完整", "The relay code is incomplete"))?;
        rcremote::relay::validate_address(address)?;
        if !rcremote::relay::valid_secret(room) {
            return Err(tr!("中继连接码不完整，请重新复制", "The relay code is incomplete. Copy the full code.").into());
        }
        return Ok(vec![Endpoint::PrivateRelay {
            addr: address.into(),
            room: room.into(),
        }]);
    }
    if let Some(rest) = addr.strip_prefix("relay://") {
        if let Some((a, room)) = rest.split_once('/') {
            return Ok(vec![relay(a, room)?]);
        }
        return Err(tr!("中继格式：relay://地址:端口/房间 令牌", "Relay format: relay://address:port/room token").into());
    }
    if let Some(rest) = addr.strip_prefix("auto://") {
        let parts: Vec<_> = rest.split('/').collect();
        if let [a, room, direct] = parts.as_slice() {
            if !direct.is_empty() {
                return Ok(vec![Endpoint::Direct((*direct).into()), relay(a, room)?]);
            }
        }
        return Err(tr!("自动格式：auto://中继地址:端口/房间/直连地址:端口 令牌", "Automatic format: auto://relay:port/room/direct:port token").into());
    }
    Ok(vec![Endpoint::Direct(addr.into())])
}

/// Match routes independently of the token, which can change on the same host.
pub(crate) fn is_local_target(
    endpoints: &[Endpoint],
    lan: Option<SocketAddrV4>,
    public: Option<SocketAddrV4>,
    relay: Option<&str>,
) -> bool {
    let private_room = relay
        .and_then(|target| target.strip_prefix("rcr-relay://"))
        .and_then(|target| target.split_once('/'));

    endpoints.iter().any(|endpoint| match endpoint {
        Endpoint::Direct(address) => {
            if public.is_some_and(|public| address.parse().ok() == Some(public)) {
                return true;
            }
            lan.is_some_and(|local| {
                let Some((host, port)) = address.rsplit_once(':') else {
                    return false;
                };
                if port.parse().ok() != Some(local.port()) {
                    return false;
                }
                host.eq_ignore_ascii_case("localhost")
                    || host.trim_matches(['[', ']']).parse::<IpAddr>().is_ok_and(|ip| {
                        ip == IpAddr::V4(*local.ip()) || ip.is_loopback() || ip.is_unspecified()
                    })
            })
        }
        Endpoint::PrivateRelay { addr, room } => private_room.is_some_and(|(node, own_room)| {
            node.eq_ignore_ascii_case(addr) && own_room == room
        }),
        Endpoint::Relay { .. } => false,
    })
}

#[derive(Clone, PartialEq, Eq)]
pub enum PreviewTarget {
    Device(Vec<Endpoint>),
    Node(String),
}

impl PreviewTarget {
    pub fn from_input(input: &str) -> Option<Self> {
        let input = input.trim();
        if let Ok((address, _)) = relay::parse_invitation(input) {
            return Some(Self::Node(address));
        }
        // Bare tokens are a manual loopback shortcut, not a complete preview target.
        if !input.contains(char::is_whitespace) && !input.to_ascii_uppercase().starts_with("RCR") {
            return None;
        }
        let (address, _) = parse_target(input).ok()?;
        let endpoints = build_endpoints(&address).ok()?;
        let valid = endpoints.iter().all(|endpoint| {
            let address = match endpoint {
                Endpoint::Direct(address) => address,
                Endpoint::Relay { addr, .. } | Endpoint::PrivateRelay { addr, .. } => addr,
            };
            relay::validate_address(address).is_ok()
        });
        valid.then_some(Self::Device(endpoints))
    }

    pub fn invitation(input: &str, local_address: Option<String>) -> Option<Self> {
        let (address, _) = relay::parse_invitation(input).ok()?;
        Some(Self::Node(local_address.unwrap_or(address)))
    }

    fn inspect(&self, attempt: &ConnectAttempt) -> Report {
        match self {
            Self::Node(address) => relay_report(address, None, attempt),
            Self::Device(endpoints) => {
                let mut report = Report::default();
                for endpoint in endpoints {
                    if attempt.is_cancelled() {
                        break;
                    }
                    report = match endpoint {
                        Endpoint::Direct(address) => {
                            let host = direct_preview(address, attempt);
                            Report {
                                host: Some(host),
                                node: None,
                            }
                        }
                        Endpoint::Relay { addr, room } => {
                            relay_report(addr, Some(room), attempt)
                        }
                        Endpoint::PrivateRelay { addr, room } => {
                            relay_report(addr, Some(room), attempt)
                        }
                    };
                    if matches!(
                        report.host,
                        Some(Status::Detected {
                            compatible: true,
                            ..
                        })
                    ) {
                        break;
                    }
                }
                report
            }
        }
    }
}

pub(crate) fn direct_reachable(address: SocketAddrV4, attempt: &ConnectAttempt) -> bool {
    matches!(direct_preview(&address.to_string(), attempt), Status::Detected { compatible: true, .. })
}

fn direct_preview(address: &str, attempt: &ConnectAttempt) -> Status {
    let Ok(transport) = quic::QuicTransport::connect(address, TIMEOUT, attempt) else {
        return Status::Unavailable;
    };
    let Ok(mut connection) = Conn::new(Box::new(transport)) else {
        return Status::Unknown;
    };
    let Ok((peer, encryption_matches)) =
        rcremote::session::preview_host(&mut connection, true, TIMEOUT)
    else {
        return Status::Unknown;
    };
    Status::Detected {
        compatible: encryption_matches && peer.compatible_with(quic::VERSION),
        peer,
    }
}

fn relay_report(
    address: &str,
    room: Option<&str>,
    attempt: &ConnectAttempt,
) -> Report {
    let (node, host) = match udp_relay::inspect(address, room, TIMEOUT, attempt) {
        Ok(RelayInspection::Detected { node, host }) => {
            let node = Status::Detected {
                compatible: node.compatible_with(udp_relay::VERSION),
                peer: node,
            };
            let host = match host {
                _ if matches!(
                    node,
                    Status::Detected {
                        compatible: false,
                        ..
                    }
                ) =>
                {
                    Status::Unknown
                }
                WaitingHost::Present(Some(peer)) => Status::Detected {
                    compatible: peer.compatible_with(quic::VERSION),
                    peer,
                },
                WaitingHost::Present(None) => Status::Present,
                WaitingHost::Absent => Status::NotWaiting,
            };
            (node, host)
        }
        Ok(RelayInspection::Legacy) => (Status::LegacyNode, Status::Unknown),
        Err(_) => (Status::Unavailable, Status::Unknown),
    };
    Report {
        host: room.map(|_| host),
        node: Some(node),
    }
}

enum Status {
    Unavailable,
    NotWaiting,
    Unknown,
    LegacyNode,
    Present,
    Detected { peer: PeerInfo, compatible: bool },
}

impl Status {
    fn text(&self, role: &str) -> String {
        match self {
            Self::Unavailable => tr!(format!("未收到{role}的 UDP 响应"), format!("No UDP response from {role}")),
            Self::NotWaiting => tr!(format!("{role}暂未等待连接"), format!("{role} is not waiting for a connection")),
            Self::Unknown => tr!(format!("无法确认{role}状态"), format!("Could not verify {role}")),
            Self::LegacyNode => tr!(format!("{role}已响应 / 版本与兼容性未知"), format!("{role} responded / version and compatibility unknown")),
            Self::Present => tr!(format!("已检测到{role} / 版本与兼容性未知"), format!("Detected {role} / version and compatibility unknown")),
            Self::Detected { peer, compatible } => peer_line(role, peer, *compatible),
        }
    }
}

pub fn peer_line(role: &str, peer: &PeerInfo, compatible: bool) -> String {
    let version = peer
        .version
        .as_deref()
        .map_or_else(|| tr!("版本未知", "Version unknown").into(), |v| format!("v{v}"));
    let compatibility = if compatible { tr!("兼容", "Compatible") } else { tr!("不兼容", "Incompatible") };
    let role = if role.is_empty() {
        String::new()
    } else {
        format!("{role} ")
    };
    format!("{role}{version} / {compatibility}")
}

pub fn registered_node_line(inspection: Option<RelayInspection>) -> String {
    match inspection {
        Some(RelayInspection::Detected { node, .. }) => peer_line(
            tr!("中继", "Relay"),
            &node,
            node.compatible_with(udp_relay::VERSION),
        ),
        _ => tr!("中继已接入 / 版本与兼容性未知", "Relay connected / version and compatibility unknown").into(),
    }
}

#[derive(Default)]
struct Report {
    host: Option<Status>,
    node: Option<Status>,
}

struct Inspection {
    attempt: Arc<ConnectAttempt>,
    result: mpsc::Receiver<Report>,
}

/// One debounced inspection per form. A newer input invalidates even a result
/// already queued by an old worker.
#[derive(Default)]
pub struct Preview {
    target: Option<PreviewTarget>,
    due: Option<Instant>,
    inspection: Option<Inspection>,
    report: Option<Report>,
}

impl Preview {
    pub fn set_target(&mut self, target: Option<PreviewTarget>) -> bool {
        if self.target == target {
            return false;
        }
        self.due = target.as_ref().map(|_| Instant::now() + DEBOUNCE);
        self.target = target;
        self.report = None;
        if let Some(inspection) = &self.inspection {
            inspection.attempt.cancel();
        }
        true
    }

    pub fn pending(&self) -> bool {
        self.due.is_some() || self.inspection.is_some()
    }

    pub fn poll(&mut self) -> bool {
        if let Some(inspection) = &self.inspection {
            match inspection.result.try_recv() {
                Err(mpsc::TryRecvError::Empty) => return false,
                result => {
                    let cancelled = inspection.attempt.is_cancelled();
                    self.inspection = None;
                    if !cancelled {
                        self.report = Some(result.unwrap_or_default());
                        return true;
                    }
                }
            }
        }
        if self.due.is_some_and(|due| Instant::now() >= due) {
            self.due = None;
            let Some(target) = self.target.clone() else {
                return false;
            };
            let attempt = Arc::new(ConnectAttempt::default());
            let worker = attempt.clone();
            let (tx, result) = mpsc::channel();
            self.inspection = Some(Inspection { attempt, result });
            std::thread::spawn(move || {
                let report = target.inspect(&worker);
                worker.finish();
                let _ = tx.send(report);
            });
            return true;
        }
        false
    }

    pub fn lines(&self) -> Vec<String> {
        if let Some(report) = &self.report {
            return report
                .host
                .iter()
                .map(|s| s.text(tr!("被控端", "Remote device")))
                .chain(report.node.iter().map(|s| s.text(tr!("中继", "Relay"))))
                .collect();
        }
        match (&self.target, &self.inspection) {
            (Some(PreviewTarget::Device(_)), Some(job)) if !job.attempt.is_cancelled() => {
                vec![tr!("正在检测被控端", "Checking remote device…").into()]
            }
            (Some(PreviewTarget::Node(_)), Some(job)) if !job.attempt.is_cancelled() => {
                vec![tr!("正在检测中继", "Checking relay…").into()]
            }
            _ => Vec::new(),
        }
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        if let Some(inspection) = &self.inspection {
            inspection.attempt.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcremote::conncode;

    fn targets_this_host(code: &str) -> bool {
        let (address, _) = parse_target(code).unwrap();
        let routes = build_endpoints(&address).unwrap();
        is_local_target(
            &routes,
            Some("192.0.2.10:9000".parse().unwrap()),
            Some("203.0.113.10:9001".parse().unwrap()),
            Some("rcr-relay://node.example.org:9100/0123456789abcdef0123456789abcdef"),
        )
    }

    #[test]
    fn local_compact_and_legacy_codes_match_even_with_a_different_token() {
        let token = "ABCD-EFGH-JKLM";
        let compact = conncode::encode_compact("192.0.2.10".parse().unwrap(), 9000, token).unwrap();
        let compact = compact.to_lowercase().replace('-', "");
        assert!(targets_this_host(&format!("  {compact}  ")));
        assert!(targets_this_host(&conncode::encode("192.0.2.10", 9000, token)));
    }

    #[test]
    fn direct_connection_requires_the_listening_address_and_port() {
        assert!(targets_this_host("192.0.2.10:9000 token"));
        assert!(!targets_this_host("192.0.2.11:9000 token"));
        assert!(!targets_this_host("192.0.2.10:9001 token"));
    }

    #[test]
    fn loopback_uses_the_local_listening_port() {
        for address in ["127.0.0.1", "127.0.0.2", "LOCALHOST", "[::1]", "0.0.0.0"] {
            assert!(targets_this_host(&format!("{address}:9000 token")));
            assert!(!targets_this_host(&format!("{address}:9001 token")));
        }
        let routes = build_endpoints("127.0.0.1:9000").unwrap();
        assert!(!is_local_target(&routes, None, None, None));
    }

    #[test]
    fn public_route_requires_the_mapped_address_and_port() {
        assert!(targets_this_host("203.0.113.10:9001 token"));
        assert!(!targets_this_host("203.0.113.11:9001 token"));
        assert!(!targets_this_host("203.0.113.10:9000 token"));
    }

    #[test]
    fn private_relay_requires_the_same_node_and_room() {
        let token = "fedcba9876543210fedcba9876543210";
        let room = "0123456789abcdef0123456789abcdef";
        let other_room = "00000000000000000000000000000000";
        assert!(targets_this_host(&format!("rcr-relay://Node.Example.Org:9100/{room} {token}")));
        assert!(!targets_this_host(&format!("rcr-relay://node.example.org:9100/{other_room} {token}")));
        assert!(!targets_this_host(&format!("rcr-relay://elsewhere.example.org:9100/{room} {token}")));
        assert!(!targets_this_host(&format!("relay://node.example.org:9100/{room} {token}")));
    }

    #[test]
    fn auto_checks_the_direct_route() {
        assert!(targets_this_host("auto://node.example.org:9100/room/192.0.2.10:9000 token"));
        assert!(!targets_this_host("auto://node.example.org:9100/room/192.0.2.11:9000 token"));
    }

    #[test]
    fn changing_the_code_discards_a_queued_preview() {
        let attempt = Arc::new(ConnectAttempt::default());
        let (tx, result) = mpsc::channel();
        let mut preview = Preview {
            target: Some(PreviewTarget::Node("127.0.0.1:9000".into())),
            inspection: Some(Inspection { attempt, result }),
            due: None,
            report: None,
        };
        tx.send(Report {
            host: None,
            node: Some(Status::LegacyNode),
        })
        .unwrap();
        assert!(preview.set_target(Some(PreviewTarget::Node("127.0.0.1:9100".into()))));
        preview.due = Some(Instant::now() + Duration::from_secs(5));
        assert!(!preview.poll());
        assert!(preview.lines().is_empty());
        assert!(preview.pending());
    }
    #[test]
    fn compact_and_legacy_relay_codes_select_the_same_route() {
        let room = relay::random_secret();
        let token = relay::random_secret();
        let address = format!("rcr-relay://node.example.org:9100/{room}");
        let legacy = format!("{address} {token}");
        let compact = format!("{address}/{token}");
        assert_eq!(parse_target(&compact), parse_target(&legacy));
        assert!(matches!(PreviewTarget::from_input(&compact), Some(PreviewTarget::Device(_))));
    }
}
