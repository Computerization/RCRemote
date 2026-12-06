//! 连接码（Connection Code）
//!
//! 把「地址 + 端口 + 令牌」压成一串可抄写/复制粘贴的短码，免去让用户
//! 同时记三个字段的麻烦。
//!
//! 格式：`RCR1` + base32( host | port | token )，每 4 字符一组用 `-` 分隔。
//! 例：`Q2D9-K7MX-4PNZ-W8CR-...`（首段固定 `RCR1` 时省略）
//!
//! 设计取舍：
//!   * 用 base32 而非 base64：避免 `0/O`、`1/l/I` 混淆，适合口头/手抄
//!   * 带校验位：抄错一位能立刻发现，而不是连不上再排查地址
//!   * 兼容旧格式：直接输入 `ip:port` 或纯令牌也能解析

use crate::crypto::gen_token;

const B32: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789"; // 去掉 I O 0 1

/// 简单校验位：对内容做 FNV-1a，取 2 个 base32 字符
fn checksum(data: &[u8]) -> String {
    let mut h: u32 = 0x811C_9DC5;
    for &b in data {
        h ^= b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    let c1 = B32[((h >> 8) & 0x1F) as usize] as char;
    let c2 = B32[(h & 0x1F) as usize] as char;
    format!("{c1}{c2}")
}

fn b32_encode(data: &[u8]) -> String {
    let mut out = String::new();
    let mut buf: u32 = 0;
    let mut bits = 0u32;
    for &b in data {
        buf = (buf << 8) | b as u32;
        bits += 8;
        while bits >= 5 {
            out.push(B32[((buf >> (bits - 5)) & 0x1F) as usize] as char);
            bits -= 5;
        }
    }
    if bits > 0 {
        out.push(B32[((buf << (5 - bits)) & 0x1F) as usize] as char);
    }
    out
}

fn b32_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf: u32 = 0;
    let mut bits = 0u32;
    for c in s.bytes() {
        // 容忍用户输入了已删除的易混字符
        let c = match c.to_ascii_uppercase() {
            b'O' => b'Q',
            b'I' => b'J',
            b'1' => b'J',
            b'0' => b'Q',
            other => other,
        };
        let idx = B32.iter().position(|&x| x == c)? as u32;
        buf = (buf << 5) | idx;
        bits += 5;
        if bits >= 8 {
            out.push(((buf >> (bits - 8)) & 0xFF) as u8);
            bits -= 8;
        }
    }
    Some(out)
}

fn group(s: &str) -> String {
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && i % 4 == 0 {
            out.push('-');
        }
        out.push(c);
    }
    out
}

/// 生成连接码
pub fn encode(host: &str, port: u16, token: &str) -> String {
    let raw = format!("{host}|{port}|{token}");
    let body = b32_encode(raw.as_bytes());
    let cs = checksum(raw.as_bytes());
    // 第一段固定为 "RCR"，代码体 + 校验
    format!("RCR-{}", group(&format!("{body}{cs}")))
}

// ─────────────────────── 紧凑码 v2（推荐） ───────────────────────
//
// 旧格式把 "ip|port|token" 当字符串编码，长度随 IP 位数浮动，实际输出 60+ 字符，
// 手抄不现实。v2 直接位打包：
//     4 字节 IPv4 + 2 字节端口 + 12 字符令牌(每字符 5 bit = 60 bit) = 108 bit
//     → base32 22 字符 + 2 字符校验 = 24 字符 → 6 组 = "RCR-XXXX-…-XXXX"
//
// 这样一份码只 28 个字符，复制粘贴一步到位，抄错一位也能立刻被校验位抓住。

fn bits_writer_push(out: &mut String, acc: &mut u32, bits: &mut u32, value: u32, nbits: u32) {
    *acc = (*acc << nbits) | (value & ((1u32 << nbits) - 1));
    *bits += nbits;
    while *bits >= 5 {
        out.push(B32[((*acc >> (*bits - 5)) & 0x1F) as usize] as char);
        *bits -= 5;
    }
}

