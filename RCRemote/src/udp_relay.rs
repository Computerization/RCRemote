//! Authenticated room admission and end-to-end forwarding of QUIC UDP packets.

use crate::peer::PeerInfo;
use crate::proto::{Reader, Writer};
use crate::relay::{self, RelayInspection, WaitingHost};
use crate::transport::ConnectAttempt;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::cell::RefCell;
use std::collections::HashMap;
use std::io;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAGIC: &[u8; 6] = b"\0RCRU\x02";
const HOST: u8 = 1;
const GUEST: u8 = 2;
const REGISTER: u8 = 3;
const JOIN: u8 = 4;
const INSPECT: u8 = 5;
const HEALTH: u8 = 6;
const KEEPALIVE: u8 = 7;
const LEAVE: u8 = 8;
const CHALLENGE: u8 = 10;
const WAITING: u8 = 11;
const PAIRED: u8 = 12;
const DENIED: u8 = 13;
const STATUS: u8 = 14;
const ROOM_BYTES: usize = 64;
const HEADER: usize = MAGIC.len() + 1 + 16;
const CLAIM_END: usize = HEADER + ROOM_BYTES + 1 + 36;
const REQUEST: usize = CLAIM_END + 64;
const ROOM_IDLE: Duration = Duration::from_secs(24);
const CONTROL_RETRY: Duration = Duration::from_millis(350);
const REVERSE_SHARE: f64 = 0.05;
const REVERSE_BURST_BYTES: f64 = 6_000.0;
pub const VERSION: u16 = 3;

mod forwarding;
#[cfg(target_os = "linux")]
mod linux;
mod managed_probe;
mod metrics;
#[cfg(target_os = "linux")]
mod shards;
pub use managed_probe::{probe_managed, probe_managed_timed, ManagedProbe};
pub use metrics::ForwardMetrics;

#[cfg(feature = "quic")]
mod connect;
#[cfg(feature = "quic")]
pub use connect::connect;
#[cfg(feature = "quic")]
pub(crate) use connect::Lease;

fn client_socket(peer: SocketAddr) -> io::Result<UdpSocket> {
    UdpSocket::bind(if peer.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    })
}

fn tag(key: &str, values: &[&[u8]]) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key.as_bytes()).expect("HMAC key");
    mac.update(b"RCRemote UDP relay v2\0");
    for value in values {
        mac.update(value);
    }
    mac.finalize().into_bytes().into()
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Peer {
    addr: SocketAddr,
    nonce: [u8; 16],
}

struct Room {
    host: Peer,
    announcement: PeerInfo,
    guest: Option<Peer>,
    last: Instant,
    limiter: Option<RoomLimiter>,
}

struct RoomLimiter {
    bytes_per_second: f64,
    capacity: f64,
    budget: f64,
    protected: f64,
    last: Instant,
}

impl RoomLimiter {
    fn new(kbps: u32, now: Instant) -> Self {
        let bytes_per_second = f64::from(kbps) * 125.0;
        Self {
            bytes_per_second,
            // Keep the same room-wide rate and burst as the previous bucket.
            capacity: (bytes_per_second * 0.4).max(256.0 * 1024.0),
            budget: 0.0,
            protected: 0.0,
            last: now,
        }
    }

    #[cfg(test)]
    fn take(&mut self, bytes: usize, from_host: bool, now: Instant) -> bool {
        self.take_bounded(bytes, from_host, now, 400)
    }

    fn take_bounded(&mut self, bytes: usize, from_host: bool, now: Instant, burst_ms: u32) -> bool {
        let refill = now.saturating_duration_since(self.last).as_secs_f64() * self.bytes_per_second;
        self.last = now;
        let capacity = self
            .capacity
            .min((self.bytes_per_second * f64::from(burst_ms) / 1000.0).max(256.0 * 1024.0));
        self.budget = (self.budget + refill).min(capacity);
        // The protected bytes are part of the total. Once the reserve fills,
        // unused reverse credit stays available to either direction.
        self.protected = (self.protected + refill * REVERSE_SHARE)
            .min(REVERSE_BURST_BYTES)
            .min(self.budget);
        let available = if from_host {
            self.budget - self.protected
        } else {
            self.budget
        };
        let bytes = bytes as f64;
        if bytes > available {
            return false;
        }
        self.budget -= bytes;
        if !from_host {
            self.protected = (self.protected - bytes).max(0.0);
        }
        true
    }
}

