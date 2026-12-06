use super::*;
use crate::quic::{self, Admission, Listener, QuicTransport};
use crate::transport::TransportKind;

pub(crate) struct Lease {
    socket: UdpSocket,
    peer: SocketAddr,
    packet: Vec<u8>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.packet[MAGIC.len()] = LEAVE;
        let _ = self.socket.send_to(&self.packet, self.peer);
    }
}

impl Lease {
    fn refresh(&self) -> io::Result<()> {
        self.socket.send_to(&self.packet, self.peer).map(|_| ())
    }
}

pub fn connect(
    address: &str,
    room: &str,
    key: Option<&str>,
    host: bool,
    attempt: &ConnectAttempt,
    timeout: Duration,
    registered: impl FnOnce(Option<RelayInspection>),
) -> Result<QuicTransport, String> {
    let nonce = crate::crypto::rand_salt();
    let role = if host { HOST } else { GUEST };
    let mut claim = request(role, &nonce, room).map_err(|error| error.to_string())?;
    if host {
        let info = PeerInfo::local(quic::VERSION).encode();
        let start = HEADER + ROOM_BYTES;
        claim[start] = info.len() as u8;
        claim[start + 1..start + 1 + info.len()].copy_from_slice(&info);
    }
    let deadline = Instant::now() + timeout;
    let (peer, socket, challenge) = address
        .to_socket_addrs()
        .map_err(|error| error.to_string())?
        .find_map(|peer| {
            let socket = client_socket(peer).ok()?;
            let until = (Instant::now() + Duration::from_millis(1200)).min(deadline);
            let reply = exchange(&socket, peer, &claim, until, attempt).ok()?;
            (reply[MAGIC.len()] == CHALLENGE && reply.len() == HEADER + 32)
                .then_some((peer, socket, reply))
        })
        .ok_or("UDP 中继无响应，请检查 UDP 端口与节点版本")?;

    let cookie = &challenge[HEADER..];
    claim[MAGIC.len()] = role + 2;
    claim[CLAIM_END..CLAIM_END + 32].copy_from_slice(cookie);
    if let Some(key) = key {
        claim[CLAIM_END + 32..].copy_from_slice(&tag(key, &[b"register", cookie, room.as_bytes()]));
    }
    let lease = Arc::new(Lease {
        socket: socket.try_clone().map_err(|error| error.to_string())?,
        peer,
        packet: request(KEEPALIVE, &nonce, room).map_err(|error| error.to_string())?,
    });
    let reply =
        exchange(&socket, peer, &claim, deadline, attempt).map_err(|error| error.to_string())?;
    let mut transport = match reply[MAGIC.len()] {
        WAITING | PAIRED if host => {
            let listener = Listener::from_socket(socket).map_err(|error| error.to_string())?;
            let node = peer.to_string();
            registered(inspect(&node, None, Duration::from_millis(450), attempt).ok());
            wait_for_guest(&listener, &lease, &node, room, attempt)?
        }
        PAIRED => {
            let remaining = deadline.saturating_duration_since(Instant::now());
            QuicTransport::dial(
                socket,
                peer,
                TransportKind::Relay,
                remaining,
                attempt,
                |_| vec![0],
            )
            .map_err(|error| format!("中继 QUIC 连接失败：{error}"))?
        }
        _ => return Err("UDP 中继拒绝接入，房间未就绪或凭据无效".into()),
    };
    transport.relay_lease = Some(lease);
    Ok(transport)
}

fn wait_for_guest(
    listener: &Listener,
    lease: &Lease,
    node: &str,
    room: &str,
    attempt: &ConnectAttempt,
) -> Result<QuicTransport, String> {
    let mut refresh_at = Instant::now() + Duration::from_secs(4);
    let mut misses = 0;
    while !attempt.is_cancelled() {
        if let Some(incoming) = listener.accept(Duration::from_millis(100)) {
            if incoming.remote_address() != lease.peer {
                incoming.refuse();
                continue;
            }
            let (transport, Admission::Code) = incoming
                .establish_cancellable(TransportKind::Relay, attempt)
                .map_err(|error| error.to_string())?
            else {
                return Err("中继 QUIC 接入类型无效".into());
            };
            transport
                .bind_attempt(attempt)
                .map_err(|error| error.to_string())?;
            return Ok(transport);
        }
        if Instant::now() >= refresh_at {
            lease.refresh().map_err(|error| error.to_string())?;
            let packet = request(INSPECT, &crate::crypto::rand_salt(), room)
                .map_err(|error| error.to_string())?;
            match probe(node, &packet, Duration::from_millis(450), attempt) {
                Ok(reply) if matches!(reply.get(HEADER), Some(1 | 2)) => misses = 0,
                _ => misses += 1,
            }
            if misses == 2 {
                return Err("UDP 中继登记已失效".into());
            }
            refresh_at = Instant::now() + Duration::from_secs(4);
        }
    }
    Err("已取消连接".into())
}
