//! FLV supplies explicit packet lengths in both pipe directions. The muxer
//! can flush an entire access unit as soon as it is produced, and the demuxer
//! can give it to the decoder without looking for the next Annex B picture.

use super::h264::{annex_b, extended_profile, Parameters, START_CODE};
use super::AccessUnit;
use std::io::Read;

const HEADER: &[u8] = b"FLV\x01\x01\x00\x00\x00\x09\x00\x00\x00\x00";
const TAG_HEADER: usize = 11;
const VIDEO_TAG: u8 = 9;
const AVC_HEADER: usize = 5;
pub(super) const MAX_PACKET: usize = 0xff_ffff - AVC_HEADER;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Configuration {
    sps: Vec<u8>,
    pps: Vec<u8>,
}

impl From<Parameters<'_>> for Configuration {
    fn from(params: Parameters<'_>) -> Self {
        Self {
            sps: params.sps.to_vec(),
            pps: params.pps.to_vec(),
        }
    }
}

#[derive(Default)]
pub(super) struct Reader {
    header_read: bool,
    config: Option<Configuration>,
}

impl Reader {
    pub fn picture(&mut self, source: &mut impl Read) -> Result<AccessUnit, String> {
        if !self.header_read {
            let mut header = [0; HEADER.len()];
            read(source, &mut header)?;
            if header != HEADER {
                return Err("unexpected FFmpeg FLV header".into());
            }
            self.header_read = true;
        }
        for _ in 0..4 {
            let mut header = [0; TAG_HEADER];
            read(source, &mut header)?;
            let len = read_u24(&header[1..4]) as usize;
            if header[0] != VIDEO_TAG || header[8..] != [0, 0, 0] || len <= AVC_HEADER {
                return Err("unexpected FFmpeg FLV video tag".into());
            }
            let mut avc = [0; AVC_HEADER];
            read(source, &mut avc)?;
            let keyframe = match avc[0] {
                0x17 => true,
                0x27 => false,
                _ => return Err("expected FFmpeg H.264 video tag".into()),
            };
            if avc[2..] != [0, 0, 0] {
                return Err("unexpected reordered FFmpeg frame".into());
            }
            let mut payload = vec![0; len - AVC_HEADER];
            read(source, &mut payload)?;
            let mut previous = [0; 4];
            read(source, &mut previous)?;
            if u32::from_be_bytes(previous) as usize != len + TAG_HEADER {
                return Err("invalid FFmpeg FLV tag length".into());
            }
            match avc[1] {
                0 if keyframe => self.config = Some(read_configuration(&payload)?),
                1 => {
                    let config = self
                        .config
                        .as_ref()
                        .ok_or("missing FFmpeg H.264 configuration")?;
                    let mut data =
                        Vec::with_capacity(payload.len() + config.sps.len() + config.pps.len() + 8);
                    if keyframe {
                        for nalu in [&config.sps, &config.pps] {
                            data.extend_from_slice(START_CODE);
                            data.extend_from_slice(nalu);
                        }
                    }
                    let mut cursor = payload.as_slice();
                    while !cursor.is_empty() {
                        let nalu = read_nalu(&mut cursor, 4)?;
                        data.extend_from_slice(START_CODE);
                        data.extend_from_slice(nalu);
                    }
                    if data.len() > MAX_PACKET {
                        return Err("FFmpeg H.264 picture exceeds packet limit".into());
                    }
                    return Ok(AccessUnit { data, keyframe });
                }
                _ => return Err("unexpected FFmpeg H.264 packet type".into()),
            }
        }
        Err("FFmpeg FLV stream did not contain a picture".into())
    }
}

pub(super) fn startup() -> Vec<u8> {
    HEADER.to_vec()
}

pub(super) fn configuration(config: &Configuration, timestamp: u32) -> Vec<u8> {
    // AVCDecoderConfigurationRecord carries the codec initialization omitted
    // from the FLV frame payload. The Annex B wire IDR carries both sets.
    let mut body = vec![1, config.sps[1], config.sps[2], config.sps[3], 0xff, 0xe1];
    put_nalu(&mut body, &config.sps, 2);
    body.push(1);
    put_nalu(&mut body, &config.pps, 2);
    if extended_profile(config.sps[1]) {
        let chroma = if config.sps[1] == 244 { 3 } else { 1 };
        body.extend_from_slice(&[0xfc | chroma, 0xf8, 0xf8, 0]);
    }
    tag_header(body.len(), timestamp, 0x17, 0)
        .into_iter()
        .chain(body.iter().copied())
        .chain(previous_tag_size(body.len()))
        .collect()
}