struct Node {
    key: Option<String>,
    managed: bool,
    paused: bool,
    cookie_key: String,
    capacity: usize,
    // Both indexes reference the same object; mutation stays on the admission thread.
    rooms: HashMap<String, Rc<RefCell<Room>>>,
    peers: HashMap<SocketAddr, Rc<RefCell<Room>>>,
    counters: metrics::Counters,
    tuning: forwarding::Tuning,
}

impl Node {
    fn cookie(&self, source: SocketAddr, role: u8, data: &[u8], time_bucket: u64) -> [u8; 32] {
        tag(
            &self.cookie_key,
            &[
                source.to_string().as_bytes(),
                &[role],
                data,
                &time_bucket.to_be_bytes(),
            ],
        )
    }

    fn remove(&mut self, id: &str) {
        if let Some(room) = self.rooms.remove(id) {
            let room = room.borrow();
            self.peers.remove(&room.host.addr);
            if let Some(guest) = room.guest {
                self.peers.remove(&guest.addr);
            }
        }
    }

    fn prune(&mut self) {
        let expired: Vec<_> = self
            .rooms
            .iter()
            .filter(|(_, room)| room.borrow().last.elapsed() >= ROOM_IDLE)
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            self.remove(&id);
        }
    }

    fn is_idle_for_update(&self) -> bool {
        if self.managed {
            self.rooms.is_empty()
        } else {
            self.rooms
                .values()
                .all(|room| room.borrow().guest.is_none())
        }
    }

    fn route(
        &self,
        source: SocketAddr,
        len: usize,
        now: Instant,
        limited: &mut usize,
    ) -> Option<(SocketAddr, u16)> {
        let mut room = self.peers.get(&source)?.borrow_mut();
        let guest = room.guest?;
        let host = room.host.addr;
        let from_host = source == host;
        if let Some(limiter) = room.limiter.as_mut() {
            if !limiter.take_bounded(len, from_host, now, self.tuning.burst_ms) {
                *limited += 1;
                return None;
            }
        }
        room.last = now;
        Some((if from_host { guest.addr } else { host }, host.port()))
    }

    fn control(&mut self, peer: SocketAddr, packet: &[u8]) -> Option<Vec<u8>> {
        if packet.len() != REQUEST {
            return None;
        }
        let command = packet[MAGIC.len()];
        let nonce = &packet[MAGIC.len() + 1..HEADER];
        let source = Peer {
            addr: peer,
            nonce: nonce.try_into().ok()?,
        };
        let room_end = HEADER + ROOM_BYTES;
        let room = std::str::from_utf8(&packet[HEADER..room_end])
            .ok()?
            .trim_end_matches('\0');
        let mut reply = response(STATUS, nonce);
        if command == INSPECT {
            let entry = self.rooms.get(room);
            let waiting = entry.filter(|room| room.borrow().guest.is_none());
            let mut status = Writer::new();
            status.u8(if waiting.is_some() {
                1
            } else if entry.is_some() {
                2
            } else {
                0
            });
            for info in std::iter::once(PeerInfo::local(VERSION))
                .chain(waiting.map(|room| room.borrow().announcement.clone()))
            {
                status
                    .u16(info.protocol)
                    .str(info.version.as_deref().unwrap_or(""));
            }
            reply.extend(status.finish());
            return Some(reply);
        }
        if command == HEALTH {
            let key = self.key.as_deref().filter(|_| self.managed)?;
            if !crate::crypto::ct_eq(
                &tag(key, &[b"health check", nonce]),
                &packet[CLAIM_END..CLAIM_END + 32],
            ) {
                return None;
            }
            let active = self
                .rooms
                .values()
                .filter(|room| room.borrow().guest.is_some())
                .count();
            for number in [
                self.capacity,
                active,
                self.rooms.len().saturating_sub(active),
            ] {
                reply.extend_from_slice(&(number as u32).to_be_bytes());
            }
            reply.extend_from_slice(crate::VERSION_STR.as_bytes());
            managed_probe::append_metrics(packet, &mut reply, self.counters.snapshot());
            reply.extend_from_slice(&tag(key, &[b"health result", &reply]));
            return Some(reply);
        }
        let room_ok = !room.is_empty()
            && room
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte));
        if !room_ok || (self.key.is_some() && !relay::valid_secret(room)) {
            return None;
        }
        if matches!(command, KEEPALIVE | LEAVE) {
            let mut entry = self.rooms.get(room)?.borrow_mut();
            if entry.host == source {
                if command == LEAVE {
                    drop(entry);
                    self.remove(room);
                } else {
                    entry.last = Instant::now();
                }
            } else if command == LEAVE && entry.guest == Some(source) {
                entry.guest = None;
                self.peers.remove(&source.addr);
            }
            return None;
        }
        let epoch = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs() / 30;
        let claim = &packet[MAGIC.len() + 1..CLAIM_END];
        let (status, body) = match command {
            HOST | GUEST => (CHALLENGE, self.cookie(peer, command, claim, epoch).to_vec()),
            REGISTER | JOIN => {
                let cookie = &packet[CLAIM_END..CLAIM_END + 32];
                if ![epoch, epoch.saturating_sub(1)].into_iter().any(|epoch| {
                    crate::crypto::ct_eq(&self.cookie(peer, command - 2, claim, epoch), cookie)
                }) {
                    return None;
                }
                if self.paused {
                    return Some(response(DENIED, nonce));
                }
                let proof = &packet[CLAIM_END + 32..];
                let status = if command == REGISTER {
                    let size = usize::from(packet[room_end]);
                    let info =
                        PeerInfo::decode(packet.get(room_end + 1..room_end + 1 + size)?).ok()?;
                    if size > 36 {
                        return None;
                    }
                    self.register(room, source, info, cookie, proof)
                } else {
                    self.join(room, source)
                };
                (status, Vec::new())
            }
            _ => return None,
        };
        let mut reply = response(status, nonce);
        reply.extend_from_slice(&body);
        Some(reply)
    }

    fn register(
        &mut self,
        id: &str,
        peer: Peer,
        announcement: PeerInfo,
        cookie: &[u8],
        proof: &[u8],
    ) -> u8 {
        let cap = if self.managed {
            let Some(cap) = relay::reservation_rate(id).filter(|_| relay::reservation_is_live(id))
            else {
                return DENIED;
            };
            let key = relay::reservation_key(self.key.as_deref().unwrap(), id);
            if !crate::crypto::ct_eq(&tag(&key, &[b"register", cookie, id.as_bytes()]), proof) {
                return DENIED;
            }
            Some(cap)
        } else {
            if let Some(key) = &self.key {
                if !crate::crypto::ct_eq(&tag(key, &[b"register", cookie, id.as_bytes()]), proof) {
                    return DENIED;
                }
            }
            None
        };
        if let Some(cell) = self.rooms.get(id).filter(|room| room.borrow().host == peer) {
            let mut room = cell.borrow_mut();
            room.last = Instant::now();
            return if room.guest.is_some() {
                PAIRED
            } else {
                WAITING
            };
        }
        if self
            .peers
            .get(&peer.addr)
            .is_some_and(|room| !self.rooms.get(id).is_some_and(|old| Rc::ptr_eq(room, old)))
            || (!self.rooms.contains_key(id) && self.rooms.len() >= self.capacity)
        {
            return DENIED;
        }
        self.remove(id);
        let now = Instant::now();
        let room = Rc::new(RefCell::new(Room {
            host: peer,
            announcement,
            guest: None,
            last: now,
            limiter: cap.map(|kbps| RoomLimiter::new(kbps, now)),
        }));
        self.peers.insert(peer.addr, room.clone());
        self.rooms.insert(id.into(), room);
        WAITING
    }

    fn join(&mut self, id: &str, peer: Peer) -> u8 {
        let Some(cell) = self.rooms.get(id) else {
            return DENIED;
        };
        let mut room = cell.borrow_mut();
        if room.guest == Some(peer) {
            return PAIRED;
        }
        if room.guest.is_some() || self.peers.contains_key(&peer.addr) {
            return DENIED;
        }
        room.guest = Some(peer);
        room.last = Instant::now();
        self.peers.insert(peer.addr, cell.clone());
        PAIRED
    }
}

