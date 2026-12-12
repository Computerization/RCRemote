//! RCRemote double-AVC envelope, separate from RDP bitmap streams.
//!
//! Layout is three four-byte fields (magic/version, main length, auxiliary
//! length) followed by the main and auxiliary H.264 access units in that order.
//! Lengths are unsigned little-endian byte counts. Both streams are required.
//! The caller supplies the transport limit including the header.

use super::Error;

const MAGIC: [u8; 4] = *b"A44\x01";
pub const ENVELOPE_HEADER_LEN: usize = 12;

/// Two encoded H.264 payloads in one RCRemote codec-7 frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EncodedPair<'a> {
    pub main: &'a [u8],
    pub aux: &'a [u8],
}

/// Write the RCRemote envelope around two already encoded H.264 payloads.
pub fn encode_envelope(main: &[u8], aux: &[u8], max_len: usize) -> Result<Vec<u8>, Error> {
    if main.is_empty() || aux.is_empty() {
        return Err(Error::Envelope);
    }
    let main_len = u32::try_from(main.len()).map_err(|_| Error::EnvelopeTooLarge)?;
    let aux_len = u32::try_from(aux.len()).map_err(|_| Error::EnvelopeTooLarge)?;
    let size = ENVELOPE_HEADER_LEN
        .checked_add(main.len())
        .and_then(|size| size.checked_add(aux.len()))
        .filter(|&size| size <= max_len)
        .ok_or(Error::EnvelopeTooLarge)?;
    let mut data = Vec::new();
    data.try_reserve_exact(size)
        .map_err(|_| Error::Allocation)?;
    data.extend_from_slice(&MAGIC);
    data.extend_from_slice(&main_len.to_le_bytes());
    data.extend_from_slice(&aux_len.to_le_bytes());
    data.extend_from_slice(main);
    data.extend_from_slice(aux);
    Ok(data)
}

/// Validate lengths and borrow the H.264 payloads without allocation.
pub fn decode_envelope(data: &[u8], max_len: usize) -> Result<EncodedPair<'_>, Error> {
    if data.len() > max_len {
        return Err(Error::EnvelopeTooLarge);
    }
    let (header, payload) = data
        .split_first_chunk::<ENVELOPE_HEADER_LEN>()
        .ok_or(Error::Envelope)?;
    let [a, b, c, version, m0, m1, m2, m3, a0, a1, a2, a3] = *header;
    if [a, b, c, version] != MAGIC {
        return Err(Error::Envelope);
    }
    let main_len = u32::from_le_bytes([m0, m1, m2, m3]) as usize;
    let aux_len = u32::from_le_bytes([a0, a1, a2, a3]) as usize;
    if main_len == 0 || aux_len == 0 {
        return Err(Error::Envelope);
    }
    let (main, aux) = payload.split_at_checked(main_len).ok_or(Error::Envelope)?;
    if aux.len() != aux_len {
        return Err(Error::Envelope);
    }
    Ok(EncodedPair { main, aux })
}
