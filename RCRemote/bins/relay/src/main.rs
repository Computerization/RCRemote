//! Standalone RCRemote relay for headless hosts.

use rcremote::relay::{self, random_secret, valid_secret, Service};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

fn main() -> Result<(), String> {
    let mut port = 9100;
    let mut max_rooms = None;
    let mut verbose = false;
    let mut managed = false;
    let mut public_address = None;
    let mut key_file = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--port" | "-p" => {
                port = args
                    .next()
                    .and_then(|value| value.parse().ok())
                    .ok_or("请为 --port 提供有效端口")?;
            }
            "--max-rooms" => {
                max_rooms = Some(
                    args.next()
                        .and_then(|value| value.parse().ok())
                        .filter(|&count| count > 0)
                        .ok_or("请为 --max-rooms 提供正整数")?,
                );
            }
            "--verbose" | "-v" => verbose = true,
            "--managed" => managed = true,
            "--public-address" => {
                let address = args.next().ok_or("请为 --public-address 提供地址")?;
                relay::validate_address(&address)?;
                public_address = Some(address);
            }
            "--key-file" => {
                key_file = Some(PathBuf::from(
                    args.next().ok_or("请为 --key-file 提供路径")?,
                ));
            }
            "--version" => {
                println!("rcrrelay {}", rcremote::VERSION_STR);
                return Ok(());
            }
            "--help" | "-h" => {
                println!(
                    "RCRemote 中继服务器 v{}\n\
                     rcrrelay --public-address HOST:PORT [--port 9100] [--key-file rcrrelay.key] [--managed]\n\
                     rcrrelay --port 9100 [--max-rooms 256] [--verbose]（旧协议）",
                    rcremote::VERSION_STR
                );
                return Ok(());
            }
            _ => return Err(format!("未知选项 {arg}，用 --help 查看用法")),
        }
    }

    let Some(address) = public_address else {
        if key_file.is_some() || managed {
            return Err("--key-file 与 --managed 需要和 --public-address 一起使用".into());
        }
        return relay::serve(port, max_rooms.unwrap_or(256), verbose);
    };
    let key_file = key_file.unwrap_or_else(|| PathBuf::from("rcrrelay.key"));
    let key = load_or_create_key(&key_file)
        .map_err(|error| format!("无法读取或保存密钥文件 {}：{error}", key_file.display()))?;
    let node = if managed {
        Service::start_managed(port, key.clone(), max_rooms.unwrap_or(64), verbose)?
    } else {
        Service::start_with_options(port, key.clone(), max_rooms.unwrap_or(64), verbose)?
    };
    println!("中继已启动，监听 TCP {}", node.port());
    if managed {
        println!("托管节点 {address} 已就绪");
    } else {
        println!("RCR-NODE {address} {key}");
    }
    node.wait()
}

fn load_or_create_key(path: &Path) -> io::Result<String> {
    match fs::read_to_string(path) {
        Ok(key) => {
            let key = key.trim();
            if valid_secret(key) {
                Ok(key.to_owned())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "密钥须为 32 位十六进制字符",
                ))
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let key = random_secret();
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(path)?;
            if let Err(error) = writeln!(file, "{key}") {
                drop(file);
                let _ = fs::remove_file(path);
                return Err(error);
            }
            Ok(key)
        }
        Err(error) => Err(error),
    }
}
