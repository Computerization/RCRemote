use super::{describe, desktop, ShareFormat, X11Share, EPOCH};
use crate::linux_video::Encoder;
use rcremote::codec::{self, FrameBegin, FrameMode};
use rcremote::net::ConnWriter;
use rcremote::proto::{
    Frame, MsgType, Reader, VIDEO_CODEC_DESKTOP as DESKTOP, VIDEO_CODEC_H264 as H264,
    VIDEO_CODEC_HEVC as HEVC, VIDEO_CODEC_LOSSLESS as LOSSLESS, VIDEO_CODEC_RAW as RAW,
};
use rcremote::rate::{BITRATE_MAX_KBPS, BITRATE_MIN_KBPS};
use rcremote::{quic, util};
use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

// The native Linux encoder requires a positive target even in automatic mode.
const DEFAULT_KBPS: u32 = 20_000;
const FRAME_BUDGET: Duration = Duration::from_millis(750);

// Keep reading disconnects during local approval. Only the capture thread
// responds to video requests, and only after approval.
#[derive(Default)]
pub(super) struct Pending {
    codec: Option<(u8, u32)>,
    fps: Option<u32>,
    kbps: Option<u32>,
    key: bool,
}

impl Pending {
    pub(super) fn receive(&mut self, frame: &Frame) {
        match MsgType::from_u16(frame.msg_type) {
            Some(MsgType::VideoCodec) => {
                if let &[mode @ (DESKTOP | H264 | HEVC | LOSSLESS | RAW)] = frame.payload.as_slice()
                {
                    self.codec = Some((mode, frame.seq));
                }
            }
            Some(MsgType::RequestKeyFrame) => self.key = true,
            Some(MsgType::SetQuality) => {
                let mut reader = Reader::new(&frame.payload);
                if let (Ok(_quality), Ok(fps)) = (reader.u32(), reader.u32()) {
                    self.fps = Some(fps);
                    if let Ok(kbps) = reader.u32() {
                        self.kbps = Some(if kbps == 0 {
                            DEFAULT_KBPS
                        } else {
                            kbps.clamp(BITRATE_MIN_KBPS, BITRATE_MAX_KBPS)
                        });
                    }
                }
            }
            _ => {}
        }
    }
}

struct Capabilities {
    direct: bool,
    h264: bool,
    hevc: bool,
}

impl Capabilities {
    fn supports(&self, mode: u8) -> bool {
        match mode {
            DESKTOP | LOSSLESS => true,
            RAW => self.direct,
            H264 => self.h264,
            HEVC => self.hevc,
            _ => false,
        }
    }
}

fn announce(writer: &Mutex<ConnWriter>, seq: u32, mode: u8) -> Result<(), String> {
    writer
        .lock()
        .unwrap()
        .send(&Frame::new(MsgType::VideoCodec, seq, vec![mode]))
        .map_err(describe)
}

fn encoded(
    format: ShareFormat,
    frame_id: u32,
    hevc: bool,
    packet: Vec<u8>,
    key: bool,
) -> desktop::Update<'static> {
    let mode = match (hevc, key) {
        (false, true) => FrameMode::H264Key,
        (false, false) => FrameMode::H264Delta,
        (true, true) => FrameMode::HevcKey,
        (true, false) => FrameMode::HevcDelta,
    };
    desktop::Update {
        begin: FrameBegin {
            frame_id,
            width: format.width,
            height: format.height,
            stride: u32::from(format.width) * 4,
            fmt: codec::FMT_BGRA,
            chunks: 0,
            comp: 0,
            crc: util::crc32(&packet),
            monitor: 0,
            ts_ms: util::now_ms(),
            mode: mode as u8,
            tile: 0,
            tile_count: 0,
        },
        tiles: Vec::new(),
        payload: Cow::Owned(packet),
    }
}