fn response(command: u8, nonce: &[u8]) -> Vec<u8> {
    [MAGIC.as_slice(), &[command], nonce].concat()
}

enum UpdateCommand {
    TryPause {
        require_idle: bool,
        reply: mpsc::Sender<bool>,
    },
    IsIdle(mpsc::Sender<bool>),
    Resume,
}

pub struct Service {
    port: u16,
    stop: Arc<AtomicBool>,
    updates: mpsc::Sender<UpdateCommand>,
    worker: Option<JoinHandle<()>>,
}

/// Holds relay admission closed until dropped.
#[must_use = "relay admission resumes when the guard is dropped"]
pub struct UpdatePause<'a> {
    service: &'a Service,
}

impl UpdatePause<'_> {
    /// Checks the room state while registration and joining are paused.
    pub fn is_idle(&self) -> bool {
        let (reply, result) = mpsc::channel();
        self.service
            .updates
            .send(UpdateCommand::IsIdle(reply))
            .is_ok()
            && result.recv().unwrap_or(false)
    }
}

impl Drop for UpdatePause<'_> {
    fn drop(&mut self) {
        let _ = self.service.updates.send(UpdateCommand::Resume);
    }
}

impl Service {
    pub fn start(port: u16, key: String) -> Result<Self, String> {
        Self::start_with_options(port, Some(key), 64, false)
    }

