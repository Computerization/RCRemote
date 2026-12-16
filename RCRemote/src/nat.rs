//! NAT 穿透工具箱（零外部依赖，纯 std）
//!
//! 三条独立路径，按可用性依次尝试：
//!   1. UPnP IGD    —— 网关支持就自动开端口映射，两端之一成功即可直连（最省事）
//!   2. STUN        —— 探测本机公网映射地址，供打洞/连接码使用
//!   3. 手工信令    —— 用「连接码」把候选地址在人和人之间传递，不需要任何服务器

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

mod udp_probe;

pub use udp_probe::{probe_udp_peer, UdpProbeRole, UdpProbeSession};

const MAGIC_COOKIE: u32 = 0x2112_A442;

// ───────────────────────────── STUN ─────────────────────────────

pub const DEFAULT_STUN: &[&str] = &[
    "stun.miwifi.com:3478",
    "stun.chat.bilibili.com:3478",
    "stun.hitv.com:3478",
    "stun.l.google.com:19302",
    "stun.cloudflare.com:3478",
];

fn build_binding_request(tx_id: &[u8; 12]) -> Vec<u8> {
    let mut v = Vec::with_capacity(20);
    v.extend_from_slice(&0x0001u16.to_be_bytes());
    v.extend_from_slice(&0x0000u16.to_be_bytes());
    v.extend_from_slice(&MAGIC_COOKIE.to_be_bytes());
    v.extend_from_slice(tx_id);
    v
}

fn parse_mapped_address(value: &[u8], xor: bool, tx: &[u8; 12]) -> Option<SocketAddr> {
    let [_, family, port_hi, port_lo, address @ ..] = value else {
        return None;
    };
    let cookie = MAGIC_COOKIE.to_be_bytes();
    let mut port = u16::from_be_bytes([*port_hi, *port_lo]);
    if xor {
        port ^= u16::from_be_bytes([cookie[0], cookie[1]]);
    }
    let ip = match (*family, address.len()) {
        (1, 4) => {
            let mut bytes: [u8; 4] = address.try_into().ok()?;
            if xor {
                for (byte, mask) in bytes.iter_mut().zip(cookie) {
                    *byte ^= mask;
                }
            }
            IpAddr::from(bytes)
        }
        (2, 16) => {
            let mut bytes: [u8; 16] = address.try_into().ok()?;
            if xor {
                for (byte, mask) in bytes.iter_mut().zip(cookie.iter().chain(tx)) {
                    *byte ^= mask;
                }
            }
            IpAddr::from(bytes)
        }
        _ => return None,
    };
    Some(SocketAddr::new(ip, port))
}

// None is an unrelated or malformed datagram. A valid Binding Error Response
// ends the transaction and carries only the numeric STUN error code.
fn parse_binding_response(buf: &[u8], tx: &[u8; 12]) -> Option<Result<SocketAddr, u16>> {
    let header = buf.get(..20)?;
    let message_type = u16::from_be_bytes([header[0], header[1]]);
    let length = u16::from_be_bytes([header[2], header[3]]) as usize;
    if !matches!(message_type, 0x0101 | 0x0111)
        || length % 4 != 0
        || buf.len() != 20 + length
        || header[4..8] != MAGIC_COOKIE.to_be_bytes()
        || header[8..20] != tx[..]
    {
        return None;
    }

    let mut mapped = None;
    let mut xor_mapped = None;
    let mut error = None;
    let mut integrity_seen = false;
    let mut offset = 20;
    while offset < buf.len() {
        let [type_hi, type_lo, len_hi, len_lo] = buf.get(offset..offset + 4)? else {
            return None;
        };
        let kind = u16::from_be_bytes([*type_hi, *type_lo]);
        let size = u16::from_be_bytes([*len_hi, *len_lo]) as usize;
        let value_start = offset + 4;
        let next = value_start + size.next_multiple_of(4);
        let value = buf.get(value_start..value_start + size)?;
        if next > buf.len() {
            return None;
        }

        if kind == 0x8028 {
            let expected = crc32fast::hash(&buf[..offset]) ^ 0x5354_554e;
            if next != buf.len() || value != expected.to_be_bytes() {
                return None;
            }
        } else if !integrity_seen {
            match kind {
                0x0001 if mapped.is_none() => {
                    mapped = Some(parse_mapped_address(value, false, tx)?)
                }
                0x0020 if xor_mapped.is_none() => {
                    xor_mapped = Some(parse_mapped_address(value, true, tx)?);
                }
                0x0009 if error.is_none() => {
                    let [_, _, class, number, ..] = value else {
                        return None;
                    };
                    let class = class & 7;
                    if !(3..=6).contains(&class) || *number > 99 {
                        return None;
                    }
                    error = Some(u16::from(class) * 100 + u16::from(*number));
                }
                // This Binding usage has no shared credentials. RFC 5389
                // ignores attributes after MESSAGE-INTEGRITY except FINGERPRINT.
                0x0008 if size == 20 => integrity_seen = true,
                0x0001 | 0x0020 | 0x0009 | 0x000a | 0x0014 | 0x0015 | 0x8000..=0xffff => {}
                _ => return None,
            }
        }
        offset = next;
    }

    match message_type {
        0x0101 if error.is_none() => xor_mapped.or(mapped).map(Ok),
        0x0111 => error.map(Err),
        _ => None,
    }
}

