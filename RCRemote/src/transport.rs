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
//! 当前实现：
//!   * `DirectTransport`  —— TCP 直连（局域网首选，也是所有回退链的终点）
//!   * `RelayTransport`   —— 经中继节点转发（跨 NAT 兜底）
//!
//! 后续可加（接口已留好）：
//!   * `UdpPunchTransport` —— UDP 打洞 + KCP 可靠层
//!   * `QuicTransport`     —— QUIC 多路复用

use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct ConnectAttempt {
    cancelled: AtomicBool,
    socket: Mutex<Option<TcpStream>>,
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
    }

    pub fn finish(&self) {
        self.socket.lock().unwrap().take();
    }

    fn attach(&self, stream: &TcpStream) -> io::Result<()> {
        let mut socket = self.socket.lock().unwrap();
        if self.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        *socket = Some(stream.try_clone()?);
        Ok(())
    }

    fn read_relay_reply(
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
    /// 局域网/公网 TCP 直连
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
    fn set_read_timeout(&mut self, t: Option<Duration>) -> std::io::Result<()>;
    fn peer(&self) -> Option<SocketAddr>;
    fn local(&self) -> Option<SocketAddr>;
    fn shutdown(&self);
    fn kind(&self) -> TransportKind;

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

    fn connect_with_attempt(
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
        pkt.push(1);
        pkt.push(role);
        pkt.push(room_bytes.len() as u8);
        pkt.extend_from_slice(room_bytes);
        stream
            .write_all(&pkt)
            .map_err(|e| format!("发送中继握手失败: {e}"))?;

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
#[derive(Debug, Clone)]
pub enum Endpoint {
    /// 直接地址（局域网 IP、公网 IP、域名皆可）
    Direct(String),
    /// 中继（地址 + 房间号）
    Relay { addr: String, room: String },
}

impl Endpoint {
    pub fn describe(&self) -> String {
        match self {
            Endpoint::Direct(a) => format!("直连 {a}"),
            Endpoint::Relay { addr, room } => format!("中继 {addr} 房间 {room}"),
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