    pub fn start_with_options(
        port: u16,
        key: Option<String>,
        capacity: usize,
        managed: bool,
    ) -> Result<Self, String> {
        Self::start_at(
            std::net::Ipv4Addr::UNSPECIFIED,
            port,
            key,
            capacity,
            managed,
        )
    }

    /// Run an isolated managed relay for local diagnostics, never on the LAN.
    pub fn loopback(key: String) -> Result<Self, String> {
        Self::start_at(std::net::Ipv4Addr::LOCALHOST, 0, Some(key), 1, true)
    }

    fn start_at(
        ip: std::net::Ipv4Addr,
        port: u16,
        key: Option<String>,
        capacity: usize,
        managed: bool,
    ) -> Result<Self, String> {
        if key.as_ref().is_some_and(|key| !relay::valid_secret(key))
            || managed && key.is_none()
            || capacity == 0
        {
            return Err("UDP 中继密钥或容量无效".into());
        }
        let socket = UdpSocket::bind((ip, port)).map_err(|error| error.to_string())?;
        let port = socket
            .local_addr()
            .map_err(|error| error.to_string())?
            .port();
        socket
            .set_read_timeout(Some(Duration::from_millis(100)))
            .map_err(|error| error.to_string())?;
        socket
            .set_write_timeout(Some(Duration::from_millis(1)))
            .map_err(|error| error.to_string())?;
        #[cfg(windows)]
        socket
            .set_nonblocking(true)
            .map_err(|error| error.to_string())?;
        let stop = Arc::new(AtomicBool::new(false));
        let shutdown = stop.clone();
        let (updates, commands) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("rcr-udp-relay".into())
            .spawn(move || {
                let mut node = Node {
                    key,
                    managed,
                    paused: false,
                    cookie_key: relay::random_secret(),
                    capacity,
                    rooms: HashMap::new(),
                    peers: HashMap::new(),
                    counters: Default::default(),
                    tuning: forwarding::Tuning::load(),
                };
                let mut last_prune = Instant::now();
                let mut io = forwarding::Io::new(&socket, &node.tuning);
                while !shutdown.load(Ordering::Acquire) && !crate::util::is_shutdown() {
                    if last_prune.elapsed() >= Duration::from_secs(1) {
                        node.prune();
                        node.tuning.adapt(node.counters.snapshot());
                        last_prune = Instant::now();
                    }
                    let received = io.receive(&socket);
                    // Serialize pause decisions and admission on the room-owning worker.
                    for command in commands.try_iter() {
                        // A stop request takes precedence over resuming admission.
                        if shutdown.load(Ordering::Acquire) || crate::util::is_shutdown() {
                            return;
                        }
                        match command {
                            UpdateCommand::TryPause {
                                require_idle,
                                reply,
                            } if !node.paused && (!require_idle || node.is_idle_for_update()) => {
                                node.paused = true;
                                if reply.send(true).is_err() {
                                    node.paused = false;
                                }
                            }
                            UpdateCommand::TryPause { reply, .. } => {
                                let _ = reply.send(false);
                            }
                            UpdateCommand::IsIdle(reply) => {
                                let _ = reply.send(node.paused && node.is_idle_for_update());
                            }
                            UpdateCommand::Resume => node.paused = false,
                        }
                    }
                    match received {
                        Ok(count) => io.process(&socket, &mut node, count),
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::TimedOut
                                    | io::ErrorKind::WouldBlock
                                    | io::ErrorKind::Interrupted
                                    | io::ErrorKind::ConnectionReset
                            ) => {}
                        Err(error) => {
                            crate::warn2!("UDP 中继接收失败：{error}");
                            thread::sleep(Duration::from_millis(50));
                        }
                    }
                }
            })
            .map_err(|error| error.to_string())?;
        Ok(Self {
            port,
            stop,
            updates,
            worker: Some(worker),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Waits for the worker to check whether it can pause admission. Paired rooms prevent a pause,
    /// as do waiting hosts on managed listeners. Returns `None` if busy, already
    /// paused, or stopped.
    pub fn try_pause_for_update(&self) -> Option<UpdatePause<'_>> {
        self.try_pause(true)
    }

    /// Closes admission immediately and lets existing rooms continue transferring until idle.
    pub fn try_pause_for_removal(&self) -> Option<UpdatePause<'_>> {
        self.try_pause(false)
    }

