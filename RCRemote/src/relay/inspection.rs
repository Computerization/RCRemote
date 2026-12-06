//! Read-only relay checks. Looking up a room never pairs or removes it.

use super::{Node, PRIVATE_VERSION};
use crate::peer::PeerInfo;
use crate::transport::ConnectAttempt;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

// Version zero reserves a stable prefix independent of the pairing protocol.
pub(super) const REQUEST: &[u8; 6] = b"RCRR\0\x02";
const MAX_ANNOUNCEMENT: usize = 38;

#[derive(Debug, PartialEq, Eq)]
pub enum WaitingHost {
    Absent,
    Present(Option<PeerInfo>),
}

#[derive(Debug, PartialEq, Eq)]
pub enum RelayInspection {
    Legacy,
    Detected { node: PeerInfo, host: WaitingHost },
}

pub(crate) fn write_announcement(stream: &mut TcpStream, peer: &PeerInfo) -> io::Result<()> {
    let data = peer.encode();
    stream.write_all(&[data.len() as u8])?;
    stream.write_all(&data)
}

pub(super) fn read_announcement(stream: &mut TcpStream) -> io::Result<PeerInfo> {
    let mut length = [0];
    stream.read_exact(&mut length)?;
    read_peer(length[0], |data| stream.read_exact(data))
}

fn read_peer(length: u8, read: impl FnOnce(&mut [u8]) -> io::Result<()>) -> io::Result<PeerInfo> {
    let length = usize::from(length);
    if length > MAX_ANNOUNCEMENT {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut data = [0; MAX_ANNOUNCEMENT];
    read(&mut data[..length])?;
    PeerInfo::decode(&data[..length])
        .map_err(|reason| io::Error::new(io::ErrorKind::InvalidData, reason))
}

impl Node {
    pub(super) fn inspect(&self, mut stream: TcpStream, len: u8, protocol: u8) -> io::Result<()> {
        if len > 63 {
            return stream.write_all(b"NO");
        }
        let mut room = [0; 63];
        let room = &mut room[..usize::from(len)];
        stream.read_exact(room)?;
        let room = std::str::from_utf8(room).map_err(|_| io::ErrorKind::InvalidData)?;
        let host = if protocol == PRIVATE_VERSION && !super::valid_secret(room) {
            None
        } else {
            self.rooms
                .lock()
                .unwrap()
                .get(room)
                .map(|room| room.peer.clone())
        };
        stream.write_all(b"RI")?;
        write_announcement(&mut stream, &PeerInfo::local(u16::from(protocol)))?;
        match host {
            None => stream.write_all(&[0]),
            Some(None) => stream.write_all(&[1]),
            Some(Some(peer)) => {
                stream.write_all(&[2])?;
                write_announcement(&mut stream, &peer)
            }
        }
    }
}

pub fn inspect(
    address: &str,
    room: Option<&str>,
    timeout: Duration,
    attempt: &ConnectAttempt,
) -> io::Result<RelayInspection> {
    let room = room.unwrap_or("").as_bytes();
    if room.len() > 63 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let deadline = Instant::now() + timeout;
    let mut stream = address
        .to_socket_addrs()?
        .find_map(|address| {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || attempt.is_cancelled() {
                return None;
            }
            TcpStream::connect_timeout(&address, remaining).ok()
        })
        .ok_or(io::ErrorKind::NotConnected)?;
    attempt.attach(&stream)?;
    stream.set_write_timeout(Some(timeout))?;
    let mut packet = Vec::from(REQUEST.as_slice());
    packet.push(room.len() as u8);
    packet.extend_from_slice(room);
    stream.write_all(&packet)?;
    let mut read = |data: &mut [u8]| {
        attempt.read_relay_reply(
            &mut stream,
            data,
            deadline.saturating_duration_since(Instant::now()),
        )
    };
    let mut marker = [0; 2];
    read(&mut marker)?;
    if &marker == b"NO" {
        return Ok(RelayInspection::Legacy);
    }
    if &marker != b"RI" {
        return Err(io::ErrorKind::InvalidData.into());
    }
    fn peer(read: &mut impl FnMut(&mut [u8]) -> io::Result<()>) -> io::Result<PeerInfo> {
        let mut length = [0];
        read(&mut length)?;
        read_peer(length[0], read)
    }
    let node = peer(&mut read)?;
    let mut flag = [0];
    read(&mut flag)?;
    let host = match flag[0] {
        0 => WaitingHost::Absent,
        1 => WaitingHost::Present(None),
        2 => WaitingHost::Present(Some(peer(&mut read)?)),
        _ => return Err(io::ErrorKind::InvalidData.into()),
    };
    Ok(RelayInspection::Detected { node, host })
}
