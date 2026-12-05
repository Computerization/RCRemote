//! RCRemote 被控端 (rcrd)
//!
//! 用法:
//!   rcrd.exe --port 9000 --token ABCD-EFGH-IJKL [--fps 30] [--quality 75] [--no-encrypt]

mod capture;
mod capturer;
use rcremote::clipboard;
mod dxgi;
mod push;
mod server;

use rcremote::info;
use std::sync::Arc;

fn main() {
    let mut port: u16 = 9000;
    let mut token: Option<String> = None;
    let mut fps: u32 = 30;
    let mut quality: u32 = 75;
    let mut encrypt = true;
    let mut hide = false;
    let mut force_gdi = false;
    let mut relay: Option<String> = None;
    let mut room: Option<String> = None;

    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--port" | "-p" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    port = v.parse().unwrap_or(9000);
                }
            }
            "--token" | "-t" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    token = Some(v.clone());
                }
            }
            "--fps" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    fps = v.parse().unwrap_or(30).clamp(1, 120);
                }
            }
            "--quality" | "-q" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    quality = v.parse().unwrap_or(75).clamp(10, 100);
                }
            }
            "--no-encrypt" => encrypt = false,
            "--hide" => hide = true,
            "--gdi" => force_gdi = true,
            "--relay" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    relay = Some(v.clone());
                }
            }
            "--room" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    room = Some(v.clone());
                }
            }
            "--help" | "-h" => {
                print_help();
                return;
            }
            other => {
                eprintln!("未知参数: {other}");
                print_help();
                return;
            }
        }
        i += 1;
    }

    let token = token.unwrap_or_else(|| {
        let t = rcremote::crypto::gen_token();
        println!("未指定令牌，已自动生成: {t}");
        t
    });

    rcremote::util::set_log_level(1);
    let _ = std::fs::create_dir_all("logs");
    rcremote::util::set_log_file(std::path::Path::new("logs/rcrd.log"));

    if hide {
        #[cfg(windows)]
        unsafe {
            use windows::Win32::System::Console::GetConsoleWindow;
            use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE};
            let h = GetConsoleWindow();
            if !h.is_invalid() {
                let _ = ShowWindow(h, SW_HIDE);
            }
        }
    }

    println!("==============================================");
    println!(" RCRemote 被控端 v{}", rcremote::VERSION_STR);
    println!(" 监听端口 : {port}");
    println!(" 连接令牌 : {token}");
    println!(" 画质/帧率: {quality} / {fps}fps");
    println!(
        " 会话加密 : {}",
        if encrypt { "AES-256-GCM 开启" } else { "关闭（仅调试）" }
    );
    // 优先显示真实内网地址（自动跳过 Clash/V2Ray 的 TUN 网卡）
    if let Some(ip) = rcremote::nat::local_ipv4() {
        let tag = if rcremote::nat::is_rfc1918(ip) { "内网" } else { "公网" };
        println!(" 本机 IP  : {ip}（{tag}）");
    }
    if let (Some(ra), Some(rm)) = (&relay, &room) {
        println!(" 中继模式 : {ra}  房间 {rm}");
    }
    println!(" 连接码   : {}", rcremote::nat::encode_code(
        &rcremote::nat::local_ipv4().map(|i| i.to_string()).unwrap_or_else(|| "127.0.0.1".into()),
        port, &token));
    let mons = capture::enumerate_monitors();
    println!(" 显示器   : {} 台", mons.len());
    for (name, w, h) in &mons {
        println!("            {name}  {w}x{h}");
    }
    println!("==============================================");
    info!("rcrd 启动，端口={port} fps={fps} quality={quality}");

    let cfg = Arc::new(server::ServerConfig {
        port,
        token: Arc::new(std::sync::Mutex::new(token)),
        fps,
        quality,
        encrypt,
        force_gdi,
        relay_addr: relay.clone(),
        relay_room: room.clone(),
        ..Default::default()
    });

    if let Err(e) = server::run(cfg) {
        eprintln!("服务异常退出: {e}");
        std::process::exit(1);
    }
}

fn print_help() {
    println!(
        "RCRemote 被控端 v{}
用法: rcrd.exe [选项]
  --port,   -p <端口>    监听端口 (默认 9000)
  --token,  -t <令牌>    连接令牌 (默认随机生成)
  --fps <帧率>           最大帧率 (默认 30, 范围 1-120)
  --quality, -q <质量>   画质 10-100 (默认 75)
  --no-encrypt           关闭会话加密（仅调试用）
  --hide                 隐藏控制台窗口（后台运行）
  --gdi                  强制使用 GDI 采集（默认优先 DXGI）
  -h, --help             显示帮助",
        rcremote::VERSION_STR
    );
}
