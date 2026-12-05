//! 传输层：长度框 + 可选加密，架在 `Transport` 抽象之上
//!
//! 设计要点：
//! * **读写分离**：reader 独占，writer 加锁。早期版本两者共用一个 Mutex，
//!   控制线程 150ms 的阻塞读会长时间独占锁，把帧率卡在 ~4fps。
//! * **底层可插拔**：通过 `Transport` trait 支持直连 / 中继 / （后续）打洞，
//!   上层协议完全不感知。
//! * 读缓冲上限 64MB，防恶意长度导致 OOM。

use crate::crypto::{CipherRx, CipherTx};
use crate::proto::{decode, Frame};
use crate::transport::{Transport, TransportKind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub struct Conn {
    reader: Box<dyn Transport>,
    writer: Arc<Mutex<Box<dyn Transport>>>,
    rb: Vec<u8>,
    rx: CipherRx,
    tx: CipherTx,
    pub sent_bytes: Arc<AtomicU64>,
    pub recv_bytes: u64,
    pub peer_desc: String,
    pub kind: TransportKind,
}

impl Conn {
    pub fn new(transport: Box<dyn Transport>) -> std::io::Result<Self> {
        let peer_desc = transport
            .peer()
            .map(|a| a.to_string())
            .unwrap_or_else(|| "unknown".to_string());
        let kind = transport.kind();
        let writer = transport.try_clone_write()?;
        let mut reader = transport;
        reader.set_read_timeout(Some(Duration::from_millis(8)))?;
        Ok(Conn {
            reader,
            writer: Arc::new(Mutex::new(writer)),
            rb: Vec::with_capacity(128 * 1024),
            rx: CipherRx::disabled(),
            tx: CipherTx::disabled(),
            sent_bytes: Arc::new(AtomicU64::new(0)),
            recv_bytes: 0,
            peer_desc,
            kind,
        })
    }

    pub fn set_cipher_pair(&mut self, rx: CipherRx, tx: CipherTx) {
        self.rx = rx;
        self.tx = tx;
    }

    pub fn sent_counter(&self) -> Arc<AtomicU64> {
        self.sent_bytes.clone()
    }

    pub fn peer_desc(&self) -> &str {
        &self.peer_desc
    }

    /// 发送一帧（写通道独立加锁，不阻塞读）
    pub fn send(&mut self, f: &Frame) -> std::io::Result<()> {
        let mut raw = Vec::with_capacity(f.encoded_len());
        f.encode(&mut raw);
        let out = self.tx.seal(&raw, b"RCR");
        if out.is_empty() && self.tx.enabled {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                "加密失败",
            ));
        }
        let mut framed = Vec::with_capacity(4 + out.len());
        framed.extend_from_slice(&(out.len() as u32).to_le_bytes());
        framed.extend_from_slice(&out);
        let mut w = self.writer.lock().unwrap();
        w.write_all(&framed)?;
        self.sent_bytes
            .fetch_add(framed.len() as u64, Ordering::Relaxed);
        Ok(())
    }

    /// 非阻塞式取帧；无数据返回 Ok(None)
    pub fn recv(&mut self) -> std::io::Result<Option<Frame>> {
        if let Some(f) = self.try_parse()? {
            return Ok(Some(f));
        }
        let mut tmp = [0u8; 64 * 1024];
        loop {
            match self.reader.read(&mut tmp) {
                Ok(0) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "对端关闭连接",
                    ))
                }
                Ok(n) => {
                    self.recv_bytes += n as u64;
                    if self.rb.len() + n > 64 * 1024 * 1024 {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "读缓冲溢出",
                        ));
                    }
                    self.rb.extend_from_slice(&tmp[..n]);
                    // 每次只解一帧：HelloAck 前后使用不同的密码状态。
                    if let Some(f) = self.try_parse()? {
                        return Ok(Some(f));
                    }
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    return Ok(None);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }

    pub fn recv_timeout(&mut self, timeout: Duration) -> std::io::Result<Option<Frame>> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if let Some(f) = self.recv()? {
                return Ok(Some(f));
            }
            if std::time::Instant::now() >= deadline {
                return Ok(None);
            }
        }
    }

    fn try_parse(&mut self) -> std::io::Result<Option<Frame>> {
        if self.rb.len() < 4 {
            return Ok(None);
        }
        let n = u32::from_le_bytes([self.rb[0], self.rb[1], self.rb[2], self.rb[3]]) as usize;
        if n > 32 * 1024 * 1024 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("帧长度 {n} 超限"),
            ));
        }
        if self.rb.len() < 4 + n {
            return Ok(None);
        }
        let body = self.rb[4..4 + n].to_vec();
        // 用 copy_within 避免 drain 的整段搬移
        self.rb.copy_within(4 + n.., 0);
        let newlen = self.rb.len() - (4 + n);
        self.rb.truncate(newlen);

        let plain = self
            .rx
            .open(&body, b"RCR")
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        match decode(&plain) {
            Ok(Some((f, used))) => {
                if used != plain.len() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "帧内有多余字节",
                    ));
                }
                Ok(Some(f))
            }
            Ok(None) => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "内层帧不完整",
            )),
            Err(e) => Err(std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
        }
    }

    pub fn shutdown(&self) {
        self.reader.shutdown();
        if let Ok(w) = self.writer.lock() {
            w.shutdown();
        }
    }
}

/// 判断是否为本地/内网地址
pub fn is_private_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local(),
        std::net::IpAddr::V6(v6) => v6.is_loopback(),
    }
}
