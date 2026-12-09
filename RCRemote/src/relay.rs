//! Room pairing and transparent TCP forwarding for the CLI and private GUI relay.

use hmac::{Hmac, Mac};
use crate::peer::PeerInfo;
use sha2::Sha256;
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};

mod inspection;
pub use inspection::{inspect, RelayInspection, WaitingHost};
mod managed_health;
pub use managed_health::{probe_managed, ManagedHealth};
pub(crate) use inspection::write_announcement;

pub const HEADER: &[u8; 4] = b"RCRR";
pub const PUBLIC_VERSION: u8 = 1;
pub(crate) const WAIT_TIMEOUT: Duration = Duration::from_secs(180);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const HEARTBEAT: Duration = Duration::from_secs(8);
pub const PRIVATE_VERSION: u8 = 2;
pub(crate) const ANNOUNCE_HOST: u8 = 2;
pub const RESERVATION_LIFETIME: Duration = Duration::from_secs(45);

const INVITATION_PREFIX: &str = "RCR-NODE:";

pub fn invitation(address: &str, key: &str) -> String {
    format!("{INVITATION_PREFIX}{address}/{key}")
}

pub fn is_invitation(input: &str) -> bool {
    input.trim_start().starts_with(INVITATION_PREFIX)
        || input.split_whitespace().next() == Some("RCR-NODE")
}

pub fn parse_invitation(input: &str) -> Result<(String, String), String> {
    let compact: String = input.chars().filter(|c| !c.is_whitespace()).collect();
    let parts = compact.strip_prefix(INVITATION_PREFIX).and_then(|code| code.split_once('/'));
    let mut old = input.split_whitespace();
    let parts = parts.or_else(|| match (old.next(), old.next(), old.next(), old.next()) {
        (Some("RCR-NODE"), Some(address), Some(key), None) => Some((address, key)),
        _ => None,
    });
    if let Some((address, key)) = parts.filter(|(_, key)| valid_secret(key)) {
        validate_address(address)?;
        return Ok((address.into(), key.into()));
    }
    Err("请粘贴完整的中继接入码".into())
}

pub fn random_secret() -> String {
    crate::crypto::rand_salt()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn valid_secret(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn validate_address(address: &str) -> Result<(), String> {
    let valid = address.rsplit_once(':').is_some_and(|(host, port)| {
        !host.is_empty()
            && address.len() <= 259
            && port.parse::<u16>().is_ok_and(|port| port != 0)
            && host
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .map_or_else(
                    || {
                        host.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))
                    },
                    |ip| ip.parse::<Ipv6Addr>().is_ok(),
                )
    });
    if valid {
        Ok(())
    } else {
        Err("请输入 域名:端口 或 IP:端口".into())
    }
}

pub(crate) fn registration_mac(key: &str, nonce: &[u8; 16], room: &str) -> Hmac<Sha256> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key.as_bytes()).expect("HMAC key");
    mac.update(b"RCRemote relay host registration v2");
    mac.update(nonce);
    mac.update(room.as_bytes());
    mac
}

/// The organization service delegates this room only. Clients never receive
/// the managed node's root key. The timestamp is covered by the derived key.
pub fn reserve_room(root_key: &str, kbps: u32) -> (String, String) {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let expires = now.as_secs() + RESERVATION_LIFETIME.as_secs();
    let random = random_secret();
    let rate = kbps.div_ceil(100).clamp(1, 0xfff);
    let room = format!("{expires:08x}{rate:03x}{}", &random[..21]);
    let key = reservation_key(root_key, &room);
    (room, key)
}

pub(crate) fn reservation_rate(room: &str) -> Option<u32> {
    let rate = u32::from_str_radix(room.get(8..11)?, 16).ok()? * 100;
    (rate != 0).then_some(rate)
}

pub(crate) fn reservation_key(root_key: &str, room: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(root_key.as_bytes()).expect("HMAC key");
    mac.update(b"RCRemote managed relay room v1\0");
    mac.update(room.as_bytes());
    let tag = mac.finalize().into_bytes();
    let prefix = u128::from_be_bytes(tag[..16].try_into().expect("16-byte tag prefix"));
    format!("{prefix:032x}")
}