fn canonical_endpoint(addr: SocketAddr) -> SocketAddr {
    match addr {
        SocketAddr::V6(addr) => {
            if let Some(ip) = addr.ip().to_ipv4_mapped() {
                SocketAddr::from((ip, addr.port()))
            } else {
                // Flow information is not part of the remote endpoint identity.
                SocketAddr::V6(std::net::SocketAddrV6::new(
                    *addr.ip(),
                    addr.port(),
                    0,
                    addr.scope_id(),
                ))
            }
        }
        addr => addr,
    }
}

/// Query a resolved STUN endpoint on an existing blocking UDP socket.
///
/// Run before handing the socket to a protocol reader, or give the query
/// exclusive access to receiving and to socket options. It consumes datagrams
/// received during the query and restores the previous read timeout.
pub fn stun_query_on_socket(
    sock: &UdpSocket,
    server: SocketAddr,
    timeout: Duration,
) -> Result<SocketAddr, String> {
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or("STUN 超时时间无效")?;
    if timeout.is_zero() {
        return Err("STUN 查询超时".into());
    }
    let mut tx = [0; 12];
    getrandom::getrandom(&mut tx).map_err(|e| format!("生成 STUN 事务 ID 失败: {e}"))?;
    let prior_timeout = sock
        .read_timeout()
        .map_err(|e| format!("读取套接字超时设置失败: {e}"))?;
    let request = build_binding_request(&tx);
    sock.send_to(&request, server)
        .map_err(|e| format!("发送 STUN 请求失败: {e}"))?;

    let server = canonical_endpoint(server);
    // Larger than any UDP datagram supported by std on the target platforms.
    // Avoid accepting a valid-looking prefix of a truncated datagram.
    let mut buf = vec![0; 65_536];
    let result = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break Err("STUN 查询超时".into());
        }
        if let Err(e) = sock.set_read_timeout(Some(remaining.max(Duration::from_millis(1)))) {
            break Err(format!("设置套接字超时失败: {e}"));
        }
        match sock.recv_from(&mut buf) {
            Ok((size, source)) if canonical_endpoint(source) == server => {
                match parse_binding_response(&buf[..size], &tx) {
                    Some(Ok(mapping)) => break Ok(mapping),
                    Some(Err(code)) => break Err(format!("STUN 服务器返回错误 {code}")),
                    None => {}
                }
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                break Err("STUN 查询超时".into());
            }
            Err(e) => break Err(format!("接收 STUN 响应失败: {e}")),
        }
    };
    sock.set_read_timeout(prior_timeout)
        .map_err(|e| format!("恢复套接字超时设置失败: {e}"))?;
    result
}

/// 向单个 STUN 服务器查询映射地址
pub fn stun_query(server: &str, timeout: Duration) -> Result<SocketAddr, String> {
    use std::net::ToSocketAddrs;
    let addr = server
        .to_socket_addrs()
        .map_err(|e| format!("DNS 解析 {server} 失败: {e}"))?
        .next()
        .ok_or_else(|| format!("{server} 无地址"))?;
    let bind = if addr.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let sock = UdpSocket::bind(bind).map_err(|e| format!("bind: {e}"))?;
    stun_query_on_socket(&sock, addr, timeout)
}

/// 依次查询多个 STUN 服务器，返回第一个成功的结果。
pub fn stun_best(servers: &[&str], timeout: Duration) -> Option<SocketAddr> {
    for s in servers {
        if let Ok(a) = stun_query(s, timeout) {
            return Some(a);
        }
    }
    None
}

/// 采样多个 STUN 服务器得到的 NAT 映射类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NatKind {
    OpenInternet,
    Cone,
    Symmetric,
    Unknown,
}