pub(super) fn stream(
    capture: &mut X11Share,
    format: ShareFormat,
    direct: bool,
    video: &quic::video::Sender,
    writer: &Mutex<ConnWriter>,
    cancelled: &AtomicBool,
    pending: &Mutex<Pending>,
) -> Result<(), String> {
    let caps = Capabilities {
        direct,
        h264: Encoder::available(false),
        hevc: Encoder::available(true),
    };
    for mode in [LOSSLESS, RAW, H264, HEVC] {
        if !capture.is_active() || cancelled.load(Ordering::Acquire) {
            return Ok(());
        }
        if caps.supports(mode) {
            announce(writer, 0, mode)?;
        }
    }

    let ShareFormat {
        width,
        height,
        mut fps,
    } = format;
    let pixels = usize::from(width) * usize::from(height);
    let mut rgb = vec![0; pixels * 3];
    let mut bgra = Vec::new();
    let mut previous = Vec::new();
    let mut frame_id = 1u32;
    let mut mode = DESKTOP;
    let mut kbps = DEFAULT_KBPS;
    let mut encoder = None;
    let mut stalled = None;
    let mut key = true;
    let mut next = Instant::now();
    let mut last_sent = Instant::now();
    while !cancelled.load(Ordering::Acquire) && capture.read_frame(&mut rgb).map_err(describe)? {
        let request = std::mem::take(&mut *pending.lock().unwrap());
        let old = (mode, fps, kbps);
        if let Some((requested, seq)) = request.codec {
            mode = if caps.supports(requested) {
                requested
            } else {
                announce(writer, seq, DESKTOP)?;
                DESKTOP
            };
        }
        fps = request.fps.unwrap_or(fps).clamp(1, format.fps);
        kbps = request.kbps.unwrap_or(kbps);
        let compressed_video = matches!(mode, H264 | HEVC);
        // The encoder has constructor-only rate controls. Reopen on effective
        // changes (including a return to automatic bitrate), never per packet.
        if old.0 != mode || (compressed_video && old != (mode, fps, kbps)) {
            encoder = None;
            stalled = None;
            previous.clear();
            key = true;
        }
        key |= request.key | video.needs_keyframe();
        let now = Instant::now();
        let interval = Duration::from_secs(1) / fps;
        if !key && old.1 == fps && now + interval / 8 < next {
            continue;
        }
        next = if key || old.1 != fps || now >= next + interval {
            now + interval
        } else {
            next + interval
        };
        let update = if compressed_video {
            let hevc = mode == HEVC;
            if encoder.is_none() {
                encoder = Encoder::new(hevc, width.into(), height.into(), fps, kbps);
            }
            let result = encoder
                .as_mut()
                .ok_or_else(|| "encoder unavailable".to_string())
                .and_then(|enc| enc.encode(&rgb, key));
            match result {
                Ok(Some((packet, idr))) if !packet.is_empty() && (!key || idr) => {
                    stalled = None;
                    encoded(format, frame_id, hevc, packet, idr)
                }
                // A pipelined encoder can return no output or a queued delta
                // before the requested IDR. Never send it as a new baseline.
                Ok(_) if stalled.get_or_insert(now).elapsed() < Duration::from_secs(5) => continue,
                _ => {
                    encoder = None;
                    mode = DESKTOP;
                    key = true;
                    announce(writer, 0, DESKTOP)?;
                    continue;
                }
            }
        } else {
            bgra.resize(pixels * 4, 0);
            for (dst, src) in bgra.chunks_exact_mut(4).zip(rgb.chunks_exact(3)) {
                dst.copy_from_slice(&[src[2], src[1], src[0], 255]);
            }
            let Some(update) = desktop::encode(
                &bgra,
                &previous,
                width,
                height,
                frame_id,
                key || last_sent.elapsed() >= Duration::from_secs(2),
                mode == RAW,
                mode == LOSSLESS,
            ) else {
                continue;
            };
            update
        };
        if !capture.is_active() || cancelled.load(Ordering::Acquire) {
            break;
        }
        if pending
            .lock()
            .unwrap()
            .codec
            .is_some_and(|(requested, _)| requested != mode)
        {
            key = true;
            continue;
        }
        let result = match update.payload {
            Cow::Owned(bytes) => video.send_owned(
                EPOCH,
                &update.begin,
                &update.tiles,
                bytes,
                FRAME_BUDGET,
                false,
            ),
            Cow::Borrowed(bytes) => video.send(
                EPOCH,
                &update.begin,
                &update.tiles,
                bytes,
                FRAME_BUDGET,
                false,
            ),
        };
        frame_id = frame_id.wrapping_add(1);
        match result {
            Ok(report) if report.delivered => {
                key = false;
                last_sent = Instant::now();
                if !compressed_video {
                    std::mem::swap(&mut previous, &mut bgra);
                }
            }
            Ok(_) => {
                key = true;
                if mode == RAW {
                    mode = DESKTOP;
                    announce(writer, 0, DESKTOP)?;
                }
            }
            Err(_) if cancelled.load(Ordering::Acquire) => break,
            Err(error) => return Err(describe(error)),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcremote::proto::Writer;

    #[test]
    fn raw_requires_direct_and_video_probes_are_independent() {
        let mut caps = Capabilities {
            direct: false,
            h264: false,
            hevc: true,
        };
        assert!(!caps.supports(RAW));
        assert!(!caps.supports(H264));
        assert!(caps.supports(HEVC));
        assert!(caps.supports(LOSSLESS));
        assert!(caps.supports(DESKTOP));
        caps.direct = true;
        assert!(caps.supports(RAW));
    }

    #[test]
    fn coalesced_controls_preserve_key_requests_and_reset_bitrate() {
        let mut pending = Pending::default();
        pending.receive(&Frame::new(MsgType::RequestKeyFrame, 1, vec![]));
        pending.receive(&Frame::new(MsgType::VideoCodec, 2, vec![H264]));
        pending.receive(&Frame::new(MsgType::VideoCodec, 3, vec![HEVC]));
        pending.receive(&Frame::new(MsgType::VideoCodec, 4, vec![RAW, 0]));
        pending.receive(&Frame::new(MsgType::MouseMove, 5, vec![0; 8]));
        assert_eq!(pending.codec, Some((HEVC, 3)));
        assert!(pending.key);
        for (kbps, expected) in [
            (8500, 8500),
            (u32::MAX, BITRATE_MAX_KBPS),
            (0, DEFAULT_KBPS),
        ] {
            let mut payload = Writer::new();
            payload.u32(90).u32(8).u32(kbps).u8(1);
            pending.receive(&Frame::new(MsgType::SetQuality, 6, payload.finish()));
            assert_eq!(pending.kbps, Some(expected));
            assert_eq!(pending.fps, Some(8));
        }
    }

    #[test]
    fn annex_b_packet_is_preserved_with_matching_frame_mode() {
        let format = ShareFormat::parse("320x180@8").unwrap();
        for hevc in [false, true] {
            for key in [false, true] {
                let bytes = vec![0, 0, 0, 1, 0x65, 0x22];
                let update = encoded(format, 42, hevc, bytes.clone(), key);
                assert_eq!(update.payload.as_ref(), bytes.as_slice());
                assert_eq!(update.begin.crc, util::crc32(&bytes));
                assert_eq!(update.begin.frame_id, 42);
                assert!(update.begin.is_video());
                assert_eq!(update.begin.is_hevc(), hevc);
                assert_eq!(update.begin.is_keyframe(), key);
            }
        }
    }
}