/// 生成紧凑连接码（IPv4 内网/公网地址皆可）
pub fn encode_compact(ip: std::net::Ipv4Addr, port: u16, token: &str) -> Result<String, String> {
    let tok: Vec<u8> = token
        .chars()
        .filter(|c| *c != '-' && !c.is_whitespace())
        .map(|c| c.to_ascii_uppercase() as u8)
        .collect();
    if tok.len() != 12 {
        return Err("令牌长度必须为 12 个字符".into());
    }
    let mut idx = Vec::with_capacity(12);
    for &c in &tok {
        let c = match c {
            b'O' => b'Q',
            b'I' => b'J',
            b'1' => b'J',
            b'0' => b'Q',
            other => other,
        };
        match B32.iter().position(|&x| x == c) {
            Some(p) => idx.push(p as u32),
            None => return Err(format!("令牌含非法字符 {}", c as char)),
        }
    }

    let mut out = String::with_capacity(24);
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    let o = ip.octets();
    bits_writer_push(&mut out, &mut acc, &mut bits, o[0] as u32, 8);
    bits_writer_push(&mut out, &mut acc, &mut bits, o[1] as u32, 8);
    bits_writer_push(&mut out, &mut acc, &mut bits, o[2] as u32, 8);
    bits_writer_push(&mut out, &mut acc, &mut bits, o[3] as u32, 8);
    bits_writer_push(&mut out, &mut acc, &mut bits, port as u32, 16);
    for v in &idx {
        bits_writer_push(&mut out, &mut acc, &mut bits, *v, 5);
    }
    // 收尾：剩余不足 5 位的补零成一组
    if bits > 0 {
        out.push(B32[((acc << (5 - bits)) & 0x1F) as usize] as char);
    }
    while out.len() < 22 {
        out.push('A');
    }
    let cs = checksum(out.as_bytes());
    Ok(format!("RCR-{}", group(&format!("{out}{cs}"))))
}

/// 解紧凑连接码。返回 None 表示形态不匹配（交由其它解析分支处理）。
fn decode_compact(s: &str) -> Option<Result<CodeInfo, String>> {
    let body: String = s
        .chars()
        .filter(|c| *c != '-' && !c.is_whitespace())
        .collect::<String>()
        .to_ascii_uppercase();
    let body = body.strip_prefix("RCR")?;
    if body.len() != 24 || !body.is_ascii() {
        return None;
    }
    let (payload, cs_got) = body.split_at(22);

    // 先做校验：抄错一位就应该立刻报错，而不是解出一堆垃圾坐标
    let cs_want = checksum(payload.as_bytes());
    if cs_want != cs_got {
        return Some(Err(format!(
            "连接码校验失败（应为 …{cs_want}，读到 …{cs_got}），可能有字符抄错"
        )));
    }

    // 把 22 个 base32 字符展开成 110 bit 的位流，再按固定位宽切字段：
    //   [0,32)  IPv4   [32,48) 端口   [48,108) 12×5bit 令牌字符
    let mut bitbuf: Vec<bool> = Vec::with_capacity(110);
    for c in payload.bytes() {
        let c = match c {
            b'O' => b'Q',
            b'I' => b'J',
            b'1' => b'J',
            b'0' => b'Q',
            other => other,
        };
        let v = match B32.iter().position(|&x| x == c) {
            Some(p) => p as u32,
            None => return Some(Err(format!("连接码含非法字符 {}", c as char))),
        };
        for k in (0..5).rev() {
            bitbuf.push((v >> k) & 1 == 1);
        }
    }
    let take = |from: usize, n: usize| -> u32 {
        let mut v = 0u32;
        for i in 0..n {
            v = (v << 1) | bitbuf[from + i] as u32;
        }
        v
    };
    if bitbuf.len() < 108 {
        return Some(Err("连接码长度不足".into()));
    }
    let ip = std::net::Ipv4Addr::new(
        take(0, 8) as u8,
        take(8, 8) as u8,
        take(16, 8) as u8,
        take(24, 8) as u8,
    );
    let port = take(32, 16) as u16;
    let mut tok = String::with_capacity(12);
    for i in 0..12 {
        tok.push(B32[take(48 + i * 5, 5) as usize] as char);
    }
    Some(Ok(CodeInfo {
        host: ip.to_string(),
        port,
        token: format!("{}-{}-{}", &tok[0..4], &tok[4..8], &tok[8..12]),
        plain_addr: false,
    }))
}

