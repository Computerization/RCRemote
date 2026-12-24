//! 传输层：长度框 + 可选加密，架在 `Transport` 抽象之上
//!
//! 设计要点：
//! * 握手完成后可拆分收发端，画面发送和输入接收各自持有密码状态。
//! * **底层可插拔**：通过 `Transport` trait 支持直连 / 中继 / （后续）打洞，
//!   上层协议完全不感知。
//! * 读缓冲上限 64MB，防恶意长度导致 OOM。

use crate::crypto::{CipherRx, CipherTx};
use crate::proto::{decode, Frame};
use crate::transport::{Transport, TransportKind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub struct Conn {
    reader: ConnReader,
    writer: ConnWriter,
    pub sent_bytes: Arc<AtomicU64>,
    pub recv_bytes: u64,
    pub peer_desc: String,
    pub kind: TransportKind,
    pub session_id: u64,
    pub adaptive_viewport: bool,
    #[cfg(feature = "quic")]
    bulk: Option<(ConnReader, ConnWriter)>,
}

pub struct ConnReader {
    transport: Box<dyn Transport>,
    rb: Vec<u8>,
    consumed: usize,
    cipher: CipherRx,
    recv_bytes: u64,
}

pub struct ConnWriter {
    transport: Box<dyn Transport>,
    cipher: CipherTx,
    sent_bytes: Arc<AtomicU64>,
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
        let sent_bytes = Arc::new(AtomicU64::new(0));
        Ok(Conn {
            reader: ConnReader {
                transport: reader,
                rb: Vec::with_capacity(128 * 1024),
                consumed: 0,
                cipher: CipherRx::disabled(),
                recv_bytes: 0,
            },
            writer: ConnWriter {
                transport: writer,
                cipher: CipherTx::disabled(),
                sent_bytes: sent_bytes.clone(),
            },
            sent_bytes,
            recv_bytes: 0,
            peer_desc,
            kind,
            session_id: 0,
            adaptive_viewport: false,
            #[cfg(feature = "quic")]
            bulk: None,
        })
    }

    pub fn set_cipher_pair(&mut self, rx: CipherRx, tx: CipherTx) {
        self.reader.cipher = rx;
        self.writer.cipher = tx;
    }

    pub fn into_split(self) -> (ConnReader, ConnWriter) {
        (self.reader, self.writer)
    }

    #[cfg(feature = "quic")]
    pub(crate) fn open_bulk(&mut self, controller: bool) -> std::io::Result<()> {
        let transport = self.reader.transport.open_bulk_stream(controller)?;
        self.bulk = Some(Self::new(transport)?.into_split());
        Ok(())
    }

    #[cfg(feature = "quic")]
    pub fn take_bulk(&mut self) -> Option<(ConnReader, ConnWriter)> {
        self.bulk.take()
    }

    pub fn sent_counter(&self) -> Arc<AtomicU64> {
        self.sent_bytes.clone()
    }

    pub fn peer_desc(&self) -> &str {
        &self.peer_desc
    }

    pub fn wire_protocol(&self) -> u16 {
        #[cfg(feature = "quic")]
        if self.reader.transport.quic_connection().is_some() {
            return crate::quic::VERSION;
        }
        crate::PROTO_VERSION
    }

    pub fn channel_binding(&self) -> std::io::Result<Option<[u8; 32]>> {
        #[cfg(feature = "quic")]
        return self.reader.transport.quic_connection().map(crate::quic::export).transpose();
        #[cfg(not(feature = "quic"))]
        Ok(None)
    }

    pub fn send(&mut self, f: &Frame) -> std::io::Result<()> {
        self.writer.send(f)
    }

    pub fn recv(&mut self) -> std::io::Result<Option<Frame>> {
        let result = self.reader.recv();
        self.recv_bytes = self.reader.recv_bytes;
        result
    }

    pub fn recv_timeout(&mut self, timeout: Duration) -> std::io::Result<Option<Frame>> {
        let result = self.reader.recv_timeout(timeout);
        self.recv_bytes = self.reader.recv_bytes;
        result
    }

    pub fn shutdown(&self) {
        self.reader.shutdown();
        self.writer.transport.shutdown();
    }

    pub fn finish_write(&mut self) {
        self.writer.finish_write();
    }
}

impl ConnWriter {
    pub fn finish_write(&mut self) {
        self.transport.finish_write();
    }

    #[cfg(feature = "quic")]
    pub fn video_sender(&self) -> Option<crate::quic::video::Sender> {
        self.transport.quic_connection().map(crate::quic::video::Sender::new)
    }

    pub fn framing_bytes(&self) -> usize {
        4 + crate::proto::HEADER_LEN
            + if self.cipher.enabled { 4 + crate::crypto::TAG_LEN } else { 0 }
    }

    pub fn shutdown(&self) {
        self.transport.shutdown();
    }

    pub fn send(&mut self, f: &Frame) -> std::io::Result<()> {
        let mut raw = Vec::with_capacity(f.encoded_len());
        f.encode(&mut raw);
        let out = self.cipher.seal(&raw, b"RCR");
        if out.is_empty() && self.cipher.enabled {
            return Err(std::io::Error::new(std::io::ErrorKind::Other, "加密失败"));
        }
        let mut framed = Vec::with_capacity(4 + out.len());
        framed.extend_from_slice(&(out.len() as u32).to_le_bytes());
        framed.extend_from_slice(&out);
        self.transport.write_all(&framed)?;
        self.sent_bytes
            .fetch_add(framed.len() as u64, Ordering::Relaxed);
        Ok(())
    }
}

impl ConnReader {
    #[cfg(feature = "quic")]
    pub fn open_window_workspace(&self, controller: bool) -> std::io::Result<(Self, ConnWriter)> {
        Ok(Conn::new(self.transport.open_bulk_stream(controller)?)?.into_split())
    }

    #[cfg(feature = "quic")]
    pub fn video_receiver(&self) -> Option<crate::quic::video::Receiver> {
        self.transport.quic_connection().map(crate::quic::video::Receiver::new)
    }

    /// 读取一条消息，等待超时且消息尚未收全时返回 `Ok(None)`。
    pub fn recv(&mut self) -> std::io::Result<Option<Frame>> {
        if let Some(f) = self.try_parse()? {
            return Ok(Some(f));
        }
        if self.consumed != 0 {
            self.rb.copy_within(self.consumed.., 0);
            self.rb.truncate(self.rb.len() - self.consumed);
            self.consumed = 0;
        }
        let mut tmp = [0u8; 64 * 1024];
        loop {
            match self.transport.read(&mut tmp) {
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
        let unread = &self.rb[self.consumed..];
        if unread.len() < 4 {
            return Ok(None);
        }
        let n = u32::from_le_bytes(unread[..4].try_into().unwrap()) as usize;
        if n > 32 * 1024 * 1024 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("帧长度 {n} 超限"),
            ));
        }
        if unread.len() < 4 + n {
            return Ok(None);
        }
        let body = &unread[4..4 + n];
        self.consumed += 4 + n;

        let plain = self
            .cipher
            .open(body, b"RCR")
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
        self.transport.shutdown();
    }
}

/// 判断是否为本地/内网地址
pub fn is_private_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local(),
        std::net::IpAddr::V6(v6) => v6.is_loopback(),
    }
}
