//! 中继服务器核心实现（内置于库，供 rcrrelay 与 rcr 单文件版共用）
//!
//! 作用：当两端都在 NAT 后、打洞失败时，由一台「双端都能访问到」的机器
//!       转发字节流。它**不理解也不解密**业务协议，只做透明管道。
//!
//! 架构（关键点）：
//!   * 被控端连上后只登记元数据（不保留读权），随后阻塞等待配对完成。
//!   * 主控端线程完成配对后把 socket **所有权移交**回被控端线程，
//!     由它统一做双向转发 —— 同一条 socket 任何时刻只有一个读线程，
//!     避免"两线程同时读同一 socket"导致的丢数据与崩溃。
//!
//! 协议：
//!   C→S: `RCRR` + 版本(1B) + 角色(1B: 0=host 1=guest) + 房间号长度(1B) + 房间号
//!   S→C: `OK` 配对成功开始透传 / `NO` 房间不存在或已满

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const HEADER: &[u8; 4] = b"RCRR";
pub(crate) const WAIT_TIMEOUT: Duration = Duration::from_secs(180);
const PAIR_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Default)]
struct Stats {
    pairs: AtomicU64,
    bytes: AtomicU64,
    rejected: AtomicU64,
}

fn now_str() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!(
        "{:02}:{:02}:{:02}",
        (secs / 3600) % 24,
        (secs / 60) % 60,
        secs % 60
    )
}

fn vlog(verbose: bool, msg: &str) {
    if verbose {
        println!("[{}] {}", now_str(), msg);
    }
}

/// 等待中的房间：只保存元数据 + 一个用于唤醒的通道
struct Room {
    peer: String,
    since: Instant,
    /// 配对成功后，被控端线程通过它拿到 socket
    deliver: Arc<Mutex<Option<TcpStream>>>,
}