#[derive(Debug, Clone)]
pub struct CodeInfo {
    pub host: String,
    pub port: u16,
    pub token: String,
    /// 是否来自明文 `ip:port` 输入（此时 token 为空）
    pub plain_addr: bool,
}

/// 解析连接码；失败时返回错误原因
pub fn decode(code: &str) -> Result<CodeInfo, String> {
    let s = code.trim();
    if s.is_empty() {
        return Err("连接码为空".into());
    }

    // ---- 兼容：直接输入 ip:port 或纯令牌 ----
    let upper = s.to_ascii_uppercase();

    // 连接码的形态是 "RCR-XXXX-..." 或 "RCRXXXX"。
    // 若以 "R" 开头、且不含 ':'（不是 ip:port）、也不像纯令牌，
    // 那几乎一定是连接码前缀抄错了，必须报错而不是静默当令牌处理，
    // 否则用户只会看到"连不上"而查不出原因。
    let looks_like_code_attempt = upper.starts_with('R') && !s.contains(':');
    if upper.starts_with("RCR") {
        // 正规连接码，走下面分支
    } else if looks_like_code_attempt && upper.len() >= 10 {
        return Err(format!(
            "这不是有效的连接码：应以 RCR 开头（你输入的是 {}…）",
            s.chars().take(3).collect::<String>()
        ));
    }

    if !upper.starts_with("RCR") {
        if let Some((h, p)) = s.rsplit_once(':') {
            if let Ok(port) = p.parse::<u16>() {
                if !h.is_empty() {
                    return Ok(CodeInfo {
                        host: h.to_string(),
                        port,
                        token: String::new(),
                        plain_addr: true,
                    });
                }
            }
        }
        // 纯令牌（配合默认地址）
        return Ok(CodeInfo {
            host: String::new(),
            port: 0,
            token: s.to_string(),
            plain_addr: false,
        });
    }

    // ---- 标准连接码 ----
    // 先试紧凑码（24 字符形态，校验位覆盖的是字符本身）
    if let Some(r) = decode_compact(s) {
        return r;
    }

    let body: String = s
        .chars()
        .filter(|c| *c != '-' && !c.is_whitespace())
        .collect();
    let body = body
        .strip_prefix("RCR")
        .or_else(|| body.strip_prefix("rcr"))
        .unwrap_or(&body)
        .to_string();

    if !body.is_ascii() {
        return Err("连接码含非法字符".into());
    }
    if body.len() < 4 {
        return Err("连接码太短".into());
    }
    let (payload, cs_got) = body.split_at(body.len() - 2);
    let bytes = b32_decode(payload).ok_or_else(|| "连接码含非法字符".to_string())?;
    let cs_want = checksum(&bytes);
    if cs_want != cs_got.to_ascii_uppercase() {
        return Err(format!(
            "连接码校验失败（期望 {cs_want}，读到 {cs_got}），可能有字符抄错"
        ));
    }
    let text = String::from_utf8(bytes).map_err(|_| "连接码内容损坏".to_string())?;
    let parts: Vec<&str> = text.split('|').collect();
    if parts.len() != 3 {
        return Err("连接码结构不正确".into());
    }
    let port = parts[1]
        .parse::<u16>()
        .map_err(|_| "端口字段无效".to_string())?;
    Ok(CodeInfo {
        host: parts[0].to_string(),
        port,
        token: parts[2].to_string(),
        plain_addr: false,
    })
}

