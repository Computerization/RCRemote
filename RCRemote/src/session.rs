//! 带令牌的会话握手，主控、被控和验证工具共用。

use crate::crypto;
use crate::net::Conn;
use crate::peer::PeerInfo;
use crate::proto::{Frame, MsgType, Reader, Writer};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::sync::Mutex;
use std::time::Duration;

mod identity;
pub use identity::{DeviceId, DeviceKey};
use identity::{IdentityProof, CAPABILITY};

const TIMEOUT: Duration = Duration::from_secs(10);
const PREVIEW: u8 = 1;
const ADAPTIVE_VIEWPORT: &[u8] = b"RCRV\x01";
// Legacy peers ignore the sequence on Auth and return a zero sequence.
const BULK_STREAM_CAPABILITY: u32 = 1;

fn quic_proof(token: &str, binding: &[u8; 32], salt: &[u8; 16], side: &[u8]) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(token.as_bytes()).expect("HMAC key");
    mac.update(b"RCRemote QUIC authentication v2\0");
    mac.update(side);
    mac.update(salt);
    mac.update(binding);
    mac.finalize().into_bytes().into()
}

fn recv(conn: &mut Conn, expected: MsgType) -> Result<Frame, String> {
    let frame = conn
        .recv_timeout(TIMEOUT)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("等待 {expected:?} 超时"))?;
    if frame.msg_type != expected as u16 {
        return Err(format!("协议错误：期望 {expected:?}"));
    }
    Ok(frame)
}

fn send(conn: &mut Conn, kind: MsgType, payload: Writer) -> Result<(), String> {
    conn.send(&Frame::new(kind, 0, payload.finish()))
        .map_err(|e| e.to_string())
}

fn hello(client_name: &str, encrypt: bool) -> Writer {
    let mut hello = Writer::new();
    hello
        .str(crate::VERSION_STR)
        .str(client_name)
        .u8(u8::from(encrypt));
    hello
}

fn read_ack(ack: Frame) -> Result<(PeerInfo, [u8; 16], bool, bool), String> {
    if ack.msg_type != MsgType::HelloAck as u16 {
        return Err("协议错误：期望 HelloAck".into());
    }
    let mut reader = Reader::new(&ack.payload);
    let version = reader.str()?;
    let mut salt = [0; 16];
    salt.copy_from_slice(reader.take(16)?);
    let encrypt = match reader.u8()? {
        0 => false,
        1 => true,
        _ => return Err("对端加密设置无效".into()),
    };
    let protocol = if reader.remaining() == 2 {
        reader.u16()?
    } else {
        crate::PROTO_VERSION
    };
    Ok((
        PeerInfo::new(version, protocol),
        salt,
        encrypt,
        reader.rest() == CAPABILITY,
    ))
}

/// Reads the greeting only. Released hosts ignore the optional final byte and
/// still send HelloAck. No connection token is sent and no session is started.
pub fn preview_host(
    conn: &mut Conn,
    encrypt: bool,
    timeout: Duration,
) -> Result<(PeerInfo, bool), String> {
    let mut hello = hello("RCRemote", encrypt);
    hello.u8(PREVIEW);
    send(conn, MsgType::Hello, hello)?;
    let ack = conn
        .recv_timeout(timeout)
        .map_err(|e| e.to_string())?
        .ok_or("被控端没有响应")?;
    let (peer, _, remote_encrypt, _) = read_ack(ack)?;
    Ok((peer, remote_encrypt == encrypt))
}

pub fn authenticate_client(
    conn: &mut Conn,
    client_name: &str,
    token: &str,
    encrypt: bool,
) -> Result<String, String> {
    authenticate(
        conn,
        client_name,
        token,
        encrypt,
        &[],
        None::<Registration<'_, '_, ()>>,
    )
    .map(|(version, _)| version)
}

/// Advertise that mouse coordinates are based on ScreenInfo even when the
/// decoded image is smaller. Legacy hosts read the token and ignore the tail.
pub fn authenticate_client_with_viewport(
    conn: &mut Conn,
    client_name: &str,
    token: &str,
    encrypt: bool,
) -> Result<String, String> {
    authenticate(
        conn,
        client_name,
        token,
        encrypt,
        ADAPTIVE_VIEWPORT,
        None::<Registration<'_, '_, ()>>,
    )
    .map(|(version, _)| version)
}

type Registration<'a, 'key, T> = (
    &'a dyn Fn() -> Result<&'key DeviceKey, String>,
    &'a mut dyn FnMut(DeviceId) -> Result<T, String>,
);

/// The registration callback runs only for a verified device identity. Its
/// returned guard is held by the caller for the lifetime of the session.
pub fn authenticate_client_with_identity<'key, T>(
    conn: &mut Conn,
    client_name: &str,
    token: &str,
    encrypt: bool,
    load_key: impl Fn() -> Result<&'key DeviceKey, String>,
    mut register: impl FnMut(DeviceId) -> Result<T, String>,
) -> Result<(String, Option<T>), String> {
    authenticate(
        conn,
        client_name,
        token,
        encrypt,
        ADAPTIVE_VIEWPORT,
        Some((&load_key, &mut register)),
    )
}