pub(crate) fn reservation_is_live(room: &str) -> bool {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    room.get(..8).and_then(|prefix| u64::from_str_radix(prefix, 16).ok()).is_some_and(|expires| {
        expires > now && expires <= now + RESERVATION_LIFETIME.as_secs() + 15
    })
}

struct Room {
    id: u64,
    deliver: Sender<Guest>,
    socket: TcpStream,
    peer: Option<PeerInfo>,
}

struct Node {
    key: Option<String>,
    managed: bool,
    max_rooms: usize,
    verbose: bool,
    rooms: Mutex<HashMap<String, Room>>,
    sockets: Mutex<HashMap<u64, TcpStream>>,
    stopping: AtomicBool,
    next_id: AtomicU64,
    managed_slots: std::sync::atomic::AtomicUsize,
    managed_active: std::sync::atomic::AtomicUsize,
}

impl Node {
    fn new(key: Option<String>, max_rooms: usize, verbose: bool, managed: bool) -> Self {
        Self {
            key,
            managed,
            max_rooms,
            verbose,
            rooms: Mutex::default(),
            sockets: Mutex::default(),
            stopping: AtomicBool::new(false),
            next_id: AtomicU64::new(0),
            managed_slots: Default::default(),
            managed_active: Default::default(),
        }
    }

    fn run(self: Arc<Self>, listener: TcpListener) {
        for result in listener.incoming() {
            if self.stopping.load(Ordering::Acquire) {
                break;
            }
            let Ok(stream) = result else {
                thread::sleep(Duration::from_millis(50));
                continue;
            };
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let mut sockets = self.sockets.lock().unwrap();
            if self.stopping.load(Ordering::Acquire)
                || sockets.len() >= self.max_rooms.saturating_mul(4).saturating_add(16)
            {
                continue;
            }
            let Ok(clone) = stream.try_clone() else {
                continue;
            };
            sockets.insert(id, clone);
            drop(sockets);
            let node = self.clone();
            if thread::Builder::new()
                .spawn(move || {
                    let result = node.handle(id, stream);
                    node.sockets.lock().unwrap().remove(&id);
                    if node.verbose {
                        if let Err(error) = result {
                            eprintln!("中继连接结束: {error}");
                        }
                    }
                })
                .is_err()
            {
                self.sockets.lock().unwrap().remove(&id);
            }
        }
    }

    fn handle(&self, id: u64, mut stream: TcpStream) -> io::Result<()> {
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
        let mut header = [0; 7];
        stream.read_exact(&mut header)?;
        let private = self.key.is_some();
        let version = if private { PRIVATE_VERSION } else { PUBLIC_VERSION };
        if &header[..6] == inspection::REQUEST {
            return self.inspect(stream, header[6], version);
        }
        if &header == managed_health::REQUEST {
            return self.report_managed_health(stream);
        }
        if &header[..4] != HEADER
            || header[4] != version
            || header[5] > ANNOUNCE_HOST
            || !(1..=63).contains(&header[6])
        {
            return stream.write_all(b"NO");
        }
        let mut room = vec![0; header[6] as usize];
        stream.read_exact(&mut room)?;
        let Ok(room) = String::from_utf8(room) else {
            return stream.write_all(b"NO");
        };
        if private && !valid_secret(&room) {
            return stream.write_all(b"NO");
        }
        if self.managed && (!reservation_is_live(&room) || reservation_rate(&room).is_none()) {
            return stream.write_all(b"NO");
        }
        if header[5] == 1 {
            return self.join(&room, stream);
        }

        if let Some(key) = &self.key {
            let delegated;
            let key = if self.managed {
                delegated = reservation_key(key, &room);
                delegated.as_str()
            } else {
                key.as_str()
            };
            let nonce = crate::crypto::rand_salt();
            let mut challenge = [0; 18];
            challenge[..2].copy_from_slice(b"CH");
            challenge[2..].copy_from_slice(&nonce);
            stream.write_all(&challenge)?;
            let mut proof = [0; 32];
            stream.read_exact(&mut proof)?;
            if registration_mac(key, &nonce, &room)
                .verify_slice(&proof)
                .is_err()
            {
                return stream.write_all(b"NO");
            }
        }
        let peer = if header[5] == ANNOUNCE_HOST {
            Some(inspection::read_announcement(&mut stream)?)
        } else {
            None
        };
        self.register(room, id, stream, peer)
    }