/// 判断 NAT 类型
///
/// 使用同一个本地套接字比较不同 STUN 端点看到的映射。
/// 结果是对映射行为的采样，无法判断 NAT 的过滤行为或保证打洞成功。
pub fn detect_nat_same_socket(servers: &[&str]) -> (NatKind, Option<SocketAddr>) {
    use std::net::ToSocketAddrs;
    let sock = match UdpSocket::bind("0.0.0.0:0") {
        Ok(s) => s,
        Err(_) => return (NatKind::Unknown, None),
    };
    let mut queried = std::collections::HashSet::new();
    let mut mappings = Vec::new();
    for server in servers {
        let Some(addr) = server
            .to_socket_addrs()
            .ok()
            .and_then(|mut addrs| addrs.find(SocketAddr::is_ipv4))
        else {
            continue;
        };
        if !queried.insert(addr) {
            continue;
        }
        if let Ok(mapping) = stun_query_on_socket(&sock, addr, Duration::from_secs(2)) {
            mappings.push(mapping);
            if mappings.len() >= 3 {
                break;
            }
        }
    }

    if mappings.is_empty() {
        return (NatKind::Unknown, None);
    }
    let first = mappings[0];
    let local = local_ipv4()
        .zip(sock.local_addr().ok())
        .map(|(ip, addr)| SocketAddr::from((ip, addr.port())));

    // 只有 1 个结果无法判定是否对称，但能判断是否公网
    if mappings.len() == 1 {
        if Some(first) == local {
            return (NatKind::OpenInternet, Some(first));
        }
        return (NatKind::Unknown, Some(first));
    }

    let ports: std::collections::HashSet<u16> = mappings.iter().map(|m| m.port()).collect();
    let ips: std::collections::HashSet<IpAddr> = mappings.iter().map(|m| m.ip()).collect();

    // 不同的公网 IP 无法仅凭端口比较得出映射类型。
    if ips.len() > 1 {
        return (NatKind::Unknown, Some(first));
    }

    if Some(first) == local {
        (NatKind::OpenInternet, Some(first))
    } else if ports.len() == 1 {
        (NatKind::Cone, Some(first))
    } else {
        (NatKind::Symmetric, Some(first))
    }
}

/// 兼容单服务器接口
pub fn detect_nat(server: &str) -> (NatKind, Option<SocketAddr>) {
    let list: Vec<&str> = std::iter::once(server).chain(DEFAULT_STUN.iter().copied()).collect();
    detect_nat_same_socket(&list)
}

/// 本机首选内网/出口 IPv4
///
/// 注意：若装了 Clash/V2Ray 等 TUN 代理，默认路由会被代理网卡抢占，
/// `connect()` 探测拿到的会是 TUN 网卡地址（如 198.18.0.1），而非真实 LAN 地址。
/// 这里优先返回真实的 192.168/10./172.16-31 网段地址。
pub fn local_ipv4() -> Option<Ipv4Addr> {
    // 先尝试枚举所有本地地址，挑一个私有且非 TUN 的
    let candidates = local_ipv4_all();
    // 优先 RFC1918 私有地址（排除 198.18/15 这类 TUN/基准测试网段）
    for ip in &candidates {
        if is_rfc1918(*ip) {
            return Some(*ip);
        }
    }
    // 退而求其次：任何非回环、非 TUN 的地址
    for ip in &candidates {
        if !ip.is_loopback() && !is_tun_range(*ip) {
            return Some(*ip);
        }
    }
    // 最后才用 connect 探测
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("223.5.5.5:80").ok()?;
    match s.local_addr().ok()?.ip() {
        IpAddr::V4(v) => Some(v),
        _ => None,
    }
}

/// 198.18.0.0/15 是 RFC2544 基准测试网段，Clash TUN 默认用它
pub fn is_tun_range(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 198 && (o[1] == 18 || o[1] == 19)
}

pub fn is_rfc1918(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    (o[0] == 10)
        || (o[0] == 172 && (16..=31).contains(&o[1]))
        || (o[0] == 192 && o[1] == 168)
}

