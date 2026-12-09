//! 传输抽象层（Transport Abstraction）
//!
//! 为什么必须有这一层：
//!   远程控制的连通性取决于两端所处的网络环境，可能是
//!     · 同一局域网（直接连 IP）
//!     · 一方有公网 IP / 能做端口映射（主动连那一方）
//!     · 都在 NAT 后（需要打洞）
//!     · 打洞失败（只能中继）
//!   如果传输层写死成 `TcpStream`，上面每种情况都要改业务代码。
//!
//! 这里把"一条可靠、有序、双向的字节流"抽象成 `Transport`，
//! 上层协议（握手 / 鉴权 / 帧 / 输入）完全不感知底层是直连、打洞还是中继。
//!
//! 应用入口使用 `crate::quic`。本模块的 `DirectTransport` 和
//! `RelayTransport` 保留旧 TCP 协议及回归测试。

use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct ConnectAttempt {
    cancelled: AtomicBool,
    socket: Mutex<Option<TcpStream>>,
    #[cfg(feature = "quic")]
    quic: Mutex<Option<quinn::Connection>>,
}

impl ConnectAttempt {
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(socket) = self.socket.lock().unwrap().take() {
            let _ = socket.shutdown(Shutdown::Both);
        }
        #[cfg(feature = "quic")]
        if let Some(connection) = self.quic.lock().unwrap().take() {
            connection.close(0u32.into(), b"cancelled");
        }
    }

    pub fn finish(&self) {
        self.socket.lock().unwrap().take();
        #[cfg(feature = "quic")]
        self.quic.lock().unwrap().take();
    }

    #[cfg(feature = "quic")]
    pub(crate) fn attach_quic(&self, connection: &quinn::Connection) -> io::Result<()> {
        let mut active = self.quic.lock().unwrap();
        if self.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        *active = Some(connection.clone());
        Ok(())
    }

    pub fn attach(&self, stream: &TcpStream) -> io::Result<()> {
        let mut socket = self.socket.lock().unwrap();
        if self.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        *socket = Some(stream.try_clone()?);
        Ok(())
    }

    pub(crate) fn read_relay_reply(
        &self,
        stream: &mut TcpStream,
        reply: &mut [u8],
        wait: Duration,
    ) -> io::Result<()> {
        let deadline = Instant::now() + wait;
        let mut received = 0;
        while received < reply.len() {
            if self.is_cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            stream.set_read_timeout(Some(remaining.min(Duration::from_millis(250))))?;
            match stream.read(&mut reply[received..]) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(count) => received += count,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

/// 连接方式，用于日志与界面提示
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportKind {
    /// 局域网或公网直连
    Direct,
    /// 经中继节点转发
    Relay,
    /// UDP 打洞（预留）
    UdpPunch,
}

impl TransportKind {
    pub fn label(&self) -> &'static str {
        match self {
            TransportKind::Direct => "直连",
            TransportKind::Relay => "中继",
            TransportKind::UdpPunch => "打洞",
        }
    }
}

/// 一条可靠有序的双向字节流
pub trait Transport: Send {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize>;
    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()>;
    fn flush(&mut self) -> std::io::Result<()>;
    fn finish_write(&mut self) {}
    fn set_read_timeout(&mut self, t: Option<Duration>) -> std::io::Result<()>;
    fn peer(&self) -> Option<SocketAddr>;
    fn local(&self) -> Option<SocketAddr>;
    fn shutdown(&self);
    fn kind(&self) -> TransportKind;

    #[cfg(feature = "quic")]
    fn quic_connection(&self) -> Option<&quinn::Connection> {
        None
    }

    #[cfg(feature = "quic")]
    fn open_bulk_stream(&self, _controller: bool) -> io::Result<Box<dyn Transport>> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// 克隆出独立的写端（用于读写分离，避免阻塞读拖慢发送）
    fn try_clone_write(&self) -> std::io::Result<Box<dyn Transport>>;
}

// ───────────────────────── Direct (TCP) ─────────────────────────

pub struct DirectTransport {
    stream: TcpStream,
    peer: SocketAddr,
}

impl DirectTransport {
    pub fn connect(addr: &str, timeout: Duration) -> std::io::Result<Self> {
        Self::connect_with_attempt(addr, timeout, None)
    }

    pub fn connect_with_attempt(
        addr: &str,
        timeout: Duration,
        attempt: Option<&ConnectAttempt>,
    ) -> std::io::Result<Self> {
        use std::net::ToSocketAddrs;
        let sa = addr
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "无法解析地址"))?;
        let stream = TcpStream::connect_timeout(&sa, timeout)?;
        if let Some(attempt) = attempt {
            attempt.attach(&stream)?;
        }
        stream.set_nodelay(true)?;
        Ok(DirectTransport { stream, peer: sa })
    }

    pub fn from_stream(stream: TcpStream, peer: SocketAddr) -> std::io::Result<Self> {
        stream.set_nodelay(true)?;
        Ok(DirectTransport { stream, peer })
    }

    #[cfg(feature = "hub")]
    pub fn connect_organization(
        addr: SocketAddr,
        id: &str,
        token: &str,
        attempt: &ConnectAttempt,
    ) -> io::Result<Self> {
        use crate::hub::{direct_proof, DIRECT_MARKER};
        if !crate::relay::valid_secret(id) || attempt.is_cancelled() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(480))?;
        attempt.attach(&stream)?;
        stream.set_nodelay(true)?;
        stream.set_write_timeout(Some(Duration::from_secs(1)))?;
        let mut header = Vec::from(DIRECT_MARKER);
        header.extend_from_slice(id.as_bytes());
        stream.write_all(&header)?;
        let mut nonce = [0; 16];
        attempt.read_relay_reply(&mut stream, &mut nonce, Duration::from_millis(650))?;
        stream.write_all(&direct_proof(token, &nonce, id))?;
        Ok(Self { stream, peer: addr })
    }
}

