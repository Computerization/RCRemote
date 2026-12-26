use std::env;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};
use std::time::Duration;

const REQUIRED: &str = "请通过 RCU CORE 启动此服务 / Start this service using RCU CORE (https://github.com/RulerCor/RCU)";

pub fn require_managed_launch() -> Result<(), String> {
    let address = env::var("RCU_LAUNCH_ADDRESS")
        .ok()
        .and_then(|value| value.parse::<SocketAddrV4>().ok())
        .filter(|address| *address.ip() == Ipv4Addr::LOCALHOST && address.port() != 0)
        .ok_or(REQUIRED)?;
    let ticket = env::var("RCU_LAUNCH_TICKET").map_err(|_| REQUIRED)?;
    if ticket.len() != 64
        || !ticket
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(REQUIRED.into());
    }
    let timeout = Duration::from_secs(3);
    let mut socket = TcpStream::connect_timeout(&address.into(), timeout).map_err(|_| REQUIRED)?;
    socket
        .set_read_timeout(Some(timeout))
        .map_err(|_| REQUIRED)?;
    socket
        .set_write_timeout(Some(timeout))
        .map_err(|_| REQUIRED)?;
    write!(
        socket,
        "POST /rcu-launch HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {ticket}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
    )
    .map_err(|_| REQUIRED)?;
    let mut status = [0; 13];
    socket.read_exact(&mut status).map_err(|_| REQUIRED)?;
    if &status != b"HTTP/1.1 204 " {
        return Err(REQUIRED.into());
    }
    Ok(())
}