/// 启动中继服务（阻塞）。返回 Err 表示端口无法监听。
pub fn serve(port: u16, max_rooms: usize, verbose: bool) -> Result<(), String> {
    let listener = TcpListener::bind(("0.0.0.0", port))
        .map_err(|e| format!("监听 0.0.0.0:{port} 失败: {e}"))?;
    println!("[{}] 中继已启动，监听 0.0.0.0:{port}", now_str());

    let rooms: Arc<Mutex<HashMap<String, Room>>> = Arc::new(Mutex::new(HashMap::new()));
    let stats = Arc::new(Stats::default());

    // 定期清理超时房间
    {
        let rooms = rooms.clone();
        let stats = stats.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(20));
            let expired: Vec<String> = {
                let map = rooms.lock().unwrap();
                map.iter()
                    .filter(|(_, r)| r.since.elapsed() > WAIT_TIMEOUT)
                    .map(|(k, _)| k.clone())
                    .collect()
            };
            for k in expired {
                let mut map = rooms.lock().unwrap();
                if let Some(r) = map.remove(&k) {
                    println!(
                        "[{}] 房间 {k} 超时清理（被控端 {} 等待过久）",
                        now_str(),
                        r.peer
                    );
                    stats.rejected.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
    }

    for conn in listener.incoming() {
        let stream = match conn {
            Ok(s) => s,
            Err(_) => continue,
        };
        let peer = stream
            .peer_addr()
            .map(|a| a.to_string())
            .unwrap_or_else(|_| "?".into());
        let rooms = rooms.clone();
        let stats = stats.clone();
        std::thread::spawn(move || {
            if let Err(e) = handle(stream, peer.clone(), rooms, stats, max_rooms, verbose) {
                vlog(verbose, &format!("{peer} 断开: {e}"));
            }
        });
    }
    Ok(())
}

fn handle(
    mut stream: TcpStream,
    peer: String,
    rooms: Arc<Mutex<HashMap<String, Room>>>,
    stats: Arc<Stats>,
    max_rooms: usize,
    verbose: bool,
) -> Result<(), String> {
    stream.set_nodelay(true).ok();
    stream.set_read_timeout(Some(Duration::from_secs(15))).ok();

    // ---- 握手 ----
    let mut hdr = [0u8; 7];
    stream
        .read_exact(&mut hdr)
        .map_err(|e| format!("握手读取失败: {e}"))?;
    if &hdr[0..4] != HEADER || hdr[4] != 1 {
        let _ = stream.write_all(b"NO");
        stats.rejected.fetch_add(1, Ordering::Relaxed);
        return Err("协议头不匹配".into());
    }
    let role = hdr[5];
    let room_len = hdr[6] as usize;
    if room_len == 0 || room_len > 63 {
        let _ = stream.write_all(b"NO");
        return Err("房间号非法".into());
    }
    let mut rb = vec![0u8; room_len];
    stream
        .read_exact(&mut rb)
        .map_err(|e| format!("房间号读取失败: {e}"))?;
    let room = String::from_utf8_lossy(&rb).to_string();

    match role {
        // ================= 被控端 =================
        0 => {
            let deliver: Arc<Mutex<Option<TcpStream>>> = Arc::new(Mutex::new(None));
            {
                let mut map = rooms.lock().unwrap();
                if map.contains_key(&room) {
                    drop(map);
                    let _ = stream.write_all(b"NO");
                    stats.rejected.fetch_add(1, Ordering::Relaxed);
                    return Err(format!("房间 {room} 已存在"));
                }
                if map.len() >= max_rooms {
                    drop(map);
                    let _ = stream.write_all(b"NO");
                    stats.rejected.fetch_add(1, Ordering::Relaxed);
                    return Err("中继已满".into());
                }
                map.insert(
                    room.clone(),
                    Room {
                        peer: peer.clone(),
                        since: Instant::now(),
                        deliver: deliver.clone(),
                    },
                );
            }
            println!("[{}] 被控端 {peer} 登记房间 {room}", now_str());

            stream
                .set_read_timeout(Some(Duration::from_secs(WAIT_TIMEOUT.as_secs())))
                .ok();
            let start = Instant::now();
            loop {
                if let Some(host_stream) = deliver.lock().unwrap().take() {
                    // 配对成功：先给被控端回 OK，让它的 RelayTransport::connect 返回。
                    // TCP 有序，被控端 read_exact(2) 精确消费这两个字节，
                    // 后续业务数据从第 3 字节开始，不会串流。
                    if stream.write_all(b"OK").is_err() {
                        return Err("通知被控端失败".into());
                    }
                    std::thread::sleep(Duration::from_millis(80));
                    host_stream.set_read_timeout(None).ok();
                    host_stream.set_write_timeout(Some(Duration::from_secs(120))).ok();
                    stream.set_read_timeout(None).ok();
                    stream.set_write_timeout(Some(Duration::from_secs(120))).ok();

                    println!(
                        "[{}] ✓ 房间 {room} 配对成功，开始转发（累计 {} 对）",
                        now_str(),
                        stats.pairs.load(Ordering::Relaxed) + 1
                    );
                    stats.pairs.fetch_add(1, Ordering::Relaxed);

                    relay_pair(host_stream, stream, stats.clone());
                    println!("[{}] 房间 {room} 会话结束", now_str());
                    return Ok(());
                }
                if start.elapsed() > WAIT_TIMEOUT {
                    rooms.lock().unwrap().remove(&room);
                    return Err("等待主控端超时".into());
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        // ================= 主控端 =================
        1 => {
            let room_entry = {
                let mut map = rooms.lock().unwrap();
                map.remove(&room)
            };
            let entry = match room_entry {
                Some(e) => e,
                None => {
                    let _ = stream.write_all(b"NO");
                    stats.rejected.fetch_add(1, Ordering::Relaxed);
                    return Err(format!("房间 {room} 不存在（被控端未上线或已超时）"));
                }
            };

            // 把主控端 socket 交给被控端线程 —— 所有权转移，之后本线程不再读它
            stream
                .write_all(b"OK")
                .map_err(|e| format!("回复主控端失败: {e}"))?;
            stream.set_read_timeout(None).ok();
            *entry.deliver.lock().unwrap() = Some(stream);

            vlog(
                verbose,
                &format!("主控端 {peer} 已配对房间 {room}，等待被控端接管"),
            );
            std::thread::sleep(PAIR_TIMEOUT.min(Duration::from_millis(500)));
            Ok(())
        }
        _ => {
            let _ = stream.write_all(b"NO");
            Err(format!("未知角色 {role}"))
        }
    }
}

/// 双向转发。a 与 b 各自只被一个线程读，杜绝并发读同一 socket。
fn relay_pair(a: TcpStream, b: TcpStream, stats: Arc<Stats>) {
    let a2 = match a.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    let b2 = match b.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };

    let s1 = stats.clone();
    let t1 = std::thread::spawn(move || {
        let mut from = a2;
        let mut to = b2;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match from.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if to.write_all(&buf[..n]).is_err() {
                        break;
                    }
                    s1.bytes.fetch_add(n as u64, Ordering::Relaxed);
                }
                Err(_) => break,
            }
        }
        let _ = to.shutdown(Shutdown::Both);
    });

    let a3 = match a.try_clone() {
        Ok(s) => s,
        Err(_) => {
            let _ = t1.join();
            return;
        }
    };
    let t2 = std::thread::spawn(move || {
        let mut from = b;
        let mut to = a3;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match from.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if to.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = to.shutdown(Shutdown::Both);
    });

    let _ = t1.join();
    let _ = t2.join();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::Conn;
    use crate::session::{authenticate_client, authenticate_host};
    use crate::transport::RelayTransport;
    use crate::{Frame, MsgType};

    #[test]
    fn pairs_authenticated_peers_over_local_relay() {
        const TOKEN: &str = "LOCAL-RELAY-TEST";
        const ROOM: &str = "test-room";
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let rooms = Arc::new(Mutex::new(HashMap::new()));
        let stats = Arc::new(Stats::default());
        let server_rooms = rooms.clone();
        let workers = std::thread::spawn(move || {
            let workers: Vec<_> = (0..2).map(|_| {
                let (stream, peer) = listener.accept().unwrap();
                let (rooms, stats) = (server_rooms.clone(), stats.clone());
                std::thread::spawn(move || handle(stream, peer.to_string(), rooms, stats, 2, false))
            }).collect();
            for worker in workers { worker.join().unwrap().unwrap(); }
        });
        let host_addr = address.clone();
        let host = std::thread::spawn(move || {
            let t = RelayTransport::connect(&host_addr, ROOM, 0, PAIR_TIMEOUT).unwrap();
            let mut conn = Conn::new(Box::new(t)).unwrap();
            authenticate_host(&mut conn, &Mutex::new(TOKEN.into()), true).unwrap();
            let ping = conn.recv_timeout(PAIR_TIMEOUT).unwrap().unwrap();
            assert_eq!(ping.msg_type, MsgType::Ping as u16);
            conn.send(&Frame::new(MsgType::Pong, ping.seq, ping.payload)).unwrap();
        });
        let until = Instant::now() + PAIR_TIMEOUT;
        while !rooms.lock().unwrap().contains_key(ROOM) {
            assert!(Instant::now() < until, "被控未登记");
            std::thread::sleep(Duration::from_millis(5));
        }
        let t = RelayTransport::connect(&address, ROOM, 1, PAIR_TIMEOUT).unwrap();
        let mut conn = Conn::new(Box::new(t)).unwrap();
        authenticate_client(&mut conn, "loopback relay", TOKEN, true).unwrap();
        conn.send(&Frame::new(MsgType::Ping, 1, vec![1, 2, 3])).unwrap();
        let pong = conn.recv_timeout(PAIR_TIMEOUT).unwrap().unwrap();
        assert_eq!((pong.msg_type, pong.payload), (MsgType::Pong as u16, vec![1, 2, 3]));
        drop(conn);
        host.join().unwrap();
        workers.join().unwrap();
    }
}
