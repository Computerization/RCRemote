//! RCRemote —— 单一可执行文件
//!
//! 一台机器只需这一个文件：双击就是"可被连接 + 可以连别人"。
//!
//! 用法：
//!   rcr.exe                          启动图形界面（推荐）
//!   rcr.exe --connect RCR-XXXX-…     直接连指定连接码
//!   rcr.exe --headless --port 9000   无界面被控模式（做常驻服务用）
//!   rcr.exe --relay-server --port 9100   当作中继服务器跑
//!   rcr.exe --diag                   本机网络诊断（NAT 类型 / 公网可达性）
//!
//! 为什么合并成一个文件：
//!   用户装软件时最容易出错的一步就是"该下哪个包"。主控端/被控端分开命名，
//!   80% 的人会先装错再回来重装。合并后只有一个文件，双击即用，
//!   角色由行为决定而不是由文件名决定。
//!
//! 关于子系统（踩过的坑）：
//!   以 `console` 子系统构建时，双击会先闪一个黑色命令行窗口，观感像是
//!   "病毒程序"。但那三个命令行模式（headless / relay-server / diag）又确实
//!   需要往控制台打字。解法是 `windows` 子系统 + 运行时 AttachConsole：
//!   双击时没有控制台，什么都不输出；从命令行调用时借用父进程的控制台，
//!   输出照常显示在用户那个 cmd 窗口里。

#![cfg_attr(windows, windows_subsystem = "windows")]

mod console;
#[cfg(windows)]
mod boot_service;
#[cfg(windows)]
mod gui_instance;
use rcr::{gui, paths, server};

