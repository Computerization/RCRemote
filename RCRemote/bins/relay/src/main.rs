//! RCRemote relay for headless RCU hosts.

use rcremote::relay::{self, random_secret, valid_secret};
use rcremote::udp_relay::Service;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

#[cfg(any(target_os = "linux", windows))]
mod decommission;
#[cfg(any(target_os = "linux", windows))]
mod update;

fn main() -> Result<(), String> {
    #[cfg(windows)]
    update::wait_for_parent()?;
    let mut port = 9100;
    let mut max_rooms = None;
    let mut verbose = false;
    let mut managed = false;
    let mut public_address = None;
    let mut key_file = None;
    let mut personal_address = None;
    let mut personal_port = None;
    let mut personal_key_file = None;
    let mut quiet_invite = false;
    let mut update_hub = None;
    let mut node_id = None;
    let mut decommission_hook = None;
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
            "--personal-port" => {
                personal_port = Some(
                    args.next()
                        .and_then(|value| value.parse::<u16>().ok())
                        .filter(|port| *port > 0)
                        .ok_or("请为 --personal-port 提供有效端口")?,
                );
            }
            "--personal-address" => {
                let address = args.next().ok_or("请为 --personal-address 提供地址")?;
                relay::validate_address(&address)?;
                personal_address = Some(address);
            }
            "--personal-key-file" => {
                personal_key_file = Some(PathBuf::from(
                    args.next().ok_or("请为 --personal-key-file 提供路径")?,
                ));
            }
            "--quiet-invite" => quiet_invite = true,
            "--update-hub" => {
                update_hub = Some(args.next().ok_or("--update-hub 需要组织服务地址")?)
            }
            "--node-id" => node_id = Some(args.next().ok_or("--node-id 需要托管节点 ID")?),
            "--decommission-hook" => {
                decommission_hook = Some(PathBuf::from(
                    args.next().ok_or("--decommission-hook 需要绝对路径")?,
                ));
            }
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
                     托管节点可同时指定 --personal-port 9101 --personal-address HOST:9101 --personal-key-file personal.key\n\
                     托管更新：--update-hub https://remote.example.org --node-id NODE_ID\n\
                     托管卸载交接（Linux / Windows）：--decommission-hook ABSOLUTE_EXECUTABLE\n\
                     --quiet-invite 隐藏启动日志中的中继接入码\n\
                     rcrrelay --port 9100 [--max-rooms 256]（UDP）",
                    rcremote::VERSION_STR
                );
                return Ok(());
            }
            _ => return Err(format!("未知选项 {arg}，用 --help 查看用法")),
        }
    }

    rcremote::rcu::require_managed_launch()?;

    let update_options = match (update_hub, node_id) {
        (None, None) => None,
        (Some(hub), Some(id)) if managed && public_address.is_some() => Some((hub, id)),
        _ => {
            return Err(
                "托管更新需要 --managed、--public-address、--update-hub 与 --node-id".into(),
            )
        }
    };
    if decommission_hook.is_some() && update_options.is_none() {
        return Err("--decommission-hook 需要托管更新配置（--update-hub 与 --node-id）".into());
    }
    #[cfg(any(target_os = "linux", windows))]
    let updater = update_options
        .map(|(hub, id)| update::Updater::new(&hub, &id, decommission_hook))
        .transpose()?;
    #[cfg(not(any(target_os = "linux", windows)))]
    if update_options.is_some() {
        return Err("当前平台没有托管中继更新包".into());
    }

    let personal = match (personal_port, personal_address, personal_key_file) {
        (None, None, None) => None,
        (Some(port), Some(address), Some(key_file))
            if managed && public_address.as_ref() != Some(&address) =>
        {
            Some((port, address, key_file))
        }
        _ => return Err("独立入口需要托管模式、独立公网地址、监听端口和密钥文件".into()),
    };
    let Some(address) = public_address else {
        if key_file.is_some() || managed {
            return Err("--key-file 与 --managed 需要和 --public-address 一起使用".into());
        }
        return Service::start_with_options(port, None, max_rooms.unwrap_or(256), false)?.wait();
    };
    let key_file = key_file.unwrap_or_else(|| PathBuf::from("rcrrelay.key"));
    let key = load_or_create_key(&key_file)
        .map_err(|error| format!("无法读取或保存密钥文件 {}：{error}", key_file.display()))?;
    let node =
        Service::start_with_options(port, Some(key.clone()), max_rooms.unwrap_or(64), managed)?;
    let personal = personal
        .map(|(port, address, file)| -> Result<_, String> {
            let access_key = load_or_create_key(&file).map_err(|error| {
                format!("无法读取或保存独立中继密钥 {}：{error}", file.display())
            })?;
            if access_key.eq_ignore_ascii_case(&key) {
                return Err("独立中继与托管中继必须使用不同的密钥".into());
            }
            let service = Service::start_with_options(
                port,
                Some(access_key.clone()),
                max_rooms.unwrap_or(64),
                false,
            )?;
            Ok((service, relay::invitation(&address, &access_key)))
        })
        .transpose()?;
    if verbose {
        eprintln!("传输方式为 UDP 转发，QUIC 端到端加密");
    }
    println!("中继已启动，监听 UDP {}", node.port());
    if managed {
        println!("托管节点 {address} 已就绪");
    } else if !quiet_invite {
        println!("{}", relay::invitation(&address, &key));
    }
    if let Some((service, invitation)) = &personal {
        println!("独立节点已启动，监听 UDP {}", service.port());
        if !quiet_invite {
            println!("{invitation}");
        }
    }
    #[cfg(any(target_os = "linux", windows))]
    if let Some(mut updater) = updater {
        if let Some(restart) = updater.run(&node, personal.as_ref().map(|entry| &entry.0), &key) {
            drop(personal);
            drop(node);
            restart.release();
            return Ok(());
        }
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
