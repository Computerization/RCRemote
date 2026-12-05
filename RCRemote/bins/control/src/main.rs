//! RCRemote 主控端 (rcrc)
//!
//! 用法:
//!   rcrc.exe [host:port] [--token TOKEN]
//! 不带参数启动后，在窗口里输入地址与令牌即可连接。

mod client;
use rcremote::clipboard;
mod ui;

fn main() {
    rcremote::util::set_log_level(1);
    let _ = std::fs::create_dir_all("logs");
    rcremote::util::set_log_file(std::path::Path::new("logs/rcrc.log"));

    let args: Vec<String> = std::env::args().collect();
    let mut addr = String::new();
    let mut token = String::new();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--token" | "-t" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    token = v.clone();
                }
            }
            "--help" | "-h" => {
                println!("RCRemote 主控端 v{}", rcremote::VERSION_STR);
                println!("用法: rcrc.exe [host:port] [--token TOKEN]");
                return;
            }
            "-c" | "--code" => {
                i += 1;
                if let Some(code) = args.get(i) {
                    match rcremote::nat::decode_code(code) {
                        Ok((h, p, t)) => {
                            addr = format!("{h}:{p}");
                            token = t;
                            println!("已从连接码解析: {addr}");
                        }
                        Err(e) => {
                            eprintln!("连接码无效: {e}");
                            std::process::exit(1);
                        }
                    }
                }
            }
            other => {
                if !other.starts_with('-') {
                    addr = other.to_string();
                }
            }
        }
        i += 1;
    }

    println!("RCRemote 主控端 v{}", rcremote::VERSION_STR);
    if let Err(e) = ui::run(addr, token) {
        eprintln!("启动失败: {e}");
        std::process::exit(1);
    }
}
