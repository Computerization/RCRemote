//! Local device favorites and LAN Wake-on-LAN.

use rcremote::proto::{Reader, Writer};
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::path::{Path, PathBuf};
use windows::core::w;
use windows::Win32::Foundation::{LocalFree, HLOCAL};
use windows::Win32::NetworkManagement::IpHelper::SendARP;
use windows::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};

const MAX_DEVICES: usize = 20;

#[derive(Clone)]
pub struct Device {
    pub addr: String,
    pub input: String,
    pub mac: Option<[u8; 6]>,
}

impl Device {
    pub fn label(&self) -> &str {
        if let Some((address, _)) = self
            .addr
            .strip_prefix("rcr-relay://")
            .and_then(|s| s.split_once('/'))
        {
            return address;
        }
        let relay = self.addr.split_once("://").map(|(_, rest)| rest);
        relay
            .map(|rest| {
                rest.splitn(3, '/')
                    .nth(2)
                    .map_or(rest, |direct| &rest[..rest.len() - direct.len() - 1])
            })
            .unwrap_or(&self.addr)
    }

    pub fn lan_address(&self) -> Option<SocketAddrV4> {
        let addr: SocketAddrV4 = self.addr.parse().ok()?;
        if addr.ip().is_private() || addr.ip().is_link_local() {
            Some(addr)
        } else {
            None
        }
    }
}

fn path() -> PathBuf {
    crate::paths::data_root().join("devices.dpapi")
}

pub fn load() -> Result<Vec<Device>, String> {
    let encrypted = match std::fs::read(path()) {
        Ok(bytes) if bytes.len() <= 128 * 1024 => bytes,
        Ok(_) => return Err("设备记录过大".into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.to_string()),
    };
    let content = protected(&encrypted, false)?;
    let mut reader = Reader::new(&content);
    let count = reader.u16()? as usize;
    if count > MAX_DEVICES {
        return Err("设备记录数量不符".into());
    }
    let mut devices = Vec::with_capacity(count);
    for _ in 0..count {
        let addr = reader.str()?;
        let input = reader.str()?;
        let mac = if reader.u8()? == 1 {
            Some(reader.take(6)?.try_into().unwrap())
        } else {
            None
        };
        devices.push(Device { addr, input, mac });
    }
    Ok(devices)
}

pub fn save(devices: &[Device]) -> Result<(), String> {
    let mut writer = Writer::new();
    writer.u16(devices.len() as u16);
    for device in devices {
        writer.str(&device.addr).str(&device.input);
        if let Some(mac) = device.mac {
            writer.u8(1).bytes(&mac);
        } else {
            writer.u8(0);
        }
    }
    save_protected(&path(), &writer.finish())
}

pub(crate) fn save_protected(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let encrypted = protected(bytes, true)?;
    let mut scratch = path.to_path_buf();
    scratch.set_extension(format!("{}.tmp", rcremote::crypto::gen_token()));
    std::fs::write(&scratch, encrypted).map_err(|error| error.to_string())?;
    if let Err(error) = std::fs::rename(&scratch, path) {
        let _ = std::fs::remove_file(scratch);
        return Err(error.to_string());
    }
    Ok(())
}

pub fn bookmark(devices: &mut Vec<Device>, input: &str) -> Result<(), String> {
    let input = input.trim();
    let (addr, _) = crate::connection::parse_target(input)?;
    let mut updated = devices.clone();
    let mac = updated
        .iter()
        .find(|device| device.addr == addr)
        .and_then(|device| device.mac);
    updated.retain(|device| device.addr != addr);
    updated.insert(
        0,
        Device {
            addr,
            input: input.into(),
            mac,
        },
    );
    updated.truncate(MAX_DEVICES);
    update(devices, updated)
}

pub fn update(devices: &mut Vec<Device>, updated: Vec<Device>) -> Result<(), String> {
    save(&updated)?;
    *devices = updated;
    Ok(())
}

pub(crate) fn protected(bytes: &[u8], encrypt: bool) -> Result<Vec<u8>, String> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr() as *mut u8,
    };
    let mut out = CRYPT_INTEGER_BLOB::default();
    unsafe {
        if encrypt {
            CryptProtectData(
                &input,
                w!("RCRemote"),
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        } else {
            CryptUnprotectData(
                &input,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        }
        .map_err(|error| error.to_string())?;
        let result = if out.cbData == 0 || out.pbData.is_null() {
            Vec::new()
        } else {
            std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec()
        };
        let _ = LocalFree(HLOCAL(out.pbData.cast()));
        Ok(result)
    }
}

fn source_address(target: SocketAddrV4) -> io::Result<Ipv4Addr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.connect(target)?;
    match socket.local_addr()?.ip() {
        std::net::IpAddr::V4(ip) => Ok(ip),
        _ => Err(io::Error::other("无法定位 IPv4 接口")),
    }
}

pub fn discover(target: SocketAddrV4) -> Result<[u8; 6], String> {
    let source = source_address(target).map_err(|error| error.to_string())?;
    let mut storage = [0u32; 2];
    let mut len = std::mem::size_of_val(&storage) as u32;
    let code = unsafe {
        SendARP(
            u32::from_ne_bytes(target.ip().octets()),
            u32::from_ne_bytes(source.octets()),
            storage.as_mut_ptr().cast(),
            &mut len,
        )
    };
    let b = storage[0].to_ne_bytes();
    let tail = storage[1].to_ne_bytes();
    let mac = [b[0], b[1], b[2], b[3], tail[0], tail[1]];
    if code == 0 && len == 6 && mac != [0; 6] {
        Ok(mac)
    } else {
        Err("未识别到网卡。请在同一局域网内让设备保持开机后重试".into())
    }
}

pub fn wake(target: SocketAddrV4, mac: [u8; 6]) -> Result<(), String> {
    let source = source_address(target).map_err(|error| error.to_string())?;
    let socket = UdpSocket::bind((source, 0)).map_err(|error| error.to_string())?;
    socket
        .set_broadcast(true)
        .map_err(|error| error.to_string())?;
    let packet = magic_packet(mac);
    socket
        .send_to(&packet, (Ipv4Addr::BROADCAST, 9))
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn magic_packet(mac: [u8; 6]) -> [u8; 102] {
    let mut packet = [255u8; 102];
    for part in packet[6..].chunks_exact_mut(6) {
        part.copy_from_slice(&mac);
    }
    packet
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magic_packet_matches_wol_format() {
        let mac = [0xab, 1, 2, 3, 4, 5];
        let packet = magic_packet(mac);
        assert_eq!(packet[..6], [255; 6]);
        assert!(packet[6..].chunks_exact(6).all(|part| part == mac));
    }
}