fn main() {
    #[cfg(windows)]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--boot-presence-service")) {
        std::process::exit(boot_service::dispatch());
    }

    // UAC 安全桌面桥接：SYSTEM 服务监督进程与按会话拉起的桥接子进程。
    // 两者都不走 GUI / 单实例逻辑，直接分发后退出。
    #[cfg(windows)]
    {
        let first = std::env::args().nth(1);
        match first.as_deref() {
            Some("--configure-virtual-display") => {
                std::process::exit(rcr::virtual_display::configure_elevated(std::env::args().nth(2).as_deref()));
            }
            Some("--secure-desktop-service") => {
                std::process::exit(rcr::secure_service::dispatch());
            }
            Some("--machine-update-worker") => {
                std::process::exit(rcr::machine_update::run());
            }
            Some("--secure-desktop-bridge") => {
                let session = std::env::args()
                    .nth(2)
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap_or(0);
                std::process::exit(rcr::secure_bridge::run(session));
            }
            _ => {}
        }
    }

    // 先接上父控制台再干别的：--version / --help 这类"只打印就退出"的用法
    // 如果不先接控制台，输出会全部丢掉（windows 子系统下没有自己的 stdout）。
    let argc = std::env::args().count();
    if argc > 1 {
        console::attach();
    }

    let args: Vec<String> = std::env::args().collect();
    let mut mode = String::new();
    let mut port: u16 = 9000;
    let mut relay_port: u16 = 9100;
    let mut token = String::new();
    let mut code = String::new();
    let mut relay_addr = String::new();
    let mut room = String::new();
    let mut hide = false;
    let mut i = 1;
    while i < args.len() {
        let option = args[i].as_str();
        let value = |index: usize| {
            args.get(index)
                .filter(|value| !value.trim().is_empty() && !value.starts_with('-'))
                .unwrap_or_else(|| arg_error(&format!("{option} 缺少参数")))
        };
        match option {
            "--connect" | "-c" => {
                i += 1;
                code = value(i).clone();
            }
            "--headless" => mode = "headless".into(),
            "--relay-server" => mode = "relay".into(),
            "--diag" => mode = "diag".into(),
            "--no-console" => hide = true,
            "--relay" => {
                i += 1;
                relay_addr = value(i).clone();
            }
            "--room" => {
                i += 1;
                room = value(i).clone();
            }
            "--port" | "-p" => {
                i += 1;
                port = value(i)
                    .parse()
                    .ok()
                    .filter(|p| *p != 0)
                    .unwrap_or_else(|| arg_error("端口须为 1–65535 的整数"));
                relay_port = port;
            }
            "--token" | "-t" => {
                i += 1;
                token = value(i).clone();
            }
            #[cfg(windows)]
            "--admin-restart" | "--no-admin-prompt" if args.len() == 2 => {}
            "--hide" => hide = true,
            "--help" | "-h" => {
                print_help();
                return;
            }
            "--version" | "-v" => {
                cprintln!("RCRemote v{}", rcremote::VERSION_STR);
                return;
            }
            other if !other.starts_with('-') && code.is_empty() => {
                // 允许 `rcr.exe RCR-XXXX-…` 这种最自然的写法
                code = other.to_string();
            }
            other => {
                arg_error(&format!("未知参数: {other}"));
            }
        }
        i += 1;
    }

    paths::ensure_dirs();
    rcremote::util::set_log_level(if std::env::var_os("RCR_DEBUG").is_some() {
        2
    } else {
        1
    });
    rcremote::util::set_log_file(&paths::logs_dir().join("rcr.log"));
    if mode.is_empty() {
        rcr::telemetry::install_log_capture();
    }

    if hide {
        hide_console();
    }

    // Session windows live inside the GUI. Never start a second host listener
    // or forward sensitive connection parameters to another process.
    #[cfg(windows)]
    let _gui_instance = if mode.is_empty() {
        match gui_instance::acquire(args.get(1).is_some_and(|arg| arg == "--admin-restart")) {
            Ok(Some(instance)) => Some(instance),
            Ok(None) if code.is_empty() && token.is_empty() => return,
            Ok(None) => {
                cprintln!("RCRemote 已在运行。请在现有窗口中发起连接；未应用新的启动参数。");
                std::process::exit(2);
            }
            Err(error) => {
                rcremote::warn2!("[app] GUI single-instance startup failed: {error}");
                if !hide {
                    cprintln!("无法启动或恢复 RCRemote 窗口: {error}");
                    unsafe {
                        use windows::core::w;
                        use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
                        MessageBoxW(
                            None,
                            w!("无法启动或恢复 RCRemote 窗口。"),
                            w!("RCRemote"),
                            MB_OK | MB_ICONERROR,
                        );
                    }
                }
                std::process::exit(1);
            }
        }
    } else {
        None
    };

    // Keep the GUI at the shell's integrity level for clipboard and OLE drag/drop.
    // The installed service handles elevated-window and secure-desktop input.

    rcremote::info!(
        "[app] started version={} mode={}",
        rcremote::VERSION_STR,
        if mode.is_empty() {
            "gui"
        } else {
            mode.as_str()
        }
    );

    // Keep the interactive host awake even when minimized or waiting for a connection.
    #[cfg(windows)]
    let _awake = matches!(mode.as_str(), "" | "headless").then(rcr::awake::Guard::acquire);
    match mode.as_str() {
        "relay" => {
            cprintln!("RCRemote 中继服务器 v{}", rcremote::VERSION_STR);
            cprintln!("监听 UDP 0.0.0.0:{relay_port}");
            if let Err(e) = rcremote::quic::relay::Service::start_with_options(relay_port, None, 256, false).and_then(|node| node.wait()) {
                cprintln!("{e}");
                std::process::exit(1);
            }
        }
        "headless" => {
            let token = if token.is_empty() {
                rcremote::crypto::gen_token()
            } else {
                token
            };
            run_headless(port, token, relay_addr, room);
        }
        "diag" => {
            run_diag();
        }
        _ => {
            // 双击启动（无参数）时隐藏控制台，只留界面
            if std::env::args().count() <= 1 {
                hide_console();
            }
            if let Err(e) = gui::run(code, token) {
                cprintln!("界面启动失败: {e}");
                std::process::exit(1);
            }
        }
    }
}

