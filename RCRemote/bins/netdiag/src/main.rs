//! 网络连通性诊断工具 (rcrnet)
//!
//! 用途：在不部署任何服务器的情况下，判断两台机器之间能不能直连、
//!       以及应该用哪种方式连。
//!
//! 用法:
//!   rcrnet.exe                 本机诊断（NAT 类型 / UPnP / 公网映射）
//!   rcrnet.exe --map 9000      尝试用 UPnP 把 9000/TCP 映射到公网
//!   rcrnet.exe --code HOST PORT TOKEN   生成连接码
//!   rcrnet.exe --decode CODE   解析连接码

use rcremote::nat;

fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let words: Vec<_> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        [] => diagnose(),
        ["--help" | "-h"] => print_help(),
        ["--map", port] => do_map(parse_port(port)),
        ["--code", host, port, token] => {
            println!("{}", nat::encode_code(host, parse_port(port), token));
        }
        ["--decode", code] => {
            match nat::decode_code(code) {
                Ok((h, p, t)) => {
                    println!("地址: {h}");
                    println!("端口: {p}");
                    println!("令牌: {t}");
                }
                Err(e) => {
                    println!("解析失败: {e}");
                    std::process::exit(2);
                }
            }
        }
        _ => {
            print_help();
            std::process::exit(2);
        }
    }
}

fn parse_port(value: &str) -> u16 {
    match value.parse::<u16>() {
        Ok(port) if port != 0 => port,
        _ => {
            println!("端口须为 1–65535 的整数");
            std::process::exit(2);
        }
    }
}

fn print_help() {
    println!("用法: rcrnet.exe [--map <端口> | --code <地址> <端口> <令牌> | --decode <连接码>]");
}

fn diagnose() {
    println!("╔══════════════════════════════════════════════╗");
    println!("║        RCRemote 网络连通性诊断                ║");
    println!("╚══════════════════════════════════════════════╝");
    println!();

    // ── 本机地址 ──
    println!("[1] 本机内网地址");
    let local = nat::local_ipv4();
    match local {
        Some(ip) => {
            println!("    {ip}  {}", if nat::is_private(ip) { "（私有地址，位于 NAT 后）" } else { "（公网地址）" });
        }
        None => println!("    无法确定"),
    }

    // ── NAT 类型 ──
    println!();
    println!("[2] NAT 类型探测（STUN）");
    println!("    说明: 判定必须在同一 socket 上查多个服务器比较映射端口");
    let mut best: Option<std::net::SocketAddr> = None;
    for server in nat::DEFAULT_STUN {
        print!("    {server:<34} ");
        match nat::stun_query(server, std::time::Duration::from_secs(2)) {
            Ok(addr) => {
                println!("→ {addr}");
                if best.is_none() {
                    best = Some(addr);
                }
            }
            Err(e) => println!("失败 ({e})"),
        }
    }
    let (kind, same_socket) = nat::detect_nat_same_socket(nat::DEFAULT_STUN);
    if let Some(m) = same_socket {
        println!("    同 socket 探测映射: {m}");
    }

    println!();
    match kind {
        nat::NatKind::OpenInternet => {
            println!("    结论: 公网直连 —— 对端可直接连接本机映射地址");
        }
        nat::NatKind::Cone => {
            println!("    结论: 锥型 NAT —— UDP 打洞成功率高");
        }
        nat::NatKind::Symmetric => {
            println!("    结论: 对称型 NAT —— 打洞成功率低，建议用 UPnP 或 IPv6");
        }
        nat::NatKind::Unknown => {
            println!("    结论: 无法判定");
            println!();
            println!("    最常见原因：Clash/V2Ray 等 TUN 代理接管了 UDP，");
            println!("    不同 STUN 服务器被转发到不同出口节点，映射地址必然不一致。");
            println!("    请先完全退出代理软件再重新运行本诊断。");
        }
    }

    // ── UPnP ──
    println!();
    println!("[3] UPnP 自动端口映射");
    match nat::ssdp_discover(std::time::Duration::from_secs(3)) {
        Some(loc) => {
            println!("    发现网关: {loc}");
            if let Some(ip) = local {
                match nat::load_igd(&loc, ip) {
                    Some(dev) => {
                        println!("    控制地址: {}", dev.control_url);
                        match nat::get_external_ip(&dev) {
                            Ok(ext) => {
                                println!("    网关外部 IP: {ext}");
                                println!();
                                println!("    ✓ 路由器支持 UPnP，可直接开端口映射（方案 A 可行）");
                                println!("      运行: rcrnet.exe --map 9000");
                            }
                            Err(e) => println!("    读取外部 IP 失败: {e}"),
                        }
                    }
                    None => println!("    网关不提供 WANIPConnection 服务"),
                }
            }
        }
        None => {
            println!("    未发现 UPnP 网关");
            println!("    说明: 路由器关闭了 UPnP，或该网关不支持 IGD");
        }
    }

    // ── 汇总建议 ──
    println!();
    println!("[4] 建议");
    if kind == nat::NatKind::OpenInternet {
        println!("    → 直接用内网/公网地址连接即可");
    } else if best.is_some() {
        println!("    → 若两端都能开 UPnP：各自 --map 后交换公网地址直连");
        println!("    → 若只有一端能开 UPnP：把该端映射到公网，另一端主动连它");
        println!("    → 若两端都不能开：需要中继（自建或第三方）");
    } else {
        println!("    → STUN 全部失败，先关闭代理软件重测");
        println!("    → 若仍失败，说明 UDP 出站被封，可用 TCP 模式 + UPnP");
    }
    println!();
}

fn do_map(port: u16) {
    println!("尝试通过 UPnP 映射 TCP {port} …");
    match nat::try_upnp_map(port, "TCP") {
        Ok((ext, dev)) => {
            println!("✓ 映射成功");
            println!("  公网地址: {ext}:{port}");
            println!("  内网地址: {}:{port}", dev.local_ip);
            println!();
            println!("对端可用以下地址连接: {ext}:{port}");
            println!("撤销映射: 在路由器管理页删除，或重启路由器");
        }
        Err(e) => {
            println!("✗ 失败: {e}");
            println!();
            println!("可能原因:");
            println!("  - 路由器未开启 UPnP");
            println!("  - 运营商做了多层 NAT（大内网），网关外部 IP 是私有地址");
            println!("  - 网关不实现 IGD 协议");
        }
    }
}