    fn join(&self, room: &str, mut stream: TcpStream) -> io::Result<()> {
        let entry = self.rooms.lock().unwrap().remove(room);
        if let Some(entry) = entry {
            // Keep the guest socket tracked until forwarding ends or pairing fails.
            let (done, wait) = mpsc::channel();
            if entry.deliver.send(Guest { stream, done }).is_ok() {
                let _ = wait.recv();
            }
            Ok(())
        } else {
            stream.write_all(b"NO")
        }
    }

    fn register(&self, room: String, id: u64, mut stream: TcpStream, peer: Option<PeerInfo>) -> io::Result<()> {
        let _slot = if self.managed {
            let success = self.managed_slots.try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < self.max_rooms).then_some(count + 1)
            });
            if success.is_err() {
                return stream.write_all(b"NO");
            }
            Some(ManagedSlot(&self.managed_slots))
        } else {
            None
        };
        let (deliver, next) = mpsc::channel();
        let socket = stream.try_clone()?;
        {
            let mut rooms = self.rooms.lock().unwrap();
            let existing = rooms.contains_key(&room);
            if self.stopping.load(Ordering::Acquire)
                || (existing && (self.key.is_none() || self.managed))
                || (!existing && rooms.len() >= self.max_rooms)
            {
                return stream.write_all(b"NO");
            }
            if let Some(old) = rooms.insert(
                room.clone(),
                Room {
                    id,
                    deliver,
                    socket,
                    peer,
                },
            ) {
                let _ = old.socket.shutdown(Shutdown::Both);
            }
        }

        let result = (|| {
            let guest = if self.key.is_some() {
                stream.write_all(b"RD")?;
                loop {
                    match next.recv_timeout(HEARTBEAT) {
                        Ok(guest) => break guest,
                        Err(RecvTimeoutError::Disconnected) => return Ok(()),
                        Err(RecvTimeoutError::Timeout) => {
                            stream.write_all(b"HI")?;
                            let mut pong = [0; 2];
                            stream.read_exact(&mut pong)?;
                            if &pong != b"HI" {
                                return Err(io::ErrorKind::InvalidData.into());
                            }
                        }
                    }
                }
            } else {
                match next.recv_timeout(WAIT_TIMEOUT) {
                    Ok(guest) => guest,
                    Err(_) => return Ok(()),
                }
            };
            let cap = self.managed.then(|| reservation_rate(&room)).flatten();
            self.pair(stream, guest, cap)
        })();
        let mut rooms = self.rooms.lock().unwrap();
        if rooms.get(&room).is_some_and(|entry| entry.id == id) {
            rooms.remove(&room);
        }
        result
    }

    fn pair(&self, mut host: TcpStream, guest: Guest, cap: Option<u32>) -> io::Result<()> {
        let _active = self.managed.then(|| {
            self.managed_active.fetch_add(1, Ordering::AcqRel);
            ManagedSlot(&self.managed_active)
        });
        let Guest {
            mut stream,
            done: _done,
        } = guest;
        if let Err(error) = host.write_all(b"OK") {
            let _ = stream.write_all(b"NO");
            return Err(error);
        }
        stream.write_all(b"OK")?;
        for socket in [&host, &stream] {
            socket.set_read_timeout(None)?;
            socket.set_write_timeout(Some(Duration::from_secs(30)))?;
        }
        relay_pair(host, stream, cap)
    }
}

struct ManagedSlot<'a>(&'a std::sync::atomic::AtomicUsize);

impl Drop for ManagedSlot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct Guest {
    stream: TcpStream,
    done: Sender<()>,
}