/// 枚举本机可用 IPv4（仅网卡处于 Up 状态、跳过回环与 169.254 链路本地）
///
/// 早期版本用 `powershell Get-NetIPAddress` 取地址，两个问题：
///   * 启动要多花 0.6~1.2 秒（界面首帧白屏）
///   * 会顺带把 169.254.x、TUN 地址、已断开的适配器全带出来，
///     界面上看着像"本机有好几个地址"，用户不知道该用哪个
/// 直接用 GetAdaptersAddresses 一次拿到干净的列表。
#[cfg(windows)]
pub fn local_ipv4_all() -> Vec<Ipv4Addr> {
    use windows::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
        GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

    let mut out: Vec<Ipv4Addr> = Vec::new();
    const IF_OPER_STATUS_UP: i32 = 1;

    unsafe {
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
        let mut size: u32 = 16 * 1024;
        let mut buf: Vec<u8> = vec![0u8; size as usize];
        let mut ret = GetAdaptersAddresses(
            AF_INET.0 as u32,
            flags,
            None,
            Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
            &mut size,
        );
        if ret == windows::Win32::Foundation::ERROR_BUFFER_OVERFLOW.0 {
            buf = vec![0u8; size as usize];
            ret = GetAdaptersAddresses(
                AF_INET.0 as u32,
                flags,
                None,
                Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
                &mut size,
            );
        }
        if ret != 0 {
            return out;
        }

        let mut cur = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !cur.is_null() {
            let a = &*cur;
            let up = a.OperStatus.0 == IF_OPER_STATUS_UP;
            if up {
                let mut ua = a.FirstUnicastAddress;
                while !ua.is_null() {
                    let u = &*ua;
                    let sa = u.Address.lpSockaddr;
                    if !sa.is_null() && (*sa).sa_family == AF_INET {
                        let sin = &*(sa as *const SOCKADDR_IN);
                        let o = sin.sin_addr.S_un.S_addr.to_ne_bytes();
                        let ip = Ipv4Addr::new(o[0], o[1], o[2], o[3]);
                        if !ip.is_loopback()
                            && !ip.is_link_local()
                            && !ip.is_unspecified()
                            && !is_tun_range(ip)
                        {
                            out.push(ip);
                        }
                    }
                    ua = u.Next;
                }
            }
            cur = a.Next;
        }
    }

    // 内网地址排前面，虚拟网卡（VMware/Hyper-V 的 192.168.x 也可能是虚拟的）排后面
    out.sort_by_key(|ip| {
        let o = ip.octets();
        let virtual_like = (o[0] == 192 && o[1] == 168 && o[2] != 50)
            || (o[0] == 172 && (17..=31).contains(&o[1]));
        (virtual_like as u8, o)
    });
    out.dedup();
    out
}

#[cfg(all(target_os = "macos", feature = "udp-relay"))]
pub fn local_ipv4_all() -> Vec<Ipv4Addr> {
    let mut interfaces = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut interfaces) } != 0 {
        return Vec::new();
    }
    let mut addresses = Vec::new();
    let mut current = interfaces;
    // getifaddrs owns the list and sockaddr storage until freeifaddrs.
    while let Some(interface) = unsafe { current.as_ref() } {
        current = interface.ifa_next;
        if interface.ifa_flags & (libc::IFF_UP as u32) == 0 {
            continue;
        }
        let Some(address) = (unsafe { interface.ifa_addr.as_ref() }) else {
            continue;
        };
        if i32::from(address.sa_family) != libc::AF_INET {
            continue;
        }
        let address = unsafe { &*interface.ifa_addr.cast::<libc::sockaddr_in>() };
        let ip = Ipv4Addr::from(address.sin_addr.s_addr.to_ne_bytes());
        if !ip.is_unspecified() && !ip.is_loopback() && !ip.is_link_local()
            && !ip.is_multicast() && !is_tun_range(ip)
        {
            addresses.push(ip);
        }
    }
    unsafe { libc::freeifaddrs(interfaces) };
    addresses.sort_unstable_by_key(|ip| (!is_rfc1918(*ip), *ip));
    addresses.dedup();
    addresses
}

#[cfg(not(any(windows, all(target_os = "macos", feature = "udp-relay"))))]
pub fn local_ipv4_all() -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    use std::process::Command;
    if let Ok(o) = Command::new("sh").args(["-c", "hostname -I"]).output() {
        for tok in String::from_utf8_lossy(&o.stdout).split_whitespace() {
            if let Ok(ip) = tok.parse::<Ipv4Addr>() {
                if !ip.is_loopback() && !ip.is_link_local() {
                    out.push(ip);
                }
            }
        }
    }
    out
}

pub fn is_private(ip: Ipv4Addr) -> bool {
    ip.is_private() || ip.is_loopback() || ip.is_link_local() || ip.is_unspecified()
}

// ───────────────────────────── UPnP IGD ─────────────────────────────