/// 快速生成一套「随机令牌 + 连接码」，供被控端启动时展示
pub fn new_session(host: &str, port: u16) -> (String, String) {
    let token = gen_token();
    let code = match host.parse::<std::net::Ipv4Addr>() {
        Ok(ip) => encode_compact(ip, port, &token).unwrap_or_else(|_| encode(host, port, &token)),
        Err(_) => encode(host, port, &token),
    };
    (token, code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let code = encode("192.168.50.211", 9000, "ABCD-EFGH-IJKL");
        let info = decode(&code).unwrap();
        assert_eq!(info.host, "192.168.50.211");
        assert_eq!(info.port, 9000);
        assert_eq!(info.token, "ABCD-EFGH-IJKL");
        assert!(!info.plain_addr);
    }

    #[test]
    fn tamper_detected() {
        let code = encode("10.0.0.5", 9000, "TOKEN-1");
        // 改掉载荷里（跳过 "RCR-" 前缀和分隔符）的一个字符
        let mut chars: Vec<char> = code.chars().collect();
        let pos = chars
            .iter()
            .enumerate()
            .skip(4)
            .find(|(_, c)| c.is_ascii_alphanumeric())
            .map(|(i, _)| i)
            .unwrap();
        chars[pos] = if chars[pos] == 'A' { 'B' } else { 'A' };
        let bad: String = chars.into_iter().collect();
        let r = decode(&bad);
        assert!(r.is_err(), "篡改未被发现: {bad}");
    }

    #[test]
    fn bad_prefix_rejected() {
        // 前缀打错不应被静默当成令牌
        let code = encode("10.0.0.5", 9000, "T");
        let bad = code.replacen("RCR", "RAR", 1);
        let r = decode(&bad);
        assert!(r.is_err(), "错误前缀应被拒绝，实际返回: {:?} (输入 {bad})", r);
    }

    #[test]
    fn plain_addr() {
        let info = decode("192.168.1.10:9100").unwrap();
        assert_eq!(info.host, "192.168.1.10");
        assert_eq!(info.port, 9100);
        assert!(info.plain_addr);
    }

    #[test]
    fn token_only() {
        let info = decode("ABCD-EFGH-IJKL").unwrap();
        assert_eq!(info.token, "ABCD-EFGH-IJKL");
    }

    #[test]
    fn lowercase_and_spaces() {
        let code = encode("127.0.0.1", 9000, "X");
        let messy = format!("  {}  ", code.to_lowercase());
        assert!(decode(&messy).is_ok());
    }

    #[test]
    fn compact_roundtrip() {
        let ip = std::net::Ipv4Addr::new(192, 168, 50, 211);
        let code = encode_compact(ip, 9000, "ABCD-EFGH-JKLM").unwrap();
        // 24 个有效字符 + 5 个分隔符 + 4 字符前缀 = 33；
        // 旧格式同内容要 60+ 字符，紧凑码短了近一半
        assert_eq!(code.len(), 33, "紧凑码长度异常: {code}");
        let info = decode(&code).unwrap();
        assert_eq!(info.host, "192.168.50.211");
        assert_eq!(info.port, 9000);
        assert_eq!(info.token, "ABCD-EFGH-JKLM");
    }

    #[test]
    fn compact_all_octets_and_ports() {
        for (ip, port) in [
            (std::net::Ipv4Addr::new(10, 0, 0, 1), 9100u16),
            (std::net::Ipv4Addr::new(255, 255, 255, 255), 65535),
            (std::net::Ipv4Addr::new(1, 2, 3, 4), 1),
            (std::net::Ipv4Addr::new(172, 31, 254, 9), 45678),
        ] {
            let code = encode_compact(ip, port, "2345-6789-ABCD").unwrap();
            let info = decode(&code).unwrap();
            assert_eq!(info.host, ip.to_string(), "码 {code}");
            assert_eq!(info.port, port, "码 {code}");
            assert_eq!(info.token, "2345-6789-ABCD");
        }
    }

    #[test]
    fn compact_tamper_rejected() {
        let code = encode_compact(std::net::Ipv4Addr::new(192, 168, 1, 5), 9000, "ABCD-EFGH-JKLM")
            .unwrap();
        let mut chars: Vec<char> = code.chars().collect();
        // 改载荷中间的一个字符（跳过 "RCR-" 前缀）
        let pos = chars.iter().enumerate().skip(4).find(|(_, c)| c.is_ascii_alphanumeric()).map(|(i, _)| i).unwrap();
        chars[pos] = if chars[pos] == 'A' { 'B' } else { 'A' };
        let bad: String = chars.into_iter().collect();
        assert!(decode(&bad).is_err(), "篡改未被发现: {bad}");
    }

    #[test]
    fn compact_rejects_bad_token_len() {
        let r = encode_compact(std::net::Ipv4Addr::new(1, 1, 1, 1), 9000, "SHORT");
        assert!(r.is_err());
    }
}
