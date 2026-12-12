//! Offer-scoped IPv4 rendezvous. The Hub never receives the ECDH session token.
use rcremote::nat::{self, UdpProbeRole, UdpProbeSession};
use reqwest::blocking::RequestBuilder;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io::Read,
    net::{SocketAddr, SocketAddrV4, ToSocketAddrs, UdpSocket},
    sync::{Arc, LazyLock, Mutex, Weak},
    time::{Duration, Instant},
};

// Dial crosses the GUI queue. Keep HTTP credentials out of the wire model and
// let cancellation of the owning Hub job invalidate any unclaimed request.
type Ticket = Mutex<Option<RequestBuilder>>;
static REQUESTS: LazyLock<Mutex<HashMap<[u8; 32], Weak<Ticket>>>> = LazyLock::new(Default::default);
pub(super) struct Permit {
    key: [u8; 32],
    ticket: Arc<Ticket>,
}
impl Permit {
    pub fn new(token: &str, request: RequestBuilder) -> Self {
        let key = Sha256::digest(token).into();
        let ticket = Arc::new(Mutex::new(Some(request)));
        REQUESTS
            .lock()
            .unwrap()
            .insert(key, Arc::downgrade(&ticket));
        Self { key, ticket }
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        let mut requests = REQUESTS.lock().unwrap();
        if requests
            .get(&self.key)
            .is_some_and(|r| r.ptr_eq(&Arc::downgrade(&self.ticket)))
        {
            requests.remove(&self.key);
        }
    }
}
pub(crate) fn take(token: &str) -> Option<RequestBuilder> {
    let key: [u8; 32] = Sha256::digest(token).into();
    let ticket = REQUESTS.lock().unwrap().remove(&key)?.upgrade()?;
    let request = ticket.lock().unwrap().take();
    request
}

pub(super) fn enabled() -> bool {
    std::env::var_os("RCR_STUN_SERVER").is_none_or(|s| !s.to_string_lossy().trim().is_empty())
}

fn public(peer: SocketAddrV4) -> bool {
    let ip = peer.ip();
    peer.port() >= 1024
        && !ip.is_private()
        && !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_documentation()
        && !matches!(
            ip.octets(),
            [0 | 224..=255, ..] | [100, 64..=127, ..] | [198, 18 | 19, ..] | [192, 0, 0, _]
        )
}

#[derive(serde::Deserialize)]
struct Reply {
    peer: Option<SocketAddrV4>,
}

pub(super) fn rendezvous(
    request: RequestBuilder,
    id: &str,
    token: &str,
    role: UdpProbeRole,
    cancelled: impl Fn() -> bool,
) -> Option<(UdpSocket, SocketAddr)> {
    if cancelled() || !rcremote::relay::valid_secret(id) {
        return None;
    }
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    // Optional operator override. Use only the local configuration, never a
    // host/port supplied by another desktop or an untrusted Hub response.
    let servers = match std::env::var("RCR_STUN_SERVER") {
        Ok(value) if value.trim().is_empty() => return None,
        Ok(value) => vec![value],
        Err(_) => vec![
            nat::DEFAULT_STUN[0].to_owned(),
            nat::DEFAULT_STUN[4].to_owned(),
        ],
    };
    // DNS lookup must not hold up relay fallback. Only use the original
    // socket for STUN, probing, and the subsequent QUIC handshake.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for name in servers {
            if let Ok(mut addresses) = name.to_socket_addrs() {
                if let Some(server) =
                    addresses.find(|s| matches!(s,SocketAddr::V4(v) if public(*v)))
                {
                    if tx.send(server).is_err() {
                        break;
                    }
                }
            }
        }
    });
    let deadline = Instant::now() + Duration::from_millis(1450);
    let address = loop {
        let server = rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .ok()?;
        if cancelled() {
            return None;
        }
        let wait = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(620));
        if wait.is_zero() {
            return None;
        }
        if let Ok(SocketAddr::V4(addr)) = nat::stun_query_on_socket(&socket, server, wait) {
            break addr;
        }
    };
    if !public(address) {
        return None;
    }
    let limit = Instant::now()
        + match role {
            UdpProbeRole::Initiator => Duration::from_secs(2),
            UdpProbeRole::Responder => Duration::from_secs(7),
        };
    let peer = loop {
        if cancelled() || Instant::now() >= limit {
            return None;
        }
        let response = request
            .try_clone()?
            .timeout(Duration::from_millis(1100))
            .json(&serde_json::json!({"id":id,"address":address}))
            .send()
            .ok()?;
        // The first host registration may race the Ready heartbeat. Retry
        // only that narrow case, never authentication or policy denials.
        if response.status() == reqwest::StatusCode::NOT_FOUND
            && matches!(role, UdpProbeRole::Responder)
            && limit.saturating_duration_since(Instant::now()) > Duration::from_secs(5)
        {
            std::thread::sleep(Duration::from_millis(200));
            continue;
        }
        if !response.status().is_success() {
            return None;
        }
        let reply: Reply = serde_json::from_reader(response.take(512)).ok()?;
        if let Some(peer) = reply.peer {
            break peer;
        }
        std::thread::sleep(Duration::from_millis(300));
    };
    if !public(peer) || peer == address || cancelled() {
        return None;
    }
    let key: [u8; 32] = Sha256::new()
        .chain_update(b"RCRemote UDP candidate v1\0")
        .chain_update(token)
        .chain_update(id)
        .finalize()
        .into();
    let attempt_id = Sha256::digest(id)[..16].try_into().ok()?;
    let session = UdpProbeSession {
        role,
        peer: peer.into(),
        key: &key,
        attempt_id,
    };
    let peer = session
        .probe_cancellable(&socket, Duration::from_millis(1850), &cancelled)
        .ok()?;
    (!cancelled()).then_some((socket, peer))
}

pub(crate) fn dial(
    id: &str,
    token: &str,
    attempt: &rcremote::transport::ConnectAttempt,
) -> Option<rcremote::quic::QuicTransport> {
    let (socket, peer) = rendezvous(take(token)?, id, token, UdpProbeRole::Initiator, || {
        attempt.is_cancelled()
    })?;
    rcremote::quic::QuicTransport::connect_organization_on(socket, peer, id, token, attempt).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn candidate_tickets_are_single_use_and_revoked_on_job_drop() {
        let http = reqwest::blocking::Client::new();
        let request = || http.post("http://127.0.0.1:1/direct-candidate");
        let old = Permit::new("fixture-first", request());
        let current = Permit::new("fixture-first", request());
        drop(old);
        assert!(take("fixture-first").is_some());
        assert!(take("fixture-first").is_none());
        drop(current);
        let unused = Permit::new("fixture-second", request());
        drop(unused);
        assert!(take("fixture-second").is_none());
    }

    #[test]
    fn candidate_rejects_local_special_and_privileged_endpoints() {
        for value in [
            "127.0.0.1:4444",
            "10.1.2.3:3478",
            "100.64.0.1:3000",
            "169.254.1.2:9876",
            "192.0.2.2:8888",
            "239.1.1.1:1300",
            "8.8.8.8:53",
        ] {
            assert!(!public(value.parse().unwrap()), "{value}");
        }
        assert!(public("8.8.8.8:40000".parse().unwrap()));
    }
}
