//! 带令牌的会话握手，主控、被控和验证工具共用。

use crate::crypto;
use crate::net::Conn;
use crate::peer::PeerInfo;
use crate::proto::{Frame, MsgType, Reader, Writer};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::sync::Mutex;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(10);
const PREVIEW: u8 = 1;
const ADAPTIVE_VIEWPORT: &[u8] = b"RCRV\x01";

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

fn read_ack(ack: Frame) -> Result<(PeerInfo, [u8; 16], bool), String> {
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
    Ok((PeerInfo::new(version, protocol), salt, encrypt))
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
    let (peer, _, remote_encrypt) = read_ack(ack)?;
    Ok((peer, remote_encrypt == encrypt))
}

pub fn authenticate_client(
    conn: &mut Conn,
    client_name: &str,
    token: &str,
    encrypt: bool,
) -> Result<String, String> {
    authenticate(conn, client_name, token, encrypt, &[])
}

/// Advertise that mouse coordinates are based on ScreenInfo even when the
/// decoded image is smaller. Legacy hosts read the token and ignore the tail.
pub fn authenticate_client_with_viewport(
    conn: &mut Conn,
    client_name: &str,
    token: &str,
    encrypt: bool,
) -> Result<String, String> {
    authenticate(conn, client_name, token, encrypt, ADAPTIVE_VIEWPORT)
}

fn authenticate(
    conn: &mut Conn,
    client_name: &str,
    token: &str,
    encrypt: bool,
    auth_extension: &[u8],
) -> Result<String, String> {
    if token.is_empty() {
        return Err("缺少连接令牌".into());
    }
    send(conn, MsgType::Hello, hello(client_name, encrypt))?;
    let (peer, salt, remote_encrypt) = read_ack(recv(conn, MsgType::HelloAck)?)?;
    if remote_encrypt != encrypt {
        return Err("双方加密设置不一致，未发送令牌".into());
    }
    let binding = conn.channel_binding().map_err(|error| error.to_string())?;
    if encrypt && binding.is_none() {
        let (rx, tx) = crypto::make_pair(token, &salt, false);
        conn.set_cipher_pair(rx, tx);
    }
    let mut auth = Writer::new();
    if let Some(binding) = binding {
        auth.bytes(&quic_proof(token, &binding, &salt, b"controller"));
    } else {
        auth.str(token);
    }
    auth.bytes(auth_extension);
    send(conn, MsgType::Auth, auth)?;
    let result = recv(conn, MsgType::AuthResult)?;
    let mut r = Reader::new(&result.payload);
    let accepted = r.u8()? == 1;
    let message = r.str()?;
    if !accepted {
        return Err(format!("鉴权失败：{message}"));
    }
    if let Some(binding) = binding {
        let expected = quic_proof(token, &binding, &salt, b"host");
        if !crypto::ct_eq(r.take(expected.len())?, &expected) {
            return Err("被控端无法证明连接码与当前会话匹配".into());
        }
    }
    conn.session_id = u64::from_le_bytes(salt[..8].try_into().unwrap());
    Ok(peer.version.unwrap_or_default())
}

pub fn authenticate_host(
    conn: &mut Conn,
    token: &Mutex<String>,
    encrypt: bool,
) -> Result<Option<PeerInfo>, String> {
    let hello = recv(conn, MsgType::Hello)?;
    let mut r = Reader::new(&hello.payload);
    let client = PeerInfo::new(r.str()?, conn.wire_protocol());
    let _client_name = r.str()?;
    let requested_encrypt = r.u8()?;
    let preview = r.remaining() == 1 && r.u8()? == PREVIEW;
    if !preview && requested_encrypt != u8::from(encrypt) {
        return Err("双方加密设置不一致".into());
    }
    let snapshot = token.lock().unwrap().clone();
    if snapshot.is_empty() {
        return Err("被控端未设置令牌".into());
    }
    let salt = crypto::rand_salt();
    let mut ack = Writer::new();
    ack.str(crate::VERSION_STR)
        .bytes(&salt)
        .u8(u8::from(encrypt));
    if preview {
        ack.u16(conn.wire_protocol());
    }
    send(conn, MsgType::HelloAck, ack)?;
    if preview {
        conn.finish_write();
        return Ok(None);
    }
    let binding = conn.channel_binding().map_err(|error| error.to_string())?;
    if encrypt && binding.is_none() {
        let (rx, tx) = crypto::make_pair(&snapshot, &salt, true);
        conn.set_cipher_pair(rx, tx);
    }
    let frame = recv(conn, MsgType::Auth)?;
    let mut auth = Reader::new(&frame.payload);
    let proof_valid = if let Some(binding) = binding {
        let expected = quic_proof(&snapshot, &binding, &salt, b"controller");
        crypto::ct_eq(auth.take(expected.len())?, &expected)
    } else {
        crypto::ct_eq(auth.str()?.as_bytes(), snapshot.as_bytes())
    };
    let adaptive_viewport = auth.take(auth.remaining())? == ADAPTIVE_VIEWPORT;
    // 换码前已开始但未完成鉴权的旧连接也会失效。
    let accepted = proof_valid
        && crypto::ct_eq(snapshot.as_bytes(), token.lock().unwrap().as_bytes());
    let mut result = Writer::new();
    result.u8(u8::from(accepted)).str(if accepted {
        "OK"
    } else {
        "令牌无效或已更换"
    });
    if let Some(binding) = binding.filter(|_| accepted) {
        result.bytes(&quic_proof(&snapshot, &binding, &salt, b"host"));
    }
    send(conn, MsgType::AuthResult, result)?;
    if !accepted {
        conn.finish_write();
        return Err("鉴权失败".into());
    }
    conn.session_id = u64::from_le_bytes(salt[..8].try_into().unwrap());
    conn.adaptive_viewport = adaptive_viewport;
    Ok(Some(client))
}