fn authenticate<T>(
    conn: &mut Conn,
    client_name: &str,
    token: &str,
    encrypt: bool,
    auth_extension: &[u8],
    registration: Option<Registration<'_, '_, T>>,
) -> Result<(String, Option<T>), String> {
    if token.is_empty() {
        return Err("缺少连接令牌".into());
    }
    let binding = conn.channel_binding().map_err(|error| error.to_string())?;
    let mut greeting = hello(client_name, encrypt);
    if registration.is_some() && binding.is_some() {
        greeting.bytes(CAPABILITY);
    }
    send(conn, MsgType::Hello, greeting)?;
    let (peer, salt, remote_encrypt, device_identity) = read_ack(recv(conn, MsgType::HelloAck)?)?;
    if remote_encrypt != encrypt {
        return Err("双方加密设置不一致，未发送令牌".into());
    }
    if encrypt && binding.is_none() {
        let (rx, tx) = crypto::make_pair(token, &salt, false);
        conn.set_cipher_pair(rx, tx);
    }
    let mut auth = Writer::new();
    let registration = match registration.filter(|_| device_identity && binding.is_some()) {
        Some((load_key, register)) => Some((load_key()?, register)),
        None => None,
    };
    if let Some(binding) = binding {
        let proof = quic_proof(token, &binding, &salt, b"controller");
        auth.bytes(&proof).bytes(auth_extension);
        if let Some((key, _)) = &registration {
            IdentityProof {
                token_proof: &proof,
                side: b"controller",
                controller: None,
            }
            .write(&mut auth, key);
        }
    } else {
        auth.str(token).bytes(auth_extension);
    }
    let bulk = cfg!(feature = "quic") && binding.is_some() && registration.is_some();
    conn.send(&Frame::new(MsgType::Auth, if bulk { BULK_STREAM_CAPABILITY } else { 0 }, auth.finish()))
        .map_err(|error| error.to_string())?;
    let result = recv(conn, MsgType::AuthResult)?;
    let mut r = Reader::new(&result.payload);
    let accepted = r.u8()? == 1;
    let message = r.str()?;
    if !accepted {
        return Err(format!("鉴权失败：{message}"));
    }
    let mut lease = None;
    if let Some(binding) = binding {
        let expected = quic_proof(token, &binding, &salt, b"host");
        if !crypto::ct_eq(r.take(expected.len())?, &expected) {
            return Err("被控端无法证明连接码与当前会话匹配".into());
        }
        if let Some((key, register)) = registration {
            let id = IdentityProof {
                token_proof: &expected,
                side: b"host",
                controller: Some(&key.public_key()),
            }
            .read(&mut r)?;
            let guard = match register(id) {
                Ok(guard) => guard,
                Err(error) => {
                    conn.finish_write();
                    return Err(error);
                }
            };
            // The host already holds its lease and waits for this message
            // before granting access to input or sending the desktop.
            send(conn, MsgType::Auth, Writer::new())?;
            lease = Some(guard);
        }
    }
    conn.session_id = u64::from_le_bytes(salt[..8].try_into().unwrap());
    #[cfg(feature = "quic")]
    if bulk && result.seq == BULK_STREAM_CAPABILITY {
        conn.open_bulk(true).map_err(|error| error.to_string())?;
    }
    Ok((peer.version.unwrap_or_default(), lease))
}

pub fn authenticate_host(
    conn: &mut Conn,
    token: &Mutex<String>,
    encrypt: bool,
) -> Result<Option<PeerInfo>, String> {
    authenticate_inbound(conn, token, encrypt, None::<Registration<'_, '_, ()>>, false)
        .map(|peer| peer.map(|(info, _)| info))
}

pub fn authenticate_host_with_identity<'key, T>(
    conn: &mut Conn,
    token: &Mutex<String>,
    encrypt: bool,
    load_key: impl Fn() -> Result<&'key DeviceKey, String>,
    mut register: impl FnMut(DeviceId) -> Result<T, String>,
) -> Result<Option<(PeerInfo, Option<T>)>, String> {
    authenticate_inbound(conn, token, encrypt, Some((&load_key, &mut register)), true)
}

/// Verifies device identities for a host that only handles the control stream.
pub fn authenticate_host_with_identity_without_bulk<'key, T>(
    conn: &mut Conn,
    token: &Mutex<String>,
    encrypt: bool,
    load_key: impl Fn() -> Result<&'key DeviceKey, String>,
    mut register: impl FnMut(DeviceId) -> Result<T, String>,
) -> Result<Option<(PeerInfo, Option<T>)>, String> {
    authenticate_inbound(conn, token, encrypt, Some((&load_key, &mut register)), false)
}

