//! RCRemote 核心协议库
//!
//! 设计要点（相对 UU远程/ToDesk 类产品的能力增强与可靠性修复）：
//! * 二进制小端协议，固定魔数 + 版本 + 消息类型，避免 JSON 往返开销
//! * 帧级分片（screen frame 自动切块），大帧不阻塞控制通道
//! * 令牌鉴权 + AES-256-GCM 会话加密（可选，默认开启）
//! * 传输层可插拔：直连 TCP / 中继（LAN 内自建 relay）
//! * 心跳 + RTT 采样，用于自适应码率

#![allow(clippy::too_many_arguments)]

pub mod assembler;
#[cfg(windows)]
pub mod clipboard;
pub mod codec;
pub mod filetx;
pub mod conncode;
pub mod crypto;
#[cfg(feature = "hub")]
pub mod hub;
pub mod nat;
pub mod net;
pub mod peer;
pub mod proto;
pub mod rate;
pub mod session;
pub mod relay;
pub mod transport;
pub mod util;
pub mod input;

pub use proto::*;

/// 协议魔数 'RCR1'
pub const MAGIC: u32 = 0x3152_4352;
/// 协议版本
pub const PROTO_VERSION: u16 = 1;
/// 单条消息最大负载（防内存炸弹）
pub const MAX_PAYLOAD: usize = 32 * 1024 * 1024;

pub const VERSION_STR: &str = env!("CARGO_PKG_VERSION");