pub(super) fn picture(data: &[u8], keyframe: bool, timestamp: u32) -> Result<Vec<u8>, String> {
    let mut bytes = vec![0; TAG_HEADER + AVC_HEADER];
    for nalu in annex_b(data)? {
        let nalu = nalu?;
        if !matches!(nalu[0] & 31, 7 | 8) {
            if bytes.len() + 4 + nalu.len() > TAG_HEADER + AVC_HEADER + MAX_PACKET {
                return Err("H.264 picture exceeds FFmpeg packet limit".into());
            }
            put_nalu(&mut bytes, nalu, 4);
        }
    }
    let len = bytes.len() - TAG_HEADER - AVC_HEADER;
    let frame_type = if keyframe { 0x17 } else { 0x27 };
    bytes[..TAG_HEADER + AVC_HEADER].copy_from_slice(&tag_header(len, timestamp, frame_type, 1));
    bytes.extend_from_slice(&previous_tag_size(len));
    Ok(bytes)
}

fn tag_header(
    len: usize,
    timestamp: u32,
    frame_type: u8,
    packet_type: u8,
) -> [u8; TAG_HEADER + AVC_HEADER] {
    let mut header = [0; TAG_HEADER + AVC_HEADER];
    header[0] = VIDEO_TAG;
    header[1..4].copy_from_slice(&((len + AVC_HEADER) as u32).to_be_bytes()[1..]);
    let millis = timestamp.to_be_bytes();
    header[4..7].copy_from_slice(&millis[1..]);
    header[7] = millis[0];
    header[TAG_HEADER] = frame_type;
    header[TAG_HEADER + 1] = packet_type;
    header
}

fn previous_tag_size(len: usize) -> [u8; 4] {
    ((TAG_HEADER + AVC_HEADER + len) as u32).to_be_bytes()
}

fn read_configuration(data: &[u8]) -> Result<Configuration, String> {
    if data.len() < 7 || data[0] != 1 || data[4] != 0xff || data[5] != 0xe1 {
        return Err("unsupported FFmpeg H.264 configuration".into());
    }
    let mut data = &data[6..];
    let sps = read_nalu(&mut data, 2)?;
    if sps[0] & 31 != 7 || sps.len() < 4 || sps.len() > 512 || data.first() != Some(&1) {
        return Err("invalid FFmpeg H.264 sequence parameters".into());
    }
    data = &data[1..];
    let pps = read_nalu(&mut data, 2)?;
    if pps[0] & 31 != 8 || pps.len() > 512 {
        return Err("invalid FFmpeg H.264 picture parameters".into());
    }
    Ok(Configuration {
        sps: sps.to_vec(),
        pps: pps.to_vec(),
    })
}

fn read_nalu<'a>(data: &mut &'a [u8], prefix: usize) -> Result<&'a [u8], String> {
    let (length, rest) = data
        .split_at_checked(prefix)
        .ok_or("truncated FFmpeg NAL length")?;
    let len = length
        .iter()
        .fold(0usize, |value, byte| (value << 8) | usize::from(*byte));
    let (nalu, tail) = rest.split_at_checked(len).ok_or("truncated FFmpeg NAL")?;
    if nalu.is_empty() {
        return Err("empty FFmpeg NAL".into());
    }
    *data = tail;
    Ok(nalu)
}

fn put_nalu(out: &mut Vec<u8>, nalu: &[u8], prefix: usize) {
    out.extend_from_slice(&(nalu.len() as u32).to_be_bytes()[4 - prefix..]);
    out.extend_from_slice(nalu);
}

fn read_u24(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([0, bytes[0], bytes[1], bytes[2]])
}

fn read(source: &mut impl Read, bytes: &mut [u8]) -> Result<(), String> {
    source
        .read_exact(bytes)
        .map_err(|err| format!("reading FFmpeg FLV output: {err}"))
}