fn http_request(host: &str, port: u16, request: &str, timeout: Duration) -> Result<String, String> {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    let addr = format!("{host}:{port}");
    let mut s = TcpStream::connect_timeout(
        &addr
            .to_socket_addrs_first()
            .ok_or_else(|| format!("无法解析 {addr}"))?,
        timeout,
    )
    .map_err(|e| format!("连接 {addr} 失败: {e}"))?;
    s.set_read_timeout(Some(timeout)).ok();
    s.set_write_timeout(Some(timeout)).ok();
    s.write_all(request.as_bytes())
        .map_err(|e| format!("写入失败: {e}"))?;
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        match s.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if buf.len() > 64 * 1024 {
                    break;
                }
                // 简单判断响应结束
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    let body_start = buf
                        .windows(4)
                        .position(|w| w == b"\r\n\r\n")
                        .map(|p| p + 4)
                        .unwrap_or(0);
                    let head = String::from_utf8_lossy(&buf[..body_start]).to_ascii_lowercase();
                    if let Some(cl) = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .and_then(|v| v.trim().parse::<usize>().ok())
                    {
                        if buf.len() >= body_start + cl {
                            break;
                        }
                    } else {
                        break;
                    }
                }
            }
            Err(_) => break,
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

trait ToSockAddrFirst {
    fn to_socket_addrs_first(&self) -> Option<SocketAddr>;
}
impl ToSockAddrFirst for String {
    fn to_socket_addrs_first(&self) -> Option<SocketAddr> {
        use std::net::ToSocketAddrs;
        self.to_socket_addrs().ok()?.next()
    }
}

pub struct IgdDevice {
    pub location: String,
    pub control_url: String,
    pub service_type: String,
    pub local_ip: Ipv4Addr,
}

/// SSDP 发现 UPnP 网关
pub fn ssdp_discover(timeout: Duration) -> Option<String> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.set_read_timeout(Some(timeout)).ok();
    sock.set_broadcast(true).ok();
    let msg = "M-SEARCH * HTTP/1.1\r\n\
               HOST: 239.255.255.250:1900\r\n\
               MAN: \"ssdp:discover\"\r\n\
               MX: 2\r\n\
               ST: urn:schemas-upnp-org:device:InternetGatewayDevice:1\r\n\r\n";
    sock.send_to(msg.as_bytes(), "239.255.255.250:1900").ok()?;

    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 2048];
    while Instant::now() < deadline {
        match sock.recv_from(&mut buf) {
            Ok((n, _)) => {
                let text = String::from_utf8_lossy(&buf[..n]);
                for line in text.lines() {
                    if line.to_ascii_lowercase().starts_with("location:") {
                        return Some(line[9..].trim().to_string());
                    }
                }
            }
            Err(_) => break,
        }
    }
    None
}

fn parse_url_parts(url: &str) -> Option<(String, u16, String)> {
    let rest = url.strip_prefix("http://")?;
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse().ok()?),
        None => (hostport.to_string(), 80),
    };
    Some((host, port, path.to_string()))
}

/// 从设备描述里找 WANIPConnection / WANPPPConnection 控制地址
pub fn load_igd(location: &str, local_ip: Ipv4Addr) -> Option<IgdDevice> {
    let (host, port, path) = parse_url_parts(location)?;
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n"
    );
    let resp = http_request(&host, port, &req, Duration::from_secs(3)).ok()?;
    let body_start = resp.find("\r\n\r\n")? + 4;
    let body = &resp[body_start..];

    // 找 WANIPConnection / WANPPPConnection 的 controlURL
    for stype in [
        "urn:schemas-upnp-org:service:WANIPConnection:1",
        "urn:schemas-upnp-org:service:WANIPConnection:2",
        "urn:schemas-upnp-org:service:WANPPPConnection:1",
    ] {
        if let Some(pos) = body.find(stype) {
            let window = &body[pos..(pos + 2000).min(body.len())];
            if let Some(cpos) = window.find("<controlURL>") {
                let rest = &window[cpos + 12..];
                if let Some(end) = rest.find("</controlURL>") {
                    let ctrl = rest[..end].trim();
                    let full = if ctrl.starts_with("http://") {
                        ctrl.to_string()
                    } else if ctrl.starts_with('/') {
                        format!("http://{host}:{port}{ctrl}")
                    } else {
                        format!("http://{host}:{port}/{ctrl}")
                    };
                    return Some(IgdDevice {
                        location: location.to_string(),
                        control_url: full,
                        service_type: stype.to_string(),
                        local_ip,
                    });
                }
            }
        }
    }
    None
}

