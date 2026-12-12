use super::ForwardMetrics;
use super::{client_socket, request, tag, CLAIM_END, CONTROL_RETRY, HEADER, HEALTH, MAGIC, STATUS};
use crate::relay::ManagedHealth;
use std::io;
use std::net::{SocketAddr, ToSocketAddrs};
use std::time::{Duration, Instant};

const ADDRESS_TIMEOUT: Duration = Duration::from_millis(450);

// Legacy relays authenticate only the nonce. Mirror the padding flag in its
// first four bytes so flipping padding alone cannot opt a legacy probe in.
// The remaining 96 bits are random per transmission.
const OPT_IN: &[u8; 4] = b"FM01";
const FLAG: usize = CLAIM_END + 32;
const EXTENSION: &[u8; 4] = b"\xffFM\x01"; // 0xff cannot occur in a UTF-8 version.

fn health_request(key: &str) -> io::Result<([u8; 16], Vec<u8>)> {
    let mut nonce = crate::crypto::rand_salt();
    nonce[..OPT_IN.len()].copy_from_slice(OPT_IN);
    let mut packet = request(HEALTH, &nonce, "")?;
    packet[CLAIM_END..FLAG].copy_from_slice(&tag(key, &[b"health check", &nonce]));
    packet[FLAG..FLAG + OPT_IN.len()].copy_from_slice(OPT_IN);
    Ok((nonce, packet))
}

/// Called after HEALTH authentication, before signing the entire STATUS body.
pub(super) fn append_metrics(packet: &[u8], reply: &mut Vec<u8>, metrics: ForwardMetrics) {
    if packet.get(FLAG..FLAG + OPT_IN.len()) != Some(OPT_IN.as_slice())
        || !packet[MAGIC.len() + 1..HEADER].starts_with(OPT_IN)
    {
        return;
    }
    reply.extend_from_slice(EXTENSION);
    for value in [
        metrics.pps,
        metrics.queue_us,
        metrics.cpu_pct,
        metrics.drops_ppm,
    ] {
        reply.extend_from_slice(&value.to_be_bytes());
    }
    for value in [metrics.kernel_drops, metrics.send_errors, metrics.limited] {
        reply.extend_from_slice(&value.to_be_bytes());
    }
}

fn decode_metrics(extension: &[u8]) -> Option<ForwardMetrics> {
    let data: &[u8; 40] = extension.strip_prefix(EXTENSION)?.try_into().ok()?;
    let small = |i: usize| u32::from_be_bytes(data[i..i + 4].try_into().unwrap());
    let large = |i: usize| u64::from_be_bytes(data[i..i + 8].try_into().unwrap());
    Some(ForwardMetrics {
        pps: small(0),
        queue_us: small(4),
        cpu_pct: small(8),
        drops_ppm: small(12),
        kernel_drops: large(16),
        send_errors: large(24),
        limited: large(32),
    })
}

pub struct ManagedProbe {
    pub health: ManagedHealth,
    pub metrics: Option<super::ForwardMetrics>,
    pub rtt: Duration,
    pub received_at: Instant,
}

pub fn probe_managed(address: &str, key: &str, timeout: Duration) -> io::Result<ManagedHealth> {
    probe_managed_timed(address, key, timeout).map(|probe| probe.health)
}

/// Measures one authenticated UDP round trip, excluding lookup and address fallback.
pub fn probe_managed_timed(
    address: &str,
    key: &str,
    timeout: Duration,
) -> io::Result<ManagedProbe> {
    let deadline = Instant::now() + timeout;
    let mut error = io::ErrorKind::TimedOut.into();
    for peer in address.to_socket_addrs()? {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        match probe_peer(peer, key, (now + ADDRESS_TIMEOUT).min(deadline)) {
            Ok(probe) => return Ok(probe),
            Err(failed) => error = failed,
        }
    }
    Err(error)
}