fn run_headless(port: u16, token: String, relay_addr: String, room: String) {
    if relay_addr.is_empty() != room.is_empty() {
        cprintln!("中继模式需要同时指定 --relay 和 --room");
        std::process::exit(2);
    }
    let ip = rcremote::nat::local_ipv4().unwrap_or(std::net::Ipv4Addr::new(127, 0, 0, 1));

    if !relay_addr.is_empty() && !room.is_empty() {
        cprintln!("==============================================");
        cprintln!(" RCRemote 被控服务 v{}（中继模式）", rcremote::VERSION_STR);
        cprintln!(" 中继地址 : {relay_addr}");
        cprintln!(" 房间号   : {room}");
        cprintln!(" 连接码   : relay://{relay_addr}/{room}");
        cprintln!("==============================================");
        let cfg = std::sync::Arc::new(server::ServerConfig {
            port,
            token: std::sync::Arc::new(std::sync::Mutex::new(token)),
            fps: 30,
            quality: 78,
            encrypt: true,
            relay_addr: Some(relay_addr),
            relay_room: Some(room),
            ..Default::default()
        });
        if let Err(e) = server::run(cfg) {
            cprintln!("服务退出: {e}");
            std::process::exit(1);
        }
        return;
    }

    let code = rcremote::conncode::encode_compact(ip, port, &token)
        .unwrap_or_else(|_| rcremote::conncode::encode(&ip.to_string(), port, &token));

    cprintln!("==============================================");
    cprintln!(" RCRemote 被控服务 v{}", rcremote::VERSION_STR);
    cprintln!(" 监听端口 : {port}");
    cprintln!(" 本机地址 : {ip}");
    cprintln!(" 连接码   : {code}");
    cprintln!("==============================================");

    let cfg = std::sync::Arc::new(server::ServerConfig {
        port,
        token: std::sync::Arc::new(std::sync::Mutex::new(token)),
        fps: 30,
        quality: 78,
        encrypt: true,
        ..Default::default()
    });
    if let Err(e) = server::run(cfg) {
        cprintln!("服务退出: {e}");
        std::process::exit(1);
    }
}

fn run_diag() {
    cprintln!("RCRemote 网络诊断");
    cprintln!("----------------------------------------------");
    match rcremote::nat::local_ipv4() {
        Some(ip) => cprintln!("本机内网地址 : {ip}"),
        None => cprintln!("本机内网地址 : 未获取到"),
    }
    for ip in rcremote::nat::local_ipv4_all() {
        cprintln!("  网卡地址   : {ip}");
    }
    match rcremote::nat::stun_query("stun.l.google.com:19302", std::time::Duration::from_secs(3)) {
        Ok(addr) => cprintln!("STUN 映射    : {addr}"),
        Err(e) => cprintln!("STUN 映射    : 失败 ({e})"),
    }
    cprintln!("----------------------------------------------");
}

fn hide_console() {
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

fn arg_error(message: &str) -> ! {
    cprintln!("{message}");
    print_help();
    std::process::exit(2);
}

fn print_help() {
    // 用显式 \n 拼接而不是多行字面量：多行字面量里的换行在拼进 cprintln!
    // 后仍会保留，但排版靠空格对齐，一旦某行超宽就会串到下一行，
    // 显式写出来更好维护，也不会因为缩进把行首空格带进去。
    let text = format!(
        "RCRemote v{v} —— 一个文件，既能控制别人，也能被别人控制\n\
         \n\
         用法:\n\
         \x20 rcr.exe                              打开界面（默认）\n\
         \x20 rcr.exe --connect <连接码>            直接连接对方\n\
         \x20 rcr.exe <连接码>                      同上，省略 --connect\n\
         \x20 rcr.exe --headless --port 9000       无界面常驻被控（配合 --token）\n\
         \x20 rcr.exe --relay-server --port 9100   启动中继服务器\n\
         \x20 rcr.exe --diag                       列出网卡地址并查询 STUN\n\
         \n\
         选项:\n\
         \x20 --token,  -t <令牌>   固定令牌（默认每次启动随机生成）\n\
         \x20 --hide                隐藏控制台窗口\n\
         \x20 -h, --help            显示帮助\n\
         \x20 -v, --version         显示版本\n",
        v = rcremote::VERSION_STR
    );
    console::write(&text);
}
