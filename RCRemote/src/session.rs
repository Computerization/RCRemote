//! 带令牌的会话握手，主控、被控和验证工具共用。

use crate::crypto;
use crate::net::Conn;
use crate::proto::{Frame, MsgType, Reader, Writer};
use std::sync::Mutex;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(10);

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

pub fn authenticate_client(
    conn: &mut Conn,
    client_name: &str,
    token: &str,
    encrypt: bool,
) -> Result<String, String> {
    if token.is_empty() {
        return Err("缺少连接令牌".into());
    }
    let mut hello = Writer::new();
    hello
        .str(crate::VERSION_STR)
        .str(client_name)
        .u8(u8::from(encrypt));
    send(conn, MsgType::Hello, hello)?;

    let ack = recv(conn, MsgType::HelloAck)?;
    let mut r = Reader::new(&ack.payload);
    let version = r.str()?;
    let mut salt = [0; 16];
    salt.copy_from_slice(r.take(16)?);
    if r.u8()? != u8::from(encrypt) {
        return Err("双方加密设置不一致，未发送令牌".into());
    }
    if encrypt {
        let (rx, tx) = crypto::make_pair(token, &salt, false);
        conn.set_cipher_pair(rx, tx);
    }
    let mut auth = Writer::new();
    auth.str(token);
    send(conn, MsgType::Auth, auth)?;
    let result = recv(conn, MsgType::AuthResult)?;
    let mut r = Reader::new(&result.payload);
    let accepted = r.u8()? == 1;
    let message = r.str()?;
    if !accepted {
        return Err(format!("鉴权失败：{message}"));
    }
    conn.session_id = u64::from_le_bytes(salt[..8].try_into().unwrap());
    Ok(version)
}

pub fn authenticate_host(
    conn: &mut Conn,
    token: &Mutex<String>,
    encrypt: bool,
) -> Result<(), String> {
    let hello = recv(conn, MsgType::Hello)?;
    let mut r = Reader::new(&hello.payload);
    let _client_version = r.str()?;
    let _client_name = r.str()?;
    if r.u8()? != u8::from(encrypt) {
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
    send(conn, MsgType::HelloAck, ack)?;
    if encrypt {
        let (rx, tx) = crypto::make_pair(&snapshot, &salt, true);
        conn.set_cipher_pair(rx, tx);
    }
    let frame = recv(conn, MsgType::Auth)?;
    let supplied = Reader::new(&frame.payload).str()?;
    // 换码前已开始但未完成鉴权的旧连接也会失效。
    let accepted = crypto::ct_eq(supplied.as_bytes(), snapshot.as_bytes())
        && crypto::ct_eq(snapshot.as_bytes(), token.lock().unwrap().as_bytes());
    let mut result = Writer::new();
    result.u8(u8::from(accepted)).str(if accepted {
        "OK"
    } else {
        "令牌无效或已更换"
    });
    send(conn, MsgType::AuthResult, result)?;
    if !accepted {
        return Err("鉴权失败".into());
    }
    conn.session_id = u64::from_le_bytes(salt[..8].try_into().unwrap());
    Ok(())
}
