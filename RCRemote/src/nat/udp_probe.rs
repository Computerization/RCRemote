use super::canonical_endpoint;
use ring::hmac;
use std::io::{self, ErrorKind};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

const MAGIC: &[u8; 8] = b"RCRUDP01";
const PROBE: u8 = 1;
const ACK: u8 = 2;
const SESSION_START: usize = 10;
const CHALLENGE_START: usize = SESSION_START + 16;
const BODY_LEN: usize = CHALLENGE_START + 16;
const PACKET_LEN: usize = BODY_LEN + 32;
const TICK: Duration = Duration::from_millis(150);
const CANCEL_POLL: Duration = Duration::from_millis(50);
const LINGER: Duration = Duration::from_millis(450);
const MAX_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_RECEIVED: usize = 256;
const MAX_ROUNDS: usize = 27;

#[derive(Clone, Copy)]
pub enum UdpProbeRole {
    Initiator = 0,
    Responder = 1,
}

/// Parameters supplied by authenticated signaling for exactly one attempt.
/// Use a fresh attempt ID and a dedicated, unpredictable 32-byte key shared
/// only by the two authorized participants. Assign complementary roles.
pub struct UdpProbeSession<'a> {
    pub peer: SocketAddr,
    pub role: UdpProbeRole,
    pub attempt_id: [u8; 16],
    pub key: &'a [u8; 32],
}

fn packet(
    key: &hmac::Key,
    kind: u8,
    role: UdpProbeRole,
    attempt_id: &[u8; 16],
    challenge: &[u8; 16],
) -> [u8; PACKET_LEN] {
    let mut bytes = [0; PACKET_LEN];
    bytes[..MAGIC.len()].copy_from_slice(MAGIC);
    bytes[8] = kind;
    bytes[9] = role as u8;
    bytes[SESSION_START..CHALLENGE_START].copy_from_slice(attempt_id);
    bytes[CHALLENGE_START..BODY_LEN].copy_from_slice(challenge);
    let tag = hmac::sign(key, &bytes[..BODY_LEN]);
    bytes[BODY_LEN..].copy_from_slice(tag.as_ref());
    bytes
}

fn authenticated_packet(
    bytes: &[u8],
    key: &hmac::Key,
    session: &UdpProbeSession<'_>,
) -> Option<(u8, [u8; 16])> {
    if bytes.len() != PACKET_LEN
        || &bytes[..MAGIC.len()] != MAGIC
        || !matches!(bytes[8], PROBE | ACK)
        || bytes[9] != (session.role as u8 ^ 1)
        || bytes[SESSION_START..CHALLENGE_START] != session.attempt_id
        || hmac::verify(key, &bytes[..BODY_LEN], &bytes[BODY_LEN..]).is_err()
    {
        return None;
    }
    Some((bytes[8], bytes[CHALLENGE_START..BODY_LEN].try_into().ok()?))
}

/// Exchange authenticated probes with the single signaled endpoint.
///
/// Both peers call this concurrently on their existing unconnected, blocking
/// UDP sockets before starting a transport reader. Give this call exclusive
/// access to receives and socket options. It consumes datagrams during the
/// attempt, leaves the socket unconnected, and restores both timeout settings.
/// Success establishes recent bidirectional UDP reachability for this attempt.
/// The subsequent transport still needs its own authentication.
pub fn probe_udp_peer(
    socket: &UdpSocket,
    session: &UdpProbeSession<'_>,
    timeout: Duration,
) -> io::Result<SocketAddr> {
    session.probe_cancellable(socket, timeout, || false)
}

impl UdpProbeSession<'_> {
    /// Like [`probe_udp_peer`], with cooperative cancellation. The predicate
    /// should return quickly. Cancellation returns `ErrorKind::Interrupted`
    /// after restoring socket options.
    pub fn probe_cancellable(
        &self,
        socket: &UdpSocket,
        timeout: Duration,
        cancelled: impl Fn() -> bool,
    ) -> io::Result<SocketAddr> {
        if cancelled() {
            return Err(ErrorKind::Interrupted.into());
        }
        let expected_peer = canonical_endpoint(self.peer);
        let peer_ip = expected_peer.ip();
        if !(LINGER..=MAX_TIMEOUT).contains(&timeout)
            || expected_peer.port() == 0
            || peer_ip.is_unspecified()
            || peer_ip.is_multicast()
            || matches!(peer_ip, IpAddr::V4(ip) if ip.is_broadcast())
            || socket.peer_addr().is_ok()
            || canonical_endpoint(socket.local_addr()?) == expected_peer
        {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "invalid UDP probe parameters",
            ));
        }

        let mut local_challenge = [0; 16];
        getrandom::getrandom(&mut local_challenge)
            .map_err(|e| io::Error::other(format!("cannot generate UDP probe challenge: {e}")))?;
        let key = hmac::Key::new(hmac::HMAC_SHA256, self.key);
        let read_timeout = socket.read_timeout()?;
        let write_timeout = socket.write_timeout()?;

        let result = exchange(
            socket,
            self,
            expected_peer,
            &key,
            &local_challenge,
            timeout,
            &cancelled,
        );
        let read_restored = socket.set_read_timeout(read_timeout);
        let write_restored = socket.set_write_timeout(write_timeout);
        read_restored.and(write_restored)?;
        result.map(|()| self.peer)
    }
}

