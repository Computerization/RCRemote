//! RCRemote 核心协议库
//!
//! 设计要点（相对 UU远程/ToDesk 类产品的能力增强与可靠性修复）：
//! * 二进制小端协议，固定魔数 + 版本 + 消息类型，避免 JSON 往返开销
//! * 帧级分片（screen frame 自动切块），大帧不阻塞控制通道
//! * 连接令牌鉴权与 QUIC TLS 1.3 加密
//! * UDP 直连和中继共用 QUIC 会话；旧 TCP 实现保留供协议回归
//! * 心跳 + RTT 采样，用于自适应码率

#![allow(clippy::too_many_arguments)]

pub mod assembler;
pub mod avc444;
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
#[cfg(any(feature = "hub", feature = "udp-relay"))]
pub mod rcu;
pub mod session;
pub mod relay;
#[cfg(feature = "hub")]
pub mod relay_update;
pub mod transport;
#[cfg(feature = "quic")]
pub mod quic;
#[cfg(feature = "udp-relay")]
pub mod udp_relay;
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
