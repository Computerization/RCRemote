//! 会话加密：AES-256-GCM
//!
//! 设计要点（修复点）：
//! * 加解密对象拆分为独立 Tx / Rx，读写分离后收发线程各持一个，无共享锁竞争
//! * nonce 双向独立单调计数 + 接收端重放检测（拒绝 ctr < 期望值）
//! * 密钥由 令牌 + 握手盐 经 SHA-256 派生，方向用不同标签区分

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use sha2::{Digest, Sha256};

pub const KEY_LEN: usize = 32;
pub const NONCE_LEN: usize = 12;
pub const TAG_LEN: usize = 16;

pub struct CipherTx {
    aead: Aes256Gcm,
    ctr: u64,
    pub enabled: bool,
}

pub struct CipherRx {
    aead: Aes256Gcm,
    ctr: u64,
    pub enabled: bool,
}

fn derive(token: &str, salt: &[u8; 16], label: &[u8]) -> [u8; KEY_LEN] {
    let mut h = Sha256::new();
    h.update(label);
    h.update(salt);
    h.update(token.as_bytes());
    h.finalize().into()
}

fn zero_cipher() -> Aes256Gcm {
    Aes256Gcm::new_from_slice(&[0u8; 32]).expect("key len")
}

impl CipherTx {
    pub fn disabled() -> Self {
        CipherTx {
            aead: zero_cipher(),
            ctr: 0,
            enabled: false,
        }
    }
    fn new(key: &[u8; KEY_LEN]) -> Self {
        CipherTx {
            aead: Aes256Gcm::new_from_slice(key).expect("key len"),
            ctr: 0,
            enabled: true,
        }
    }
    fn next_nonce(&mut self) -> [u8; NONCE_LEN] {
        let mut n = [0u8; NONCE_LEN];
        n[4..].copy_from_slice(&self.ctr.to_be_bytes());
        self.ctr = self.ctr.wrapping_add(1);
        n
    }
    /// 加密，返回 [4 字节计数器][密文+tag]
    pub fn seal(&mut self, plain: &[u8], aad: &[u8]) -> Vec<u8> {
        if !self.enabled {
            return plain.to_vec();
        }
        let ctr = self.ctr;
        let nonce = self.next_nonce();
        let ct = match self
            .aead
            .encrypt(Nonce::from_slice(&nonce), Payload { msg: plain, aad })
        {
            Ok(c) => c,
            Err(_) => return Vec::new(),
        };
        let mut out = Vec::with_capacity(4 + ct.len());
        out.extend_from_slice(&(ctr as u32).to_le_bytes());
        out.extend_from_slice(&ct);
        out
    }
}

impl CipherRx {
    pub fn disabled() -> Self {
        CipherRx {
            aead: zero_cipher(),
            ctr: 0,
            enabled: false,
        }
    }
    fn new(key: &[u8; KEY_LEN]) -> Self {
        CipherRx {
            aead: Aes256Gcm::new_from_slice(key).expect("key len"),
            ctr: 0,
            enabled: true,
        }
    }
    pub fn open(&mut self, sealed: &[u8], aad: &[u8]) -> Result<Vec<u8>, String> {
        if !self.enabled {
            return Ok(sealed.to_vec());
        }
        if sealed.len() < 4 + TAG_LEN {
            return Err("sealed frame too short".into());
        }
        let ctr = u32::from_le_bytes([sealed[0], sealed[1], sealed[2], sealed[3]]) as u64;
        if ctr < self.ctr {
            return Err(format!("重放检测: ctr={ctr} 期望={}", self.ctr));
        }
        let mut nonce = [0u8; NONCE_LEN];
        nonce[4..].copy_from_slice(&ctr.to_be_bytes());
        let pt = self
            .aead
            .decrypt(Nonce::from_slice(&nonce), Payload { msg: &sealed[4..], aad })
            .map_err(|_| "解密失败（令牌不匹配或数据被篡改）".to_string())?;
        self.ctr = ctr + 1;
        Ok(pt)
    }
}

/// 生成一对收发 cipher。
///
/// 方向约定：
///   c2s = 客户端发、服务端收
///   s2c = 服务端发、客户端收
/// 因此 is_server=true 时：发送用 s2c、接收用 c2s；客户端相反。
pub fn make_pair(token: &str, salt: &[u8; 16], is_server: bool) -> (CipherRx, CipherTx) {
    let c2s = derive(token, salt, b"RCRemote-v1-c2s");
    let s2c = derive(token, salt, b"RCRemote-v1-s2c");
    if is_server {
        (CipherRx::new(&c2s), CipherTx::new(&s2c))
    } else {
        (CipherRx::new(&s2c), CipherTx::new(&c2s))
    }
}

pub fn make_disabled_pair() -> (CipherRx, CipherTx) {
    (CipherRx::disabled(), CipherTx::disabled())
}

/// 生成随机令牌（12 位，4-4-4 分组）
pub fn gen_token() -> String {
    const ALPH: &[u8] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
    let mut buf = [0u8; 12];
    getrandom::getrandom(&mut buf).expect("rng");
    let mut out = String::with_capacity(14);
    for (i, b) in buf.iter().enumerate() {
        out.push(ALPH[(*b as usize) % ALPH.len()] as char);
        if i == 3 || i == 7 {
            out.push('-');
        }
    }
    out
}

pub fn rand_salt() -> [u8; 16] {
    let mut s = [0u8; 16];
    getrandom::getrandom(&mut s).expect("rng");
    s
}

/// 常量时间比较
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut d = 0u8;
    for i in 0..a.len() {
        d |= a[i] ^ b[i];
    }
    d == 0
}