    fn try_pause(&self, require_idle: bool) -> Option<UpdatePause<'_>> {
        let (reply, result) = mpsc::channel();
        self.updates
            .send(UpdateCommand::TryPause {
                require_idle,
                reply,
            })
            .ok()?;
        result.recv().ok()?.then(|| UpdatePause { service: self })
    }

    /// Reports whether the relay worker has exited.
    pub fn is_finished(&self) -> bool {
        self.worker.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// Signals the relay worker to exit and returns immediately.
    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    pub fn wait(mut self) -> Result<(), String> {
        self.worker
            .take()
            .unwrap()
            .join()
            .map_err(|_| "UDP 中继线程异常结束".into())
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.request_stop();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn request(command: u8, nonce: &[u8; 16], room: &str) -> io::Result<Vec<u8>> {
    if room.len() >= ROOM_BYTES {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut packet = response(command, nonce);
    packet.extend_from_slice(room.as_bytes());
    packet.resize(REQUEST, 0);
    Ok(packet)
}

fn exchange(
    socket: &UdpSocket,
    peer: SocketAddr,
    packet: &[u8],
    deadline: Instant,
    attempt: &ConnectAttempt,
) -> io::Result<Vec<u8>> {
    let mut buffer = [0; 65_536];
    loop {
        if attempt.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        socket.set_read_timeout(Some(remaining.min(CONTROL_RETRY)))?;
        socket.send_to(packet, peer)?;
        match socket.recv_from(&mut buffer) {
            Ok((n, source))
                if source == peer
                    && n >= HEADER
                    && buffer[..MAGIC.len()] == *MAGIC
                    && buffer[MAGIC.len() + 1..HEADER] == packet[MAGIC.len() + 1..HEADER] =>
            {
                return Ok(buffer[..n].to_vec())
            }
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::ConnectionReset
                ) => {}
            Err(error) => return Err(error),
        }
    }
}

fn probe(
    address: &str,
    packet: &[u8],
    timeout: Duration,
    attempt: &ConnectAttempt,
) -> io::Result<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    for peer in address.to_socket_addrs()? {
        let until = (Instant::now() + Duration::from_millis(450)).min(deadline);
        if let Ok(data) = exchange(&client_socket(peer)?, peer, packet, until, attempt) {
            if data[MAGIC.len()] == STATUS {
                return Ok(data);
            }
        }
    }
    Err(io::ErrorKind::TimedOut.into())
}

pub fn inspect(
    address: &str,
    room: Option<&str>,
    timeout: Duration,
    attempt: &ConnectAttempt,
) -> io::Result<RelayInspection> {
    let packet = request(INSPECT, &crate::crypto::rand_salt(), room.unwrap_or(""))?;
    let data = probe(address, &packet, timeout, attempt)?;
    let mut data = Reader::new(&data[HEADER..]);
    let waiting = data.u8().map_err(io::Error::other)? == 1;
    let mut read_peer = || -> io::Result<PeerInfo> {
        let protocol = data.u16().map_err(io::Error::other)?;
        let version = data.str().map_err(io::Error::other)?;
        Ok(PeerInfo::new(version, protocol))
    };
    let node = read_peer()?;
    let host = if waiting {
        WaitingHost::Present(Some(read_peer()?))
    } else {
        WaitingHost::Absent
    };
    Ok(RelayInspection::Detected { node, host })
}

#[cfg(test)]
mod forwarding_tests;

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_TIMEOUT: Duration = Duration::from_secs(2);

    fn control(socket: &UdpSocket, peer: SocketAddr, packet: &[u8]) -> Vec<u8> {
        exchange(
            socket,
            peer,
            packet,
            Instant::now() + TEST_TIMEOUT,
            &ConnectAttempt::default(),
        )
        .unwrap()
    }

    fn admission(
        socket: &UdpSocket,
        peer: SocketAddr,
        room: &str,
        host_key: Option<&str>,
    ) -> Vec<u8> {
        let role = if host_key.is_some() { HOST } else { GUEST };
        let mut packet = request(role, &crate::crypto::rand_salt(), room).unwrap();
        if role == HOST {
            let info = PeerInfo::local(VERSION).encode();
            let start = HEADER + ROOM_BYTES;
            packet[start] = info.len() as u8;
            packet[start + 1..start + 1 + info.len()].copy_from_slice(&info);
        }
        let reply = control(socket, peer, &packet);
        assert_eq!(reply[MAGIC.len()], CHALLENGE);
        let cookie = &reply[HEADER..];
        packet[MAGIC.len()] = role + 2;
        packet[CLAIM_END..CLAIM_END + 32].copy_from_slice(cookie);
        if let Some(key) = host_key {
            let proof = tag(key, &[b"register", cookie, room.as_bytes()]);
            packet[CLAIM_END + 32..].copy_from_slice(&proof);
        }
        packet
    }

    fn reply_code(socket: &UdpSocket, peer: SocketAddr, packet: &[u8]) -> u8 {
        control(socket, peer, packet)[MAGIC.len()]
    }

    #[test]
    fn personal_pause_ignores_waiting_host_and_rejects_paired_room() {
        let key = relay::random_secret();
        let service = Service::start(0, key.clone()).unwrap();
        let peer = SocketAddr::from(([127, 0, 0, 1], service.port()));
        let room = relay::random_secret();
        let host = client_socket(peer).unwrap();
        let register = admission(&host, peer, &room, Some(&key));
        assert_eq!(reply_code(&host, peer, &register), WAITING);

        let guest = client_socket(peer).unwrap();
        let join = admission(&guest, peer, &room, None);
        let pause = service.try_pause_for_update().unwrap();
        assert!(service.try_pause_for_update().is_none());
        assert_eq!(reply_code(&guest, peer, &join), DENIED);
        assert_eq!(reply_code(&host, peer, &register), DENIED);

        drop(pause);
        assert_eq!(reply_code(&guest, peer, &join), PAIRED);
        assert!(service.try_pause_for_update().is_none());
    }

    #[test]
    fn removal_pause_drains_a_live_room_without_admitting_new_rooms() {
        for managed in [false, true] {
            let key = relay::random_secret();
            let service = Service::start_with_options(0, Some(key.clone()), 64, managed).unwrap();
            let peer = SocketAddr::from(([127, 0, 0, 1], service.port()));
            let (room, room_key) = if managed {
                relay::reserve_room(&key, 4_000)
            } else {
                (relay::random_secret(), key.clone())
            };
            let host = client_socket(peer).unwrap();
            let registration = admission(&host, peer, &room, Some(&room_key));
            assert_eq!(reply_code(&host, peer, &registration), WAITING);
            let guest = client_socket(peer).unwrap();
            assert_eq!(
                reply_code(&guest, peer, &admission(&guest, peer, &room, None)),
                PAIRED
            );

            let guard = service.try_pause_for_removal().unwrap();
            assert!(!guard.is_idle());
            let other = client_socket(peer).unwrap();
            let (other_room, other_key) = if managed {
                relay::reserve_room(&key, 4_000)
            } else {
                (relay::random_secret(), key)
            };
            let other_registration = admission(&other, peer, &other_room, Some(&other_key));
            assert_eq!(reply_code(&other, peer, &other_registration), DENIED);

            host.send_to(b"live frame", peer).unwrap();
            let mut frame = [0; 32];
            let (length, _) = guest.recv_from(&mut frame).unwrap();
            assert_eq!(&frame[..length], b"live frame");

            let mut leave = registration;
            leave[MAGIC.len()] = LEAVE;
            host.send_to(&leave, peer).unwrap();
            let inspect = request(INSPECT, &crate::crypto::rand_salt(), &room).unwrap();
            assert_eq!(control(&host, peer, &inspect)[HEADER], 0);
            assert!(guard.is_idle());
            assert_eq!(reply_code(&other, peer, &other_registration), DENIED);
            drop(guard);
            assert_eq!(reply_code(&other, peer, &other_registration), WAITING);
        }
    }

    #[test]
    fn managed_pause_waits_for_registered_host_to_leave() {
        let key = relay::random_secret();
        let (room, room_key) = relay::reserve_room(&key, 4_000);
        let service = Service::start_with_options(0, Some(key), 64, true).unwrap();
        let peer = SocketAddr::from(([127, 0, 0, 1], service.port()));
        let host = client_socket(peer).unwrap();
        let register = admission(&host, peer, &room, Some(&room_key));
        assert_eq!(reply_code(&host, peer, &register), WAITING);
        assert!(service.try_pause_for_update().is_none());

        let mut leave = register.clone();
        leave[MAGIC.len()] = LEAVE;
        host.send_to(&leave, peer).unwrap();
        let inspect = request(INSPECT, &crate::crypto::rand_salt(), &room).unwrap();
        assert_eq!(control(&host, peer, &inspect)[HEADER], 0);

        let pause = service.try_pause_for_update().unwrap();
        assert_eq!(reply_code(&host, peer, &register), DENIED);
        drop(pause);
        assert_eq!(reply_code(&host, peer, &register), WAITING);
    }

    #[test]
    fn racing_join_and_pause_cannot_both_succeed() {
        let key = relay::random_secret();
        let service = Service::start(0, key.clone()).unwrap();
        let peer = SocketAddr::from(([127, 0, 0, 1], service.port()));
        let room = relay::random_secret();
        let host = client_socket(peer).unwrap();
        let register = admission(&host, peer, &room, Some(&key));
        assert_eq!(reply_code(&host, peer, &register), WAITING);

        let guest = client_socket(peer).unwrap();
        let join = admission(&guest, peer, &room, None);
        thread::scope(|scope| {
            let joining = scope.spawn(|| reply_code(&guest, peer, &join));
            let pause = service.try_pause_for_update();
            let expected = if pause.is_some() { DENIED } else { PAIRED };
            assert_eq!(joining.join().unwrap(), expected);
        });
    }

    #[test]
    fn stopping_keeps_admission_closed_after_guard_drop() {
        let key = relay::random_secret();
        let service = Service::start(0, key.clone()).unwrap();
        let peer = SocketAddr::from(([127, 0, 0, 1], service.port()));
        let host = client_socket(peer).unwrap();
        let register = admission(&host, peer, &relay::random_secret(), Some(&key));
        let pause = service.try_pause_for_update().unwrap();
        assert!(!service.is_finished());

        service.request_stop();
        drop(pause);
        match exchange(
            &host,
            peer,
            &register,
            Instant::now() + CONTROL_RETRY,
            &ConnectAttempt::default(),
        ) {
            Ok(reply) => assert_eq!(reply[MAGIC.len()], DENIED),
            Err(error) => assert_eq!(error.kind(), io::ErrorKind::TimedOut),
        }
        let deadline = Instant::now() + TEST_TIMEOUT;
        while !service.is_finished() {
            assert!(Instant::now() < deadline, "relay worker did not stop");
            thread::sleep(Duration::from_millis(10));
        }
        assert!(service.try_pause_for_update().is_none());
        service.wait().unwrap();
    }
}