fn relay_pair(mut a: TcpStream, mut b: TcpStream, cap: Option<u32>) -> io::Result<()> {
    let mut a_copy = a.try_clone()?;
    let mut b_copy = b.try_clone()?;
    let rate = cap.map(|kbps| Mutex::new(crate::rate::RateLimiter::new(kbps)));
    let rate = rate.as_ref();
    thread::scope(|scope| {
        let forward = thread::Builder::new().spawn_scoped(scope, move || {
            let result = forward_bytes(&mut a_copy, &mut b_copy, rate);
            let _ = a_copy.shutdown(Shutdown::Both);
            let _ = b_copy.shutdown(Shutdown::Both);
            result
        })?;
        let result = forward_bytes(&mut b, &mut a, rate);
        let _ = a.shutdown(Shutdown::Both);
        let _ = b.shutdown(Shutdown::Both);
        let _ = forward.join();
        result.map(|_| ())
    })
}

fn forward_bytes(from: &mut TcpStream, to: &mut TcpStream, rate: Option<&Mutex<crate::rate::RateLimiter>>) -> io::Result<()> {
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let size = from.read(&mut buffer)?;
        if size == 0 {
            return Ok(());
        }
        if let Some(rate) = rate {
            let mut sent = 0;
            while sent < size {
                let available = {
                    let mut rate = rate.lock().unwrap();
                    let available = rate.allowance().min(size - sent);
                    rate.consume(available);
                    available
                };
                if available == 0 {
                    thread::sleep(Duration::from_millis(2));
                } else {
                    to.write_all(&buffer[sent..sent + available])?;
                    sent += available;
                }
            }
        } else {
            to.write_all(&buffer[..size])?;
        }
    }
}

/// Legacy CLI listener. Existing v1 clients and room names continue to work.
pub fn serve(port: u16, max_rooms: usize, verbose: bool) -> Result<(), String> {
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, port))
        .map_err(|error| format!("无法监听 TCP {port}：{error}"))?;
    println!("中继已启动，监听 TCP {port}");
    Arc::new(Node::new(None, max_rooms, verbose, false)).run(listener);
    Ok(())
}

/// Private listener. Dropping it closes pending and active sockets.
pub struct Service {
    node: Arc<Node>,
    port: u16,
    worker: Option<JoinHandle<()>>,
}

impl Service {
    pub fn start(port: u16, key: String) -> Result<Self, String> {
        Self::start_with_options(port, key, 64, false)
    }

    pub fn start_with_options(
        port: u16,
        key: String,
        max_rooms: usize,
        verbose: bool,
    ) -> Result<Self, String> {
        Self::start_private(port, key, max_rooms, verbose, false)
    }

    pub fn start_managed(port: u16, key: String, max_rooms: usize, verbose: bool) -> Result<Self, String> {
        Self::start_private(port, key, max_rooms, verbose, true)
    }

    fn start_private(port: u16, key: String, max_rooms: usize, verbose: bool, managed: bool) -> Result<Self, String> {
        if !valid_secret(&key) {
            return Err("中继接入密钥无效".into());
        }
        let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, port))
            .map_err(|error| format!("无法监听 TCP {port}：{error}"))?;
        let port = listener
            .local_addr()
            .map_err(|error| error.to_string())?
            .port();
        let node = Arc::new(Node::new(Some(key), max_rooms, verbose, managed));
        let inner = node.clone();
        let worker = thread::Builder::new()
            .spawn(move || inner.run(listener))
            .map_err(|error| error.to_string())?;
        Ok(Self {
            node,
            port,
            worker: Some(worker),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn wait(mut self) -> Result<(), String> {
        if let Some(worker) = self.worker.take() {
            worker.join().map_err(|_| "中继线程异常退出".to_string())?;
        }
        Ok(())
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.node.stopping.store(true, Ordering::Release);
        self.node.rooms.lock().unwrap().clear();
        for socket in self.node.sockets.lock().unwrap().values() {
            let _ = socket.shutdown(Shutdown::Both);
        }
        let addr = (Ipv4Addr::LOCALHOST, self.port).into();
        if TcpStream::connect_timeout(&addr, Duration::from_millis(150)).is_ok() {
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }
}