fn soap_call(dev: &IgdDevice, action: &str, args: &str) -> Result<String, String> {
    let (host, port, path) = parse_url_parts(&dev.control_url)
        .ok_or_else(|| "控制地址格式错误".to_string())?;
    let body = format!(
        r#"<?xml version="1.0"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">
<s:Body><u:{action} xmlns:u="{st}">{args}</u:{action}></s:Body>
</s:Envelope>"#,
        action = action,
        st = dev.service_type,
        args = args
    );
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}:{port}\r\nContent-Type: text/xml; charset=\"utf-8\"\r\nSOAPAction: \"{st}#{action}\"\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n{body}",
        path = path,
        host = host,
        port = port,
        st = dev.service_type,
        action = action,
        len = body.len(),
        body = body
    );
    let resp = http_request(&host, port, &req, Duration::from_secs(4))?;
    if resp.starts_with("HTTP/1.1 200") || resp.starts_with("HTTP/1.0 200") {
        Ok(resp)
    } else {
        let first = resp.lines().next().unwrap_or("").to_string();
        Err(format!("SOAP 失败: {first}"))
    }
}

pub fn get_external_ip(dev: &IgdDevice) -> Result<Ipv4Addr, String> {
    let resp = soap_call(dev, "GetExternalIPAddress", "")?;
    let marker = "<NewExternalIPAddress>";
    let p = resp
        .find(marker)
        .ok_or_else(|| "响应无外部 IP 字段".to_string())?;
    let rest = &resp[p + marker.len()..];
    let e = rest
        .find("</NewExternalIPAddress>")
        .ok_or_else(|| "字段未闭合".to_string())?;
    rest[..e]
        .trim()
        .parse()
        .map_err(|_| format!("IP 解析失败: {}", &rest[..e]))
}

pub fn add_port_mapping(
    dev: &IgdDevice,
    external_port: u16,
    internal_port: u16,
    proto: &str,
    desc: &str,
    lease_secs: u32,
) -> Result<(), String> {
    let args = format!(
        "<NewRemoteHost></NewRemoteHost>\
         <NewExternalPort>{external_port}</NewExternalPort>\
         <NewProtocol>{proto}</NewProtocol>\
         <NewInternalPort>{internal_port}</NewInternalPort>\
         <NewInternalClient>{ip}</NewInternalClient>\
         <NewEnabled>1</NewEnabled>\
         <NewPortMappingDescription>{desc}</NewPortMappingDescription>\
         <NewLeaseDuration>{lease_secs}</NewLeaseDuration>",
        external_port = external_port,
        proto = proto,
        internal_port = internal_port,
        ip = dev.local_ip,
        desc = desc,
        lease_secs = lease_secs
    );
    soap_call(dev, "AddPortMapping", &args).map(|_| ())
}

pub fn delete_port_mapping(dev: &IgdDevice, external_port: u16, proto: &str) -> Result<(), String> {
    let args = format!(
        "<NewRemoteHost></NewRemoteHost>\
         <NewExternalPort>{external_port}</NewExternalPort>\
         <NewProtocol>{proto}</NewProtocol>"
    );
    soap_call(dev, "DeletePortMapping", &args).map(|_| ())
}

/// 一步到位：发现网关 → 映射 → 返回公网地址
pub fn try_upnp_map(port: u16, proto: &str) -> Result<(Ipv4Addr, IgdDevice), String> {
    let local = local_ipv4().ok_or_else(|| "无法确定本机内网地址".to_string())?;
    let location = ssdp_discover(Duration::from_secs(3))
        .ok_or_else(|| "SSDP 未发现 UPnP 网关（路由器可能关闭了 UPnP）".to_string())?;
    let dev = load_igd(&location, local)
        .ok_or_else(|| format!("网关不提供 WANIPConnection 服务（{location}）"))?;
    add_port_mapping(&dev, port, port, proto, "RCRemote", 0)?;
    let ext = get_external_ip(&dev)?;
    if ext.is_unspecified() || ext.is_loopback() {
        return Err(format!("网关返回的外部 IP 无效: {ext}"));
    }
    Ok((ext, dev))
}

// ───────────────────────── 连接码（手工信令）─────────────────────────

/// 连接码：RCR1:<host>:<port>:<token> 的 base32 变体，便于口头/聊天传递
pub fn encode_code(host: &str, port: u16, token: &str) -> String {
    let raw = format!("RCR1|{host}|{port}|{token}");
    base32_encode(raw.as_bytes())
}