fn probe_peer(peer: SocketAddr, key: &str, deadline: Instant) -> io::Result<ManagedProbe> {
    let socket = client_socket(peer)?;
    socket.connect(peer)?;
    let mut buffer = [0; 65_536];
    let mut previous = None;
    loop {
        // Time replies against the nonce of the datagram that produced them.
        let (nonce, packet) = health_request(key)?;
        let sent_at = Instant::now();
        if sent_at >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let retry_at = (sent_at + CONTROL_RETRY).min(deadline);
        socket.send(&packet)?;
        loop {
            let remaining = retry_at.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            socket.set_read_timeout(Some(remaining))?;
            match socket.recv(&mut buffer) {
                Ok(size) => {
                    let received_at = Instant::now();
                    if received_at >= deadline {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                    let response = std::iter::once((nonce, sent_at)).chain(previous).find_map(
                        |(nonce, sent_at)| {
                            decode_health(&buffer[..size], key, &nonce)
                                .map(|health| (health, sent_at))
                        },
                    );
                    if let Some(((health, metrics), sent_at)) = response {
                        return Ok(ManagedProbe {
                            health,
                            metrics,
                            rtt: received_at.duration_since(sent_at),
                            received_at,
                        });
                    }
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::Interrupted
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::WouldBlock
                    ) =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            }
        }
        previous = Some((nonce, sent_at));
    }
}

fn decode_health(
    reply: &[u8],
    key: &str,
    nonce: &[u8; 16],
) -> Option<(ManagedHealth, Option<ForwardMetrics>)> {
    let end = reply
        .len()
        .checked_sub(32)
        .filter(|&end| end > HEADER + 12)?;
    if !reply.starts_with(MAGIC)
        || reply[MAGIC.len()] != STATUS
        || &reply[MAGIC.len() + 1..HEADER] != nonce
        || !crate::crypto::ct_eq(&tag(key, &[b"health result", &reply[..end]]), &reply[end..])
    {
        return None;
    }
    let number = |offset| {
        u32::from_be_bytes(
            reply[HEADER + offset..HEADER + offset + 4]
                .try_into()
                .unwrap(),
        ) as usize
    };
    let tail = &reply[HEADER + 12..end];
    let (version, metrics) = match tail.iter().position(|&b| b == EXTENSION[0]) {
        Some(0) => return None,
        Some(i) => (&tail[..i], Some(decode_metrics(&tail[i..])?)),
        None => (tail, None),
    };
    Some((
        ManagedHealth {
            capacity: number(0),
            active: number(4),
            waiting: number(8),
            version: std::str::from_utf8(version).ok()?.to_owned(),
        },
        metrics,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::udp_relay::{response, REQUEST};
    use std::net::UdpSocket;
    use std::thread;

    fn health_reply(nonce: &[u8], key: &str, capacity: u32) -> Vec<u8> {
        let mut reply = response(STATUS, nonce);
        for count in [capacity, 0, 0] {
            reply.extend_from_slice(&count.to_be_bytes());
        }
        reply.extend_from_slice(b"1.8.12");
        reply.extend_from_slice(&tag(key, &[b"health result", &reply]));
        reply
    }

    #[test]
    fn metrics_require_opt_in_and_are_covered_by_reply_mac() {
        let key = "test";
        let (nonce, packet) = health_request(key).unwrap();
        assert_eq!(packet.len(), REQUEST);
        assert_eq!(
            &packet[CLAIM_END..FLAG],
            &tag(key, &[b"health check", &nonce])
        );
        let metrics = ForwardMetrics {
            pps: 123,
            queue_us: 456,
            cpu_pct: 78,
            drops_ppm: 900,
            kernel_drops: 1 << 40,
            send_errors: u64::MAX,
            limited: 3,
        };
        let mut reply = health_reply(&nonce, key, 200);
        reply.truncate(reply.len() - 32);
        let legacy = reply.clone();
        let mut old = packet.clone();
        old[FLAG..].fill(0);
        append_metrics(&old, &mut reply, metrics);
        assert_eq!(reply, legacy);
        append_metrics(&packet, &mut reply, metrics);
        reply.extend_from_slice(&tag(key, &[b"health result", &reply]));
        let (health, sample) = decode_health(&reply, key, &nonce).unwrap();
        assert_eq!(health.version, "1.8.12");
        assert_eq!(sample, Some(metrics));
        reply[legacy.len() + 4] ^= 1;
        assert!(decode_health(&reply, key, &nonce).is_none());
        reply.truncate(reply.len() - 33);
        reply.extend_from_slice(&tag(key, &[b"health result", &reply]));
        assert!(decode_health(&reply, key, &nonce).is_none());
    }

    #[test]
    fn probe_reports_no_sample_from_forged_or_unexpected_source() {
        let key = crate::relay::random_secret();
        let relay = UdpSocket::bind("127.0.0.1:0").unwrap();
        relay
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let peer = relay.local_addr().unwrap();
        let rogue = UdpSocket::bind("127.0.0.1:0").unwrap();
        thread::scope(|scope| {
            scope.spawn(|| {
                let mut packet = [0; REQUEST];
                let (_, hub) = relay.recv_from(&mut packet).unwrap();
                let nonce = &packet[MAGIC.len() + 1..HEADER];
                relay
                    .send_to(&health_reply(nonce, "wrong key", 200), hub)
                    .unwrap();
                let mut replay_nonce = nonce.to_vec();
                replay_nonce[0] ^= 1;
                relay
                    .send_to(&health_reply(&replay_nonce, &key, 200), hub)
                    .unwrap();
                rogue.send_to(&health_reply(nonce, &key, 200), hub).unwrap();
            });
            assert!(
                probe_managed_timed(&peer.to_string(), &key, Duration::from_millis(200)).is_err()
            );
        });
    }

    #[test]
    fn response_after_retry_is_timed_from_its_own_datagram() {
        let key = crate::relay::random_secret();
        let relay = UdpSocket::bind("127.0.0.1:0").unwrap();
        relay
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let peer = relay.local_addr().unwrap();
        thread::scope(|scope| {
            scope.spawn(|| {
                let mut packets = [[0; REQUEST]; 2];
                let (_, hub) = relay.recv_from(&mut packets[0]).unwrap();
                let (_, retry_hub) = relay.recv_from(&mut packets[1]).unwrap();
                assert_eq!(hub, retry_hub);
                let [first, retry] = packets
                    .each_ref()
                    .map(|packet| &packet[MAGIC.len() + 1..HEADER]);
                assert_ne!(first, retry);
                relay.send_to(&health_reply(first, &key, 200), hub).unwrap();
            });
            let probe = probe_peer(peer, &key, Instant::now() + Duration::from_secs(2)).unwrap();
            assert_eq!(probe.health.capacity, 200);
            assert!(probe.metrics.is_none());
            assert!(probe.rtt >= CONTROL_RETRY);
        });
    }
}
