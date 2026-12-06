use super::Node;
use crate::transport::ConnectAttempt;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

pub(super) const REQUEST: &[u8; 7] = b"RCRR\0\x03\0";

pub struct ManagedHealth {
    pub capacity: usize,
    pub active: usize,
    pub waiting: usize,
    pub version: String,
}

fn proof(key: &str, nonce: &[u8; 16], response: &[u8]) -> Hmac<Sha256> {
    let mut mac = Hmac::new_from_slice(key.as_bytes()).expect("HMAC key");
    mac.update(b"RCRemote managed relay health v1\0");
    mac.update(nonce);
    mac.update(response);
    mac
}

impl Node {
    pub(super) fn report_managed_health(&self, mut stream: TcpStream) -> io::Result<()> {
        let Some(key) = self.key.as_ref().filter(|_| self.managed) else {
            return stream.write_all(b"NO");
        };
        let mut nonce = [0; 16];
        stream.read_exact(&mut nonce)?;
        let active = self.managed_active.load(Ordering::Acquire);
        let waiting = self
            .managed_slots
            .load(Ordering::Acquire)
            .saturating_sub(active);
        let version = crate::VERSION_STR.as_bytes();
        let mut data = Vec::with_capacity(13 + version.len());
        data.extend_from_slice(&(self.max_rooms as u32).to_be_bytes());
        data.extend_from_slice(&(active as u32).to_be_bytes());
        data.extend_from_slice(&(waiting as u32).to_be_bytes());
        data.push(version.len() as u8);
        data.extend_from_slice(version);
        let tag = proof(key, &nonce, &data).finalize().into_bytes();
        stream.write_all(b"MH")?;
        stream.write_all(&data)?;
        stream.write_all(&tag)
    }
}

pub fn probe_managed(address: &str, key: &str, timeout: Duration) -> io::Result<ManagedHealth> {
    let deadline = Instant::now() + timeout;
    let mut stream = address
        .to_socket_addrs()?
        .find_map(|address| {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            TcpStream::connect_timeout(&address, remaining).ok()
        })
        .ok_or(io::ErrorKind::NotConnected)?;
    stream.set_write_timeout(Some(timeout))?;
    let nonce = crate::crypto::rand_salt();
    stream.write_all(REQUEST)?;
    stream.write_all(&nonce)?;
    let attempt = ConnectAttempt::default();
    let mut read = |data: &mut [u8]| {
        attempt.read_relay_reply(
            &mut stream,
            data,
            deadline.saturating_duration_since(Instant::now()),
        )
    };
    let mut marker = [0; 2];
    read(&mut marker)?;
    if &marker != b"MH" {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut data = vec![0; 13];
    read(&mut data)?;
    let version_len = usize::from(data[12]);
    if !(1..=32).contains(&version_len) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    data.resize(13 + version_len, 0);
    read(&mut data[13..])?;
    let mut tag = [0; 32];
    read(&mut tag)?;
    proof(key, &nonce, &data)
        .verify_slice(&tag)
        .map_err(|_| io::ErrorKind::PermissionDenied)?;
    let number = |offset| u32::from_be_bytes(data[offset..offset + 4].try_into().unwrap()) as usize;
    let version = String::from_utf8(data[13..].to_vec()).map_err(|_| io::ErrorKind::InvalidData)?;
    Ok(ManagedHealth {
        capacity: number(0),
        active: number(4),
        waiting: number(8),
        version,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::{random_secret, reservation_key, reserve_room, Service};
    use crate::transport::RelayTransport;

    #[test]
    fn managed_health_requires_node_key_and_registration_is_scoped() {
        let key = random_secret();
        let service = Service::start_managed(0, key.clone(), 4, false).unwrap();
        let address = format!("127.0.0.1:{}", service.port());
        let timeout = Duration::from_secs(2);
        assert!(probe_managed(&address, &random_secret(), timeout).is_err());
        assert_eq!(probe_managed(&address, &key, timeout).unwrap().capacity, 4);
        let (_, delegated) = reserve_room(&key, 24_000);
        let (another_room, _) = reserve_room(&key, 24_000);
        assert!(RelayTransport::connect_private(
            &address,
            &another_room,
            Some(&delegated),
            &ConnectAttempt::default(),
            || panic!("wrong room"),
        )
        .is_err());
        let expired = format!("{:08x}001{}", 1, &another_room[11..]);
        let expired_key = reservation_key(&key, &expired);
        assert!(RelayTransport::connect_private(
            &address,
            &expired,
            Some(&expired_key),
            &ConnectAttempt::default(),
            || panic!("expired room"),
        )
        .is_err());
    }
}
