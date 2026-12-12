use super::{describe, desktop, ShareFormat, X11Share, EPOCH};
use crate::full_chroma_session::{is_full_chroma, IdrGate, IdrStatus};
use crate::linux_video::Encoder;
use rcremote::codec::{self, FrameBegin, FrameMode};
use rcremote::net::ConnWriter;
use rcremote::proto::{
    Frame, MsgType, Reader, Writer, VIDEO_CODEC_AV1 as AV1, VIDEO_CODEC_DESKTOP as DESKTOP,
    VIDEO_CODEC_EPOCH, VIDEO_CODEC_H264 as H264, VIDEO_CODEC_HEVC as HEVC,
    VIDEO_CODEC_LOSSLESS as LOSSLESS, VIDEO_CODEC_RAW as RAW, VIDEO_DECODER_CAPABILITIES,
    VIDEO_DECODER_MASK, VIDEO_CODEC_H264_444 as H264444, VIDEO_CODEC_AVC444 as AVC444,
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
    decoder_mask: Option<u8>,
    fps: Option<u32>,
    kbps: Option<u32>,
    key: bool,
}

impl Pending {
    pub(super) fn receive(&mut self, frame: &Frame) {
        match MsgType::from_u16(frame.msg_type) {
            Some(MsgType::VideoCodec) => {
                if let &[VIDEO_DECODER_CAPABILITIES, mask] = frame.payload.as_slice() {
                    self.decoder_mask = Some(mask & VIDEO_DECODER_MASK);
                } else if let &[mode @ (DESKTOP | H264 | HEVC | AV1 | LOSSLESS | RAW | H264444 | AVC444)] =
                    frame.payload.as_slice()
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
    av1: bool,
    full_chroma: u8,
}

impl Capabilities {
    fn accepts(&self, mode: u8, decoder_mask: u8) -> bool {
        self.supports(mode) && (!matches!(mode, AV1 | H264444 | AVC444) || decoder_mask & (1 << mode) != 0)
    }

    fn supports(&self, mode: u8) -> bool {
        match mode {
            DESKTOP | LOSSLESS => true,
            RAW => self.direct,
            H264 => self.h264,
            HEVC => self.hevc,
            AV1 => self.av1,
            H264444 | AVC444 => self.full_chroma & (1 << mode) != 0,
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

fn publish_epoch(
    writer: &Mutex<ConnWriter>,
    format: ShareFormat,
    epoch: u32,
    mode: u8,
    request: u32,
) -> Result<(), String> {
    let mut screen = Writer::new();
    screen
        .u16(format.width)
        .u16(format.height)
        .u8(codec::FMT_RGB565)
        .u16(0)
        .u8(1)
        .str("X11 desktop")
        .i32(0)
        .i32(0)
        .i32(format.width.into())
        .i32(format.height.into())
        .u8(1)
        .i32(0)
        .i32(0);
    let mut writer = writer.lock().unwrap();
    if request != 0 {
        let mut payload = vec![VIDEO_CODEC_EPOCH, mode];
        payload.extend_from_slice(&epoch.to_le_bytes());
        writer
            .send(&Frame::new(MsgType::VideoCodec, request, payload))
            .map_err(describe)?;
    }
    writer
        .send(&Frame::new(MsgType::ScreenInfo, epoch, screen.finish()))
        .map_err(describe)
}

fn encoded(
    format: ShareFormat,
    frame_id: u32,
    codec: u8,
    packet: Vec<u8>,
    key: bool,
) -> desktop::Update<'static> {
    let mode = match (codec, key) {
        (H264, true) => FrameMode::H264Key,
        (H264, false) => FrameMode::H264Delta,
        (HEVC, true) => FrameMode::HevcKey,
        (HEVC, false) => FrameMode::HevcDelta,
        (AV1, true) => FrameMode::Av1Key,
        (AV1, false) => FrameMode::Av1Delta,
        _ => unreachable!("encoded called with a desktop codec"),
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
    crate::full_chroma::wait_detection(std::time::Duration::from_secs(5));
    let caps = Capabilities {
        direct,
        h264: Encoder::available(false),
        hevc: Encoder::available(true),
        av1: Encoder::av1_available(),
        full_chroma: [H264444, AVC444].into_iter().filter(|&codec| crate::full_chroma::encode_available(codec))
            .fold(0, |mask, codec| mask | (1 << codec)),
    };
    writer
        .lock()
        .unwrap()
        .send(&Frame::new(
            MsgType::VideoCodec,
            0,
            vec![VIDEO_CODEC_EPOCH, 0],
        ))
        .map_err(describe)?;
    for mode in [LOSSLESS, RAW, H264, HEVC, AV1, H264444, AVC444] {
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
    let mut epoch = EPOCH;
    let mut codec_request = 0;
    let mut decoder_mask = 0;
    let mut epoch_pending = false;
    let mut kbps = DEFAULT_KBPS;
    let mut encoder = None;
    let mut full_chroma = crate::full_chroma_session::Encoder::default();
    let mut idr_gate = IdrGate::default();
    let mut stalled = None;
    let mut key = true;
    let mut next = Instant::now();
    let mut last_sent = Instant::now();
    while !cancelled.load(Ordering::Acquire) && capture.read_frame(&mut rgb).map_err(describe)? {
        let request = std::mem::take(&mut *pending.lock().unwrap());
        let old = (mode, fps, kbps);
        if let Some(mask) = request.decoder_mask {
            decoder_mask = mask;
        }
        if let Some((requested, seq)) = request.codec {
            codec_request = seq;
            // Every selection invalidates the preceding baseline, even when
            // coalescing A -> B -> A leaves the final codec unchanged.
            epoch_pending = true;
            mode = if caps.accepts(requested, decoder_mask) {
                requested
            } else {
                announce(writer, seq, DESKTOP)?;
                DESKTOP
            };
        }
        fps = request.fps.unwrap_or(fps).clamp(1, format.fps);
        kbps = request.kbps.unwrap_or(kbps);
        let compressed_video = matches!(mode, H264 | HEVC | AV1 | H264444 | AVC444);
        let full_chroma_mode = is_full_chroma(mode);
        let transport_failed = !full_chroma_mode && video.needs_keyframe();
        // The encoder has constructor-only rate controls. Reopen on effective
        // changes (including a return to automatic bitrate), never per packet.
        epoch_pending |= old.0 != mode
            || (compressed_video && old != (mode, fps, kbps))
            || (!full_chroma_mode && (request.key || (!key && transport_failed)));
        if epoch_pending {
            idr_gate = IdrGate::default();
            full_chroma = crate::full_chroma_session::Encoder::default();
            epoch = epoch.wrapping_add(1).max(1);
            publish_epoch(writer, format, epoch, mode, codec_request)?;
            epoch_pending = false;
            encoder = None;
            stalled = None;
            previous.clear();
            key = true;
        }
        // Full-chroma loss recovery stays in the current epoch. A new IDR
        // supersedes the old prediction chain without another ScreenInfo.
        let idr_status = if full_chroma_mode {
            idr_gate.poll(video, epoch, Instant::now())
        } else {
            IdrStatus::Ready
        };
        key |= request.key || transport_failed || idr_status == IdrStatus::Recover;
        if idr_status == IdrStatus::Wait && !key {
            continue;
        }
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
        let update = if full_chroma_mode {
            bgra.resize(pixels * 4, 0);
            for (dst, src) in bgra.chunks_exact_mut(4).zip(rgb.chunks_exact(3)) {
                dst.copy_from_slice(&[src[2], src[1], src[0], 255]);
            }
            match full_chroma.encode(mode, [width.into(), height.into()], fps, kbps, &bgra, key, frame_id, 0) {
                Ok(encoded) => desktop::Update { begin: encoded.begin, tiles: Vec::new(), payload: Cow::Owned(encoded.bytes) },
                Err(error) => {
                    rcremote::warn2!("[x11-host] full_chroma_encode_failed: {error}");
                    full_chroma = crate::full_chroma_session::Encoder::default();
                    mode = DESKTOP; key = true; epoch_pending = true;
                    announce(writer, codec_request, DESKTOP)?;
                    continue;
                }
            }
        } else if compressed_video {
            if encoder.is_none() {
                encoder = Encoder::with_video_codec(width.into(), height.into(), fps, kbps, mode);
            }
            let result = encoder
                .as_mut()
                .ok_or_else(|| "encoder unavailable".to_string())
                .and_then(|enc| enc.encode(&rgb, key));
            match result {
                Ok(Some((packet, idr))) if !packet.is_empty() && (!key || idr) => {
                    stalled = None;
                    encoded(format, frame_id, mode, packet, idr)
                }
                // A pipelined encoder can return no output or a queued delta
                // before the requested IDR. Never send it as a new baseline.
                Ok(_) if stalled.get_or_insert(now).elapsed() < Duration::from_secs(5) => continue,
                _ => {
                    encoder = None;
                    mode = DESKTOP;
                    key = true;
                    epoch_pending = true;
                    announce(writer, codec_request, DESKTOP)?;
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
        if pending.lock().unwrap().codec.is_some() {
            key = true;
            continue;
        }
        let send_started = Instant::now();
        let result = match update.payload {
            Cow::Owned(bytes) => video.send_owned(
                epoch,
                &update.begin,
                &update.tiles,
                bytes,
                FRAME_BUDGET,
                false,
            ),
            Cow::Borrowed(bytes) => video.send(
                epoch,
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
                if full_chroma_mode {
                    if update.begin.is_keyframe() {
                        idr_gate.sent_idr(
                            epoch, update.begin.frame_id, send_started + FRAME_BUDGET, key,
                        );
                    } else {
                        idr_gate.sent_delta(Instant::now());
                    }
                }
                key = false;
                last_sent = Instant::now();
                if !compressed_video {
                    std::mem::swap(&mut previous, &mut bgra);
                }
            }
            Ok(_) => {
                key = true;
                epoch_pending = !full_chroma_mode;
                if mode == RAW {
                    mode = DESKTOP;
                    announce(writer, codec_request, DESKTOP)?;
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
            av1: false,
            full_chroma: 0,
        };
        assert!(!caps.supports(RAW));
        assert!(!caps.supports(H264));
        assert!(caps.supports(HEVC));
        assert!(!caps.supports(AV1));
        assert!(caps.supports(LOSSLESS));
        assert!(caps.supports(DESKTOP));
        caps.direct = true;
        assert!(caps.supports(RAW));
        caps.av1 = true;
        assert!(caps.supports(AV1));
        assert!(caps.accepts(HEVC, 0));
        assert!(!caps.accepts(AV1, 0));
        assert!(caps.accepts(AV1, 1 << AV1));
    }

    #[test]
    fn decoder_caps_and_coalesced_aba_preserve_latest_selection() {
        let mut pending = Pending::default();
        pending.receive(&Frame::new(MsgType::VideoCodec, 1, vec![H264]));
        pending.receive(&Frame::new(MsgType::VideoCodec, 2, vec![HEVC]));
        pending.receive(&Frame::new(MsgType::VideoCodec, 3, vec![H264]));
        pending.receive(&Frame::new(
            MsgType::VideoCodec,
            0,
            vec![VIDEO_DECODER_CAPABILITIES, 0xff],
        ));
        assert_eq!(pending.codec, Some((H264, 3)));
        assert_eq!(pending.decoder_mask, Some(VIDEO_DECODER_MASK));
        pending.receive(&Frame::new(
            MsgType::VideoCodec,
            4,
            vec![VIDEO_DECODER_CAPABILITIES, 0, 0],
        ));
        assert_eq!(pending.codec, Some((H264, 3)));
        assert_eq!(pending.decoder_mask, Some(VIDEO_DECODER_MASK));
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
    fn encoded_packet_is_preserved_with_matching_frame_mode() {
        let format = ShareFormat::parse("320x180@8").unwrap();
        for mode in [H264, HEVC, AV1] {
            for key in [false, true] {
                let bytes = if mode == AV1 {
                    vec![0x12, 0, 0x32, 1, 0x22]
                } else {
                    vec![0, 0, 0, 1, 0x65, 0x22]
                };
                let update = encoded(format, 42, mode, bytes.clone(), key);
                assert_eq!(update.payload.as_ref(), bytes.as_slice());
                assert_eq!(update.begin.crc, util::crc32(&bytes));
                assert_eq!(update.begin.frame_id, 42);
                assert!(update.begin.is_video());
                assert_eq!(update.begin.is_hevc(), mode == HEVC);
                assert_eq!(update.begin.is_av1(), mode == AV1);
                assert_eq!(update.begin.is_keyframe(), key);
            }
        }
    }
}