impl Transport for DirectTransport {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.stream.read(buf)
    }
    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        self.stream.write_all(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
    fn set_read_timeout(&mut self, t: Option<Duration>) -> std::io::Result<()> {
        self.stream.set_read_timeout(t)
    }
    fn peer(&self) -> Option<SocketAddr> {
        Some(self.peer)
    }
    fn local(&self) -> Option<SocketAddr> {
        self.stream.local_addr().ok()
    }
    fn shutdown(&self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
    fn kind(&self) -> TransportKind {
        TransportKind::Direct
    }
    fn try_clone_write(&self) -> std::io::Result<Box<dyn Transport>> {
        let s = self.stream.try_clone()?;
        s.set_nodelay(true)?;
        s.set_write_timeout(Some(Duration::from_secs(8)))?;
        Ok(Box::new(DirectTransport {
            stream: s,
            peer: self.peer,
        }))
    }
}

// ───────────────────────── Relay ─────────────────────────

/// 中继传输：先连中继服务器，用房间号配对，之后拿到一条透明转发通道。
///
/// 协议（与中继端约定，极简）：
///   C→S: `RCRR` + 版本(1B) + 角色(1B: 0=host 1=guest) + 房间号长度(1B) + 房间号
///   S→C: `OK`(2B) 配对成功后开始双向透传；`NO` 表示房间不存在/已满
pub struct RelayTransport {
    stream: TcpStream,
    peer: SocketAddr,
}

pub const RELAY_HEADER: &[u8; 4] = crate::relay::HEADER;

impl RelayTransport {
    /// Private registration waits for authenticated admission and a controller.
    /// The corresponding controller connects with no node key and a random room.
    pub fn connect_private(
        addr: &str,
        room: &str,
        key: Option<&str>,
        attempt: &ConnectAttempt,
        registered: impl FnOnce(),
    ) -> Result<Self, String> {
        Self::connect_private_reporting(addr, room, key, attempt, |_| registered())
    }

    pub fn connect_private_reporting(
        addr: &str,
        room: &str,
        key: Option<&str>,
        attempt: &ConnectAttempt,
        registered: impl FnOnce(Option<crate::relay::RelayInspection>),
    ) -> Result<Self, String> {
        let inspection = key.and_then(|_| {
            crate::relay::inspect(addr, None, Duration::from_secs(2), attempt).ok()
        });
        let announce = matches!(
            &inspection,
            Some(crate::relay::RelayInspection::Detected { node, .. })
                if node.compatible_with(u16::from(crate::relay::PRIVATE_VERSION))
        );
        use std::net::ToSocketAddrs;

        if !crate::relay::valid_secret(room) {
            return Err("中继房间码无效".into());
        }
        let timeout = Duration::from_secs(5);
        let addresses = addr.to_socket_addrs().map_err(|_| "无法解析中继地址")?;
        let deadline = Instant::now() + timeout;
        let mut sockets = addresses.filter_map(|address| {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || attempt.is_cancelled() {
                return None;
            }
            TcpStream::connect_timeout(&address, left)
                .ok()
                .map(|socket| (socket, address))
        });
        let (mut stream, peer) = sockets
            .next()
            .ok_or("无法连接中继节点，请检查地址和 TCP 端口")?;
        attempt.attach(&stream).map_err(|error| error.to_string())?;
        stream
            .set_nodelay(true)
            .map_err(|error| error.to_string())?;
        stream
            .set_write_timeout(Some(timeout))
            .map_err(|error| error.to_string())?;

        let mut packet = Vec::with_capacity(7 + room.len());
        packet.extend_from_slice(RELAY_HEADER);
        packet.extend_from_slice(&[
            crate::relay::PRIVATE_VERSION,
            if announce { crate::relay::ANNOUNCE_HOST } else { u8::from(key.is_none()) },
            room.len() as u8,
        ]);
        packet.extend_from_slice(room.as_bytes());
        stream.write_all(&packet).map_err(|_| "无法发送中继握手")?;

        let read_reply = |stream: &mut TcpStream, reply: &mut [u8], duration| {
            attempt
                .read_relay_reply(stream, reply, duration)
                .map_err(|_| "中继连接中断或握手超时".to_string())
        };
        let mut reply = [0; 2];
        read_reply(&mut stream, &mut reply, timeout)?;
        if let Some(key) = key {
            if &reply != b"CH" {
                return Err("节点拒绝登记，请确认节点已升级并开启图形界面中继".into());
            }
            let mut nonce = [0; 16];
            read_reply(&mut stream, &mut nonce, timeout)?;
            use hmac::Mac;
            let proof = crate::relay::registration_mac(key, &nonce, room)
                .finalize()
                .into_bytes();
            stream
                .write_all(&proof)
                .map_err(|_| "无法发送中继登记凭据")?;
            if announce {
                crate::relay::write_announcement(&mut stream, &crate::peer::PeerInfo::local(crate::PROTO_VERSION))
                    .map_err(|_| "无法发送被控端版本")?;
            }
            read_reply(&mut stream, &mut reply, timeout)?;
            if &reply != b"RD" {
                return Err("中继拒绝登记，请检查接入信息或节点容量".into());
            }
            registered(inspection);
            loop {
                read_reply(&mut stream, &mut reply, Duration::from_secs(20))?;
                if &reply != b"HI" {
                    break;
                }
                stream.write_all(b"HI").map_err(|_| "中继心跳失败")?;
            }
        }
        if &reply != b"OK" {
            return Err("被控端当前不可连接，请确认对方正在等待主控".into());
        }
        stream
            .set_read_timeout(None)
            .map_err(|error| error.to_string())?;
        Ok(Self { stream, peer })
    }

    /// role: 0 = 被控端(host)，1 = 主控端(guest)
    pub fn connect(
        relay_addr: &str,
        room: &str,
        role: u8,
        timeout: Duration,
    ) -> Result<Self, String> {
        Self::connect_with_attempt(relay_addr, room, role, timeout, None)
    }

    fn connect_with_attempt(
        relay_addr: &str,
        room: &str,
        role: u8,
        timeout: Duration,
        attempt: Option<&ConnectAttempt>,
    ) -> Result<Self, String> {
        use std::net::ToSocketAddrs;
        let local = ConnectAttempt::default();
        let announce = role == 0 && matches!(
            crate::relay::inspect(relay_addr, None, Duration::from_secs(2), attempt.unwrap_or(&local)),
            Ok(crate::relay::RelayInspection::Detected { node, .. })
                if node.compatible_with(u16::from(crate::relay::PUBLIC_VERSION))
        );
        let sa = relay_addr
            .to_socket_addrs()
            .map_err(|e| format!("解析中继地址失败: {e}"))?
            .next()
            .ok_or_else(|| "中继地址无效".to_string())?;
        let mut stream =
            TcpStream::connect_timeout(&sa, timeout).map_err(|e| format!("连中继失败: {e}"))?;
        if let Some(attempt) = attempt {
            attempt.attach(&stream).map_err(|e| e.to_string())?;
        }
        stream.set_nodelay(true).ok();
        let wait = if role == 0 {
            crate::relay::WAIT_TIMEOUT + Duration::from_secs(5)
        } else {
            timeout
        };
        stream
            .set_read_timeout(Some(wait))
            .map_err(|e| e.to_string())?;
        stream
            .set_write_timeout(Some(timeout))
            .map_err(|e| e.to_string())?;

        let room_bytes = room.as_bytes();
        if room_bytes.is_empty() || room_bytes.len() > 63 {
            return Err("房间号长度须为 1–63 字节".into());
        }
        let mut pkt = Vec::with_capacity(7 + room_bytes.len());
        pkt.extend_from_slice(RELAY_HEADER);
        pkt.push(crate::relay::PUBLIC_VERSION);
        pkt.push(if announce { crate::relay::ANNOUNCE_HOST } else { role });
        pkt.push(room_bytes.len() as u8);
        pkt.extend_from_slice(room_bytes);
        stream
            .write_all(&pkt)
            .map_err(|e| format!("发送中继握手失败: {e}"))?;
        if announce {
            crate::relay::write_announcement(&mut stream, &crate::peer::PeerInfo::local(crate::PROTO_VERSION))
                .map_err(|e| format!("发送被控端版本失败: {e}"))?;
        }

        // 两端均须等待 OK。被控端等待时间应覆盖中继的登记窗口。
        let mut resp = [0u8; 2];
        let reply = if let Some(attempt) = attempt {
            attempt.read_relay_reply(&mut stream, &mut resp, wait)
        } else {
            stream.read_exact(&mut resp)
        };
        reply.map_err(|e| format!("中继握手无响应: {e}"))?;
        if &resp != b"OK" {
            return Err("中继拒绝：房间不存在或对方未上线".into());
        }
        stream.set_read_timeout(None).ok();
        Ok(RelayTransport { stream, peer: sa })
    }
}

impl Transport for RelayTransport {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.stream.read(buf)
    }
    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        self.stream.write_all(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
    fn set_read_timeout(&mut self, t: Option<Duration>) -> std::io::Result<()> {
        self.stream.set_read_timeout(t)
    }
    fn peer(&self) -> Option<SocketAddr> {
        Some(self.peer)
    }
    fn local(&self) -> Option<SocketAddr> {
        self.stream.local_addr().ok()
    }
    fn shutdown(&self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
    fn kind(&self) -> TransportKind {
        TransportKind::Relay
    }
    fn try_clone_write(&self) -> std::io::Result<Box<dyn Transport>> {
        let s = self.stream.try_clone()?;
        s.set_nodelay(true).ok();
        Ok(Box::new(RelayTransport {
            stream: s,
            peer: self.peer,
        }))
    }
}

// ───────────────────────── 连接策略 ─────────────────────────

/// 一个可尝试的连接目标
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    /// 直接地址（局域网 IP、公网 IP、域名皆可）
    Direct(String),
    /// 中继（地址 + 房间号）
    Relay {
        addr: String,
        room: String,
    },
    PrivateRelay {
        addr: String,
        room: String,
    },
}

impl Endpoint {
    pub fn describe(&self) -> String {
        match self {
            Endpoint::Direct(a) => format!("直连 {a}"),
            Endpoint::Relay { addr, .. } | Endpoint::PrivateRelay { addr, .. } => {
                format!("中继 {addr}")
            }
        }
    }

    pub fn connect(
        &self,
        timeout: Duration,
        is_host: bool,
        attempt: Option<&ConnectAttempt>,
    ) -> Result<Box<dyn Transport>, String> {
        match self {
            Self::Direct(addr) => DirectTransport::connect_with_attempt(addr, timeout, attempt)
                .map(|t| Box::new(t) as Box<dyn Transport>)
                .map_err(|e| e.to_string()),
            Self::PrivateRelay { addr, room } => {
                if is_host {
                    return Err("私有中继被控端需要接入凭据".into());
                }
                let local = ConnectAttempt::default();
                RelayTransport::connect_private(addr, room, None, attempt.unwrap_or(&local), || {})
                    .map(|t| Box::new(t) as Box<dyn Transport>)
            }
            Self::Relay { addr, room } => RelayTransport::connect_with_attempt(
                addr,
                room,
                if is_host { 0 } else { 1 },
                timeout.max(Duration::from_secs(30)),
                attempt,
            )
            .map(|t| Box::new(t) as Box<dyn Transport>),
        }
    }
}

/// 按顺序尝试多个端点，返回第一个成功的连接。
///
/// 这个「级联尝试」是所有成熟远程控制软件的共同做法：
/// 先试最快的直连，失败再退到中继，用户无感。
pub fn connect_cascade(
    endpoints: &[Endpoint],
    timeout: Duration,
    is_host: bool,
    log: &dyn Fn(&str),
) -> Result<Box<dyn Transport>, String> {
    let mut last_err = String::from("没有可用端点");
    for ep in endpoints {
        log(&format!("尝试 {} …", ep.describe()));
        match ep.connect(timeout, is_host, None) {
            Ok(t) => {
                log(&format!("已通过{}建立连接", t.kind().label()));
                return Ok(t);
            }
            Err(e) => {
                log(&format!("  失败: {e}"));
                last_err = e;
            }
        }
    }
    Err(last_err)
}