pub fn decode_code(code: &str) -> Result<(String, u16, String), String> {
    let cleaned: String = code
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect();
    let bytes = base32_decode(&cleaned).ok_or_else(|| "连接码格式错误".to_string())?;
    let text = String::from_utf8(bytes).map_err(|_| "连接码内容损坏".to_string())?;
    let parts: Vec<&str> = text.split('|').collect();
    if parts.len() != 4 || parts[0] != "RCR1" {
        return Err("不是有效的 RCRemote 连接码".into());
    }
    let host = parts[1].to_string();
    let port = parts[2].parse::<u16>().map_err(|_| "端口无效".to_string())?;
    let token = parts[3].to_string();
    Ok((host, port, token))
}

const B32: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

fn base32_encode(data: &[u8]) -> String {
    let mut out = String::new();
    let mut buffer: u32 = 0;
    let mut bits = 0;
    for &b in data {
        buffer = (buffer << 8) | b as u32;
        bits += 8;
        while bits >= 5 {
            let idx = ((buffer >> (bits - 5)) & 0x1F) as usize;
            out.push(B32[idx] as char);
            bits -= 5;
        }
    }
    if bits > 0 {
        let idx = ((buffer << (5 - bits)) & 0x1F) as usize;
        out.push(B32[idx] as char);
    }
    // 每 4 个字符插一个分隔，便于抄写
    let mut grouped = String::new();
    for (i, c) in out.chars().enumerate() {
        if i > 0 && i % 4 == 0 {
            grouped.push('-');
        }
        grouped.push(c);
    }
    grouped
}

fn base32_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut buffer: u32 = 0;
    let mut bits = 0;
    for c in s.bytes() {
        let v = B32.iter().position(|&x| x == c.to_ascii_uppercase())? as u32;
        buffer = (buffer << 5) | v;
        bits += 5;
        if bits >= 8 {
            out.push(((buffer >> (bits - 8)) & 0xFF) as u8);
            bits -= 8;
        }
    }
    Some(out)
}

#[cfg(test)]
mod stun_tests {
    use super::*;

    fn attribute(message: &mut Vec<u8>, kind: u16, value: &[u8]) {
        message.extend_from_slice(&kind.to_be_bytes());
        message.extend_from_slice(&(value.len() as u16).to_be_bytes());
        message.extend_from_slice(value);
        let padding = value.len().next_multiple_of(4) - value.len();
        message.resize(message.len() + padding, 0);
        let length = (message.len() - 20) as u16;
        message[2..4].copy_from_slice(&length.to_be_bytes());
    }

    fn response(tx: &[u8; 12], port: u16) -> Vec<u8> {
        let mut message = build_binding_request(tx);
        message[..2].copy_from_slice(&0x0101u16.to_be_bytes());
        let [high, low] = (port ^ 0x2112).to_be_bytes();
        attribute(&mut message, 0x0020, &[0, 1, high, low, 94, 18, 164, 67]);
        message
    }

    #[test]
    fn parses_rfc5769_ipv4_response_and_verifies_fingerprint() {
        const TX: [u8; 12] = [
            0xb7, 0xe7, 0xa7, 0x01, 0xbc, 0x34, 0xd6, 0x86, 0xfa, 0x87, 0xdf, 0xae,
        ];
        let mut message = [
            0x01, 0x01, 0x00, 0x3c, 0x21, 0x12, 0xa4, 0x42, 0xb7, 0xe7, 0xa7, 0x01, 0xbc, 0x34,
            0xd6, 0x86, 0xfa, 0x87, 0xdf, 0xae, 0x80, 0x22, 0x00, 0x0b, 0x74, 0x65, 0x73, 0x74,
            0x20, 0x76, 0x65, 0x63, 0x74, 0x6f, 0x72, 0x20, 0x00, 0x20, 0x00, 0x08, 0x00, 0x01,
            0xa1, 0x47, 0xe1, 0x12, 0xa6, 0x43, 0x00, 0x08, 0x00, 0x14, 0x2b, 0x91, 0xf5, 0x99,
            0xfd, 0x9e, 0x90, 0xc3, 0x8c, 0x74, 0x89, 0xf9, 0x2a, 0xf9, 0xba, 0x53, 0xf0, 0x6b,
            0xe7, 0xd7, 0x80, 0x28, 0x00, 0x04, 0xc0, 0x7d, 0x4c, 0x96,
        ];
        assert_eq!(
            parse_binding_response(&message, &TX),
            Some(Ok("192.0.2.1:32853".parse().unwrap()))
        );
        message[79] ^= 1;
        assert_eq!(parse_binding_response(&message, &TX), None);
    }

