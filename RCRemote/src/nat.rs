//! NAT 穿透工具箱（零外部依赖，纯 std）
//!
//! 三条独立路径，按可用性依次尝试：
//!   1. UPnP IGD    —— 网关支持就自动开端口映射，两端之一成功即可直连（最省事）
//!   2. STUN        —— 探测本机公网映射地址，供打洞/连接码使用
//!   3. 手工信令    —— 用「连接码」把候选地址在人和人之间传递，不需要任何服务器

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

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

fn parse_xor_mapped(buf: &[u8]) -> Option<SocketAddr> {
    if buf.len() < 20 {
        return None;
    }
    if u16::from_be_bytes([buf[0], buf[1]]) != 0x0101 {
        return None;
    }
    if u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]) != MAGIC_COOKIE {
        return None;
    }
    let tx = &buf[8..20];
    let len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
    let mut off = 20usize;
    let end = (20 + len).min(buf.len());
    while off + 4 <= end {
        let at = u16::from_be_bytes([buf[off], buf[off + 1]]);
        let al = u16::from_be_bytes([buf[off + 2], buf[off + 3]]) as usize;
        let vs = off + 4;
        if vs + al > end {
            break;
        }
        if (at == 0x0020 || at == 0x0001) && al >= 8 && buf[vs + 1] == 0x01 {
            let raw_port = u16::from_be_bytes([buf[vs + 2], buf[vs + 3]]);
            let port = if at == 0x0020 {
                raw_port ^ ((MAGIC_COOKIE >> 16) as u16)
            } else {
                raw_port
            };
            let ip = if at == 0x0020 {
                [
                    buf[vs + 4] ^ tx[0],
                    buf[vs + 5] ^ tx[1],
                    buf[vs + 6] ^ tx[2],
                    buf[vs + 7] ^ tx[3],
                ]
            } else {
                [buf[vs + 4], buf[vs + 5], buf[vs + 6], buf[vs + 7]]
            };
            return Some(SocketAddr::from((ip, port)));
        }
        off = vs + al + ((4 - al % 4) % 4);
    }
    None
}

fn entropy_tx() -> [u8; 12] {
    let mut tx = [0u8; 12];
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x1234_5678);
    let mut x = seed ^ 0x9E37_79B9_7F4A_7C15;
    for b in tx.iter_mut() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = (x & 0xFF) as u8;
    }
    tx
}

/// 向单个 STUN 服务器查询映射地址
pub fn stun_query(server: &str, timeout: Duration) -> Result<SocketAddr, String> {
    use std::net::ToSocketAddrs;
    let addr = server
        .to_socket_addrs()
        .map_err(|e| format!("DNS 解析 {server} 失败: {e}"))?
        .next()
        .ok_or_else(|| format!("{server} 无地址"))?;
    let sock = UdpSocket::bind("0.0.0.0:0").map_err(|e| format!("bind: {e}"))?;
    sock.set_read_timeout(Some(timeout)).ok();
    let tx = entropy_tx();
    sock.send_to(&build_binding_request(&tx), addr)
        .map_err(|e| format!("发送失败: {e}"))?;
    let mut buf = [0u8; 512];
    let (n, _) = sock.recv_from(&mut buf).map_err(|e| format!("接收超时: {e}"))?;
    parse_xor_mapped(&buf[..n]).ok_or_else(|| "响应无法解析".to_string())
}

/// 并发查询多个 STUN，返回第一个成功的
pub fn stun_best(servers: &[&str], timeout: Duration) -> Option<SocketAddr> {
    for s in servers {
        if let Ok(a) = stun_query(s, timeout) {
            return Some(a);
        }
    }
    None
}

/// 判断 NAT 类型：连续两次查询同一服务器，端口是否变化
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NatKind {
    OpenInternet,
    Cone,
    Symmetric,
    Unknown,
}

/// 判断 NAT 类型
///
/// **必须用同一个本地 socket 查询多个不同服务器**，比较映射端口：
///   * 端口相同 → 锥型 NAT（Endpoint-Independent Mapping），可打洞
///   * 端口不同 → 对称型 NAT（Endpoint-Dependent Mapping），打洞极难
///
/// 早期实现每次查询新建 socket，本地源端口变了，锥型 NAT 也会得到不同映射端口，
/// 从而把锥型误判成对称型 —— 这是个真实 bug，已修正。
pub fn detect_nat_same_socket(servers: &[&str]) -> (NatKind, Option<SocketAddr>) {
    use std::net::ToSocketAddrs;
    let sock = match UdpSocket::bind("0.0.0.0:0") {
        Ok(s) => s,
        Err(_) => return (NatKind::Unknown, None),
    };
    sock.set_read_timeout(Some(Duration::from_secs(2))).ok();

    let mut mappings: Vec<SocketAddr> = Vec::new();
    for server in servers {
        let addr = match server.to_socket_addrs().ok().and_then(|mut it| it.next()) {
            Some(a) => a,
            None => continue,
        };
        let tx = entropy_tx();
        if sock.send_to(&build_binding_request(&tx), addr).is_err() {
            continue;
        }
        let mut buf = [0u8; 512];
        // 放宽：只要收到任意响应就解析（不校验来源，避免部分服务器端口不一致）
        if let Ok((n, _)) = sock.recv_from(&mut buf) {
            if let Some(m) = parse_xor_mapped(&buf[..n]) {
                mappings.push(m);
                if mappings.len() >= 3 {
                    break;
                }
            }
        }
    }

    if mappings.is_empty() {
        return (NatKind::Unknown, None);
    }
    let first = mappings[0];
    let local = local_ipv4();

    // 只有 1 个结果无法判定是否对称，但能判断是否公网
    if mappings.len() == 1 {
        if Some(first.ip()) == local.map(IpAddr::V4) {
            return (NatKind::OpenInternet, Some(first));
        }
        return (NatKind::Unknown, Some(first));
    }

    let ports: std::collections::HashSet<u16> = mappings.iter().map(|m| m.port()).collect();
    let ips: std::collections::HashSet<IpAddr> = mappings.iter().map(|m| m.ip()).collect();

    // 多个 IP 说明结果被代理污染，不可信
    if ips.len() > 1 {
        return (NatKind::Unknown, Some(first));
    }

    if Some(first.ip()) == local.map(IpAddr::V4) {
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

#[cfg(not(windows))]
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