fn authenticate_inbound<T>(
    conn: &mut Conn,
    token: &Mutex<String>,
    encrypt: bool,
    registration: Option<Registration<'_, '_, T>>,
    allow_bulk: bool,
) -> Result<Option<(PeerInfo, Option<T>)>, String> {
    let hello = recv(conn, MsgType::Hello)?;
    let mut r = Reader::new(&hello.payload);
    let client = PeerInfo::new(r.str()?, conn.wire_protocol());
    let _client_name = r.str()?;
    let requested_encrypt = r.u8()?;
    let extension = r.rest();
    let preview = extension == [PREVIEW];
    if !preview && requested_encrypt != u8::from(encrypt) {
        return Err("双方加密设置不一致".into());
    }
    let snapshot = token.lock().unwrap().clone();
    if snapshot.is_empty() {
        return Err("被控端未设置令牌".into());
    }
    let salt = crypto::rand_salt();
    let binding = conn.channel_binding().map_err(|error| error.to_string())?;
    let registration = registration.filter(|_| extension == CAPABILITY && binding.is_some());
    let mut ack = Writer::new();
    ack.str(crate::VERSION_STR)
        .bytes(&salt)
        .u8(u8::from(encrypt));
    if preview {
        ack.u16(conn.wire_protocol());
    } else if registration.is_some() {
        ack.bytes(CAPABILITY);
    }
    send(conn, MsgType::HelloAck, ack)?;
    if preview {
        conn.finish_write();
        return Ok(None);
    }
    if encrypt && binding.is_none() {
        let (rx, tx) = crypto::make_pair(&snapshot, &salt, true);
        conn.set_cipher_pair(rx, tx);
    }
    let frame = recv(conn, MsgType::Auth)?;
    let bulk = allow_bulk && cfg!(feature = "quic") && binding.is_some() && registration.is_some()
        && frame.seq == BULK_STREAM_CAPABILITY;
    let mut auth = Reader::new(&frame.payload);
    let controller_proof =
        binding.map(|binding| quic_proof(&snapshot, &binding, &salt, b"controller"));
    let proof_valid = if let Some(expected) = &controller_proof {
        crypto::ct_eq(auth.take(expected.len())?, expected)
    } else {
        crypto::ct_eq(auth.str()?.as_bytes(), snapshot.as_bytes())
    };
    // 换码前已开始但未完成鉴权的旧连接也会失效。
    let token_valid =
        proof_valid && crypto::ct_eq(snapshot.as_bytes(), token.lock().unwrap().as_bytes());
    if !token_valid {
        return reject(conn, "令牌无效或已更换");
    }
    let mut result = Writer::new();
    result.u8(1).str("OK");
    let host_proof = binding.map(|binding| quic_proof(&snapshot, &binding, &salt, b"host"));
    if let Some(proof) = &host_proof {
        result.bytes(proof);
    }
    let (adaptive_viewport, lease) = if let Some((load_key, register)) = registration {
        if auth.take(ADAPTIVE_VIEWPORT.len())? != ADAPTIVE_VIEWPORT {
            return reject(conn, "设备身份消息格式无效");
        }
        let id = IdentityProof {
            token_proof: controller_proof.as_ref().unwrap(),
            side: b"controller",
            controller: None,
        }
        .read(&mut auth)?;
        let key = match load_key() {
            Ok(key) => key,
            Err(error) => return reject(conn, &error),
        };
        let guard = match register(id) {
            Ok(guard) => guard,
            Err(error) => return reject(conn, &error),
        };
        IdentityProof {
            token_proof: host_proof.as_ref().unwrap(),
            side: b"host",
            controller: Some(&id),
        }
        .write(&mut result, key);
        (true, Some(guard))
    } else {
        (auth.rest() == ADAPTIVE_VIEWPORT, None)
    };
    conn.send(&Frame::new(MsgType::AuthResult, if bulk { BULK_STREAM_CAPABILITY } else { 0 }, result.finish()))
        .map_err(|error| error.to_string())?;
    if lease.is_some() {
        if !recv(conn, MsgType::Auth)?.payload.is_empty() {
            return Err("设备身份确认消息格式无效".into());
        }
        if !crypto::ct_eq(snapshot.as_bytes(), token.lock().unwrap().as_bytes()) {
            return Err("令牌无效或已更换".into());
        }
    }
    conn.session_id = u64::from_le_bytes(salt[..8].try_into().unwrap());
    conn.adaptive_viewport = adaptive_viewport;
    #[cfg(feature = "quic")]
    if bulk {
        conn.open_bulk(false).map_err(|error| error.to_string())?;
    }
    Ok(Some((client, lease)))
}

fn reject<T>(conn: &mut Conn, message: &str) -> Result<T, String> {
    let mut result = Writer::new();
    result.u8(0).str(message);
    send(conn, MsgType::AuthResult, result)?;
    conn.finish_write();
    Err(format!("鉴权失败：{message}"))
}