    #[test]
    fn prefers_xor_mapping_and_decodes_ipv6_and_legacy_mapping() {
        let tx = [0x5a; 12];
        let mut message = build_binding_request(&tx);
        message[..2].copy_from_slice(&0x0101u16.to_be_bytes());
        attribute(&mut message, 0x0001, &[0, 1, 0, 9, 127, 0, 0, 1]);
        assert_eq!(
            parse_binding_response(&message, &tx),
            Some(Ok("127.0.0.1:9".parse().unwrap()))
        );
        // Fixed XOR encoding for [2001:db8::1]:3478 and the transaction above.
        attribute(
            &mut message,
            0x0020,
            &[
                0, 2, 0x2c, 0x84, 0x01, 0x13, 0xa9, 0xfa, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a,
                0x5a, 0x5a, 0x5a, 0x5a, 0x5b,
            ],
        );
        assert_eq!(
            parse_binding_response(&message, &tx),
            Some(Ok("[2001:db8::1]:3478".parse().unwrap()))
        );
    }

    #[test]
    fn rejects_bad_headers_lengths_and_malformed_suffix_after_mapping() {
        let tx = [7; 12];
        let valid = response(&tx, 4321);
        for size in 0..valid.len() {
            assert_eq!(parse_binding_response(&valid[..size], &tx), None);
        }
        for index in [0, 3, 4, 8, 23, 25] {
            let mut malformed = valid.clone();
            malformed[index] ^= 0xff;
            assert_eq!(parse_binding_response(&malformed, &tx), None);
        }
        let mut trailing = valid.clone();
        trailing.push(0);
        assert_eq!(parse_binding_response(&trailing, &tx), None);

        let mut malformed = valid;
        attribute(&mut malformed, 0x8022, &[1]);
        malformed[35] = 5;
        assert_eq!(parse_binding_response(&malformed, &tx), None);

        let mut error = build_binding_request(&tx);
        error[..2].copy_from_slice(&0x0111u16.to_be_bytes());
        attribute(&mut error, 0x0009, &[0, 0, 4, 0]);
        assert_eq!(parse_binding_response(&error, &tx), Some(Err(400)));
    }

    fn receive_request(server: &UdpSocket) -> ([u8; 12], SocketAddr) {
        let mut buf = [0; 64];
        let (size, source) = server.recv_from(&mut buf).unwrap();
        let tx = buf[8..20].try_into().unwrap();
        assert_eq!(&buf[..size], build_binding_request(&tx));
        (tx, source)
    }

    #[test]
    fn reuses_port_and_skips_wrong_source_transaction_and_invalid_datagrams() {
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        let first = UdpSocket::bind("127.0.0.1:0").unwrap();
        let second = UdpSocket::bind("127.0.0.1:0").unwrap();
        let impostor = UdpSocket::bind("127.0.0.1:0").unwrap();
        let original_timeout = Some(Duration::from_millis(125));
        client.set_read_timeout(original_timeout).unwrap();
        // The kernel rounds SO_RCVTIMEO to its timer tick.
        let original_timeout = client.read_timeout().unwrap();
        let client_addr = client.local_addr().unwrap();
        let first_addr = first.local_addr().unwrap();
        let second_addr = second.local_addr().unwrap();
        for server in [&first, &second] {
            server
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
        }
        let worker = std::thread::spawn(move || {
            let (first_tx, source) = receive_request(&first);
            assert_eq!(source, client_addr);
            first.send_to(&response(&first_tx, 4321), source).unwrap();

            let (tx, source) = receive_request(&second);
            assert_eq!(source, client_addr);
            assert_ne!(tx, first_tx);
            impostor.send_to(&response(&tx, 5001), source).unwrap();
            second.send_to(&response(&first_tx, 5002), source).unwrap();
            second.send_to(&[0; 20], source).unwrap();
            second.send_to(&response(&tx, 5432), source).unwrap();
        });

        for (server, port) in [(first_addr, 4321), (second_addr, 5432)] {
            assert_eq!(
                stun_query_on_socket(&client, server, Duration::from_secs(2)).unwrap(),
                SocketAddr::from(([127, 0, 0, 1], port)),
            );
            assert_eq!(client.read_timeout().unwrap(), original_timeout);
            assert!(client.peer_addr().is_err());
        }
        worker.join().unwrap();
    }

    #[test]
    fn timeout_restores_blocking_socket_options() {
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
        let err = stun_query_on_socket(
            &client,
            silent.local_addr().unwrap(),
            Duration::from_millis(50),
        )
        .unwrap_err();
        assert_eq!(err, "STUN 查询超时");
        assert_eq!(client.read_timeout().unwrap(), None);
    }
}