fn exchange(
    socket: &UdpSocket,
    session: &UdpProbeSession<'_>,
    expected_peer: SocketAddr,
    key: &hmac::Key,
    local_challenge: &[u8; 16],
    timeout: Duration,
    cancelled: &dyn Fn() -> bool,
) -> io::Result<()> {
    let start = Instant::now();
    let deadline = start + timeout;
    let probe = packet(
        key,
        PROBE,
        session.role,
        &session.attempt_id,
        local_challenge,
    );
    let mut reply = None;
    let mut replied = false;
    let mut acknowledged = false;
    let mut success_deadline = None;
    let mut next_tick = start;
    let mut rounds = 0;
    let mut received = 0;
    let mut buffer = [0; PACKET_LEN + 1];

    loop {
        if cancelled() {
            return Err(ErrorKind::Interrupted.into());
        }
        let now = Instant::now();
        // Count an authenticated ACK even when it was the last datagram in
        // the receive budget or arrived just before the attempt deadline.
        if replied && acknowledged && success_deadline.is_none() {
            success_deadline = Some(deadline.min(now + LINGER));
        }
        let finish = success_deadline.unwrap_or(deadline);
        if now >= finish || received == MAX_RECEIVED {
            if success_deadline.is_some() {
                return Ok(());
            }
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "UDP probe did not confirm the peer",
            ));
        }

        if rounds < MAX_ROUNDS && now >= next_tick {
            rounds += 1;
            next_tick = now + TICK;
            send(socket, &probe, session.peer, finish)?;
            if let Some(ack) = &reply {
                replied |= send(socket, ack, session.peer, finish)?;
            }
        }
        if replied && acknowledged && success_deadline.is_none() {
            continue;
        }

        let finish = success_deadline.unwrap_or(deadline);
        let wake = if rounds < MAX_ROUNDS {
            finish.min(next_tick)
        } else {
            finish
        };
        let wait = wake.saturating_duration_since(Instant::now());
        if wait.is_zero() {
            continue;
        }
        socket.set_read_timeout(Some(wait.min(CANCEL_POLL).max(Duration::from_millis(1))))?;
        match socket.recv_from(&mut buffer) {
            Ok((length, source)) => {
                received += 1;
                if Instant::now() >= finish || canonical_endpoint(source) != expected_peer {
                    continue;
                }
                match authenticated_packet(&buffer[..length], key, session) {
                    Some((PROBE, challenge))
                        if reply.is_none() && &challenge != local_challenge =>
                    {
                        // Pin the first authorized peer challenge for this one-shot attempt.
                        reply = Some(packet(
                            key,
                            ACK,
                            session.role,
                            &session.attempt_id,
                            &challenge,
                        ));
                    }
                    Some((ACK, challenge)) if &challenge == local_challenge => acknowledged = true,
                    _ => {}
                }
            }
            Err(e) if e.raw_os_error() == Some(10040) && cfg!(windows) => {
                // Windows reports an oversized datagram instead of truncating.
                received += 1;
            }
            Err(e) if retryable(&e) => {}
            Err(e) => return Err(e),
        }
    }
}

fn send(
    socket: &UdpSocket,
    bytes: &[u8; PACKET_LEN],
    peer: SocketAddr,
    deadline: Instant,
) -> io::Result<bool> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Ok(false);
    }
    socket.set_write_timeout(Some(
        remaining.min(CANCEL_POLL).max(Duration::from_millis(1)),
    ))?;
    match socket.send_to(bytes, peer) {
        Ok(size) if size == bytes.len() => Ok(true),
        Ok(_) => Err(io::Error::new(
            ErrorKind::WriteZero,
            "incomplete UDP probe send",
        )),
        Err(e) if retryable(&e) => Ok(false),
        Err(e) => Err(e),
    }
}

fn retryable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::Interrupted
            | ErrorKind::WouldBlock
            | ErrorKind::TimedOut
            | ErrorKind::ConnectionRefused
            | ErrorKind::ConnectionReset
    )
}
