//! Decode either desktop updates or independently negotiated H.264, HEVC, or AV1 access units.

use rcremote::{assembler::FrameAssembler, codec, quic::video::Packet};
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
use rcremote::proto::{VIDEO_CODEC_AV1, VIDEO_CODEC_H264, VIDEO_CODEC_HEVC};
use std::{sync::Arc, time::Instant};
mod full_chroma;

#[cfg(windows)]
mod gpu;

#[cfg(target_os = "macos")]
mod vt;
#[cfg(target_os = "macos")]
use vt as platform;
#[cfg(target_os = "linux")]
#[path = "video_decode/linux.rs"]
mod platform;

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn h264_decode_available() -> bool {
    platform::available(platform::Codec::H264)
}

#[cfg(windows)]
pub(super) fn h264_decode_available() -> bool {
    H264Decoder::new(0, [1280, 720], false, VIDEO_CODEC_H264).is_some()
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn hevc_decode_available() -> bool {
    platform::available(platform::Codec::Hevc)
}

#[cfg(windows)]
pub(super) fn hevc_decode_available() -> bool {
    crate::hardware_video::available() && unsafe { gpu::rcr_mf_hevc_decode_available() > 0 }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn av1_decode_available() -> bool {
    platform::available(platform::Codec::Av1)
}

#[cfg(windows)]
static AV1_READBACK_REQUIRED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(windows)]
pub(super) fn av1_decode_available() -> bool {
    use crate::telemetry::codec::{diagnostic, probe};
    use rcremote::hub::{CodecResult, CodecStage, DiagnosticCodec};

    let mut native = gpu::MfDecoderProbe::default();
    let start = Instant::now();
    if !crate::hardware_video::available() {
        probe(diagnostic(DiagnosticCodec::Av1, CodecStage::DecoderInit, CodecResult::Unavailable, start.elapsed()));
        return false;
    }
    let status = unsafe { gpu::rcr_mf_av1_decode_available(&mut native, false) };
    if status == 2 {
        AV1_READBACK_REQUIRED.store(true, std::sync::atomic::Ordering::Relaxed);
        rcremote::warn2!("av1_gpu_presentation_probe_recovered output=staged_hardware_decode");
    }
    let stage = if native.stage == 0 { CodecStage::DecoderInit } else { CodecStage::DecoderFrame };
    let result = match status {
        1 | 2 => CodecResult::Passed,
        -1 => CodecResult::Timeout,
        _ => CodecResult::Failed,
    };
    let mut report = diagnostic(DiagnosticCodec::Av1, stage, result, start.elapsed());
    report.native_error = (native.native_error != 0).then_some(native.native_error);
    report.gpu_vendor = u16::try_from(native.gpu_vendor).ok().filter(|id| *id != 0);
    report.gpu_device = u16::try_from(native.gpu_device).ok().filter(|_| report.gpu_vendor.is_some());
    probe(report);
    status > 0
}

#[cfg(windows)]
use std::{
    ffi::c_void,
    ptr::{self, NonNull},
    time::Duration,
};

#[cfg(windows)]
const FRAME_TICK: i64 = 166_667;

#[cfg(windows)]
const READBACK_BUDGET: Duration = Duration::from_millis(250);

// A texture fence timeout can recur on every reconnect to this adapter.
// Only change output for new H.264 decoders, never disturb a live decoder.
#[cfg(windows)]
static LAST_H264_TEXTURE_TIMEOUT: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);

#[cfg(windows)]
fn prefer_readback(last: Option<Instant>, now: Instant) -> bool {
    last.is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(600))
}

#[cfg(all(windows, test))]
#[test]
fn texture_timeout_cooldown_expires() {
    let at = Instant::now();
    assert!(!prefer_readback(None, at));
    assert!(prefer_readback(Some(at), at + Duration::from_secs(599)));
    assert!(!prefer_readback(Some(at), at + Duration::from_secs(600)));
}
#[cfg(windows)]
const READBACK_MAX_BACKOFF: Duration = Duration::from_millis(8);
#[cfg(windows)]
const STAGED_READBACK_BUDGET: Duration = Duration::from_millis(800);

#[cfg(windows)]
extern "C" {
    fn rcr_mf_decoder_new(width: u32, height: u32) -> *mut c_void;
    fn rcr_mf_decoder_flush(decoder: *mut c_void) -> i32;
    fn rcr_mf_decoder_free(decoder: *mut c_void);
    fn rcr_mf_decoder_has_readback(decoder: *mut c_void) -> i32;
    fn rcr_mf_decoder_push_timed(
        decoder: *mut c_void,
        annex_b: *const u8,
        bytes: usize,
        input_pts: i64,
        bgra: *mut u8,
        bgra_len: usize,
        wait_ms: u32,
        output_pts: *mut i64,
    ) -> i32;
}

pub(super) enum Decoded {
    Frame(FramePixels),
    Buffered,
    NeedsKeyframe,
    HardwareNeedsKeyframe,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) use platform::GpuFrame as PlatformGpuFrame;

pub(super) enum FramePixels {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Surface(Arc<PlatformGpuFrame>),
    Cpu(Arc<Vec<u8>>),
    #[cfg(windows)]
    Gpu(windows::Win32::Graphics::Direct3D11::ID3D11Texture2D),
}

pub(super) enum DecodeError {
    BadFrame(String),
    HardwareUnavailable,
}

#[cfg(windows)]
struct H264Decoder {
    video_session: u32,
    epoch: u32,
    size: [u32; 2],
    handle: NonNull<c_void>,
    codec: u8,
    gpu: bool,
    pixels: Vec<u8>,
    input: Option<(u32, i64)>,
    readback: Option<ReadbackWake>,
    recovery: Option<KeyframeRecovery>,
    produced_frame: bool,
    texture_timed_out: bool,
}

#[cfg(windows)]
struct ReadbackWake {
    at: Instant,
    expires: Instant,
    backoff: Duration,
}

#[cfg(windows)]
impl ReadbackWake {
    fn new(now: Instant, budget: Duration) -> Self {
        Self {
            at: now,
            expires: now + budget,
            backoff: Duration::from_millis(1),
        }
    }
}

#[cfg(windows)]
enum KeyframeRecovery {
    Flush,
    FreshDecoder,
}

#[cfg(windows)]
impl H264Decoder {
    fn new(epoch: u32, size: [u32; 2], gpu: bool, codec: u8) -> Option<Self> {
        let handle = NonNull::new(unsafe {
            match (codec, gpu) {
                (VIDEO_CODEC_AV1, true) => gpu::rcr_mf_decoder_new_av1_gpu(size[0], size[1], ptr::null_mut()),
                (VIDEO_CODEC_HEVC, true) => gpu::rcr_mf_decoder_new_hevc_gpu(size[0], size[1], ptr::null_mut()),
                (VIDEO_CODEC_AV1, false) => gpu::rcr_mf_decoder_new_av1_readback(size[0], size[1]),
                (VIDEO_CODEC_HEVC, false) => gpu::rcr_mf_decoder_new_hevc_readback(size[0], size[1]),
                (VIDEO_CODEC_H264, true) => gpu::rcr_mf_decoder_new_gpu(size[0], size[1], ptr::null_mut()),
                (VIDEO_CODEC_H264, false) => rcr_mf_decoder_new(size[0], size[1]),
                _ => return None,
            }
        })?;
        Some(Self {
            video_session: 0,
            epoch,
            size,
            handle,
            codec,
            gpu,
            pixels: Vec::new(),
            input: None,
            readback: None,
            recovery: None,
            produced_frame: false,
            texture_timed_out: false,
        })
    }

    fn flush(&mut self) -> bool {
        self.input = None;
        self.readback = None;
        unsafe { rcr_mf_decoder_flush(self.handle.as_ptr()) != 0 }
    }

    fn push(&mut self, frame_id: u32, data: &[u8]) -> Result<(Decoded, Option<u32>), DecodeError> {
        let input_pts = self.input.map_or(0, |(prev, pts)| {
            pts + i64::from(frame_id.wrapping_sub(prev)) * FRAME_TICK
        });
        self.input = Some((frame_id, input_pts));
        self.read(Some(data))
    }

    fn read(&mut self, input: Option<&[u8]>) -> Result<(Decoded, Option<u32>), DecodeError> {
        let Some((frame_id, input_pts)) = self.input else {
            self.readback = None;
            return Ok((Decoded::Buffered, None));
        };
        if self.gpu {
            return match gpu::push(self.handle, input, input_pts) {
                Ok(None) => {
                    if unsafe { rcr_mf_decoder_has_readback(self.handle.as_ptr()) != 0 } {
                        self.defer_readback(input.is_none());
                    } else {
                        self.readback = None;
                    }
                    Ok((Decoded::Buffered, None))
                }
                Ok(Some((texture, pts))) if (0..=input_pts).contains(&pts) && pts % FRAME_TICK == 0 => {
                    self.schedule_remaining_readback();
                    let lag = ((input_pts - pts) / FRAME_TICK) as u32;
                    Ok((Decoded::Frame(FramePixels::Gpu(texture)), Some(frame_id.wrapping_sub(lag))))
                }
                Err(status) => {
                    self.texture_timed_out = status == gpu::TEXTURE_WAIT_TIMEOUT;
                    if self.texture_timed_out && self.codec == VIDEO_CODEC_H264 {
                        *LAST_H264_TEXTURE_TIMEOUT.lock().unwrap() = Some(Instant::now());
                    }
                    rcremote::warn2!("video_gpu_decode_failed video_session=0x{:08x} codec={} epoch={} frame_id={frame_id} hresult={:#010x}",
                        self.video_session, self.codec, self.epoch, status as u32);
                    Err(DecodeError::HardwareUnavailable)
                }
                Ok(Some((_, pts))) => {
                    rcremote::warn2!("gpu_decode_invalid_pts codec={} input={input_pts} output={pts}", self.codec);
                    Err(DecodeError::HardwareUnavailable)
                }
            };
        }
        let bytes = (self.size[0] * self.size[1] * 4) as usize;
        // Keep the allocation when the transform or the readback has no output.
        self.pixels
            .try_reserve_exact(bytes)
            .map_err(|_| DecodeError::HardwareUnavailable)?;
        let mut output_pts = -1;
        let (data, len) = input.map_or((ptr::null(), 0), |data| (data.as_ptr(), data.len()));
        // Native retains neither pointer. The allocation covers the exact
        // writable span, and a null input only checks already staged output.
        let status = unsafe {
            rcr_mf_decoder_push_timed(
                self.handle.as_ptr(),
                data,
                len,
                input_pts,
                self.pixels.as_mut_ptr(),
                bytes,
                0,
                &mut output_pts,
            )
        };
        match status {
            0 => {
                self.readback = None;
                Ok((Decoded::Buffered, None))
            }
            3 => {
                self.defer_readback(input.is_none());
                Ok((Decoded::Buffered, None))
            }
            1 if (0..=input_pts).contains(&output_pts) && output_pts % FRAME_TICK == 0 => {
                self.schedule_remaining_readback();
                let lag = ((input_pts - output_pts) / FRAME_TICK) as u32;
                let decoded_id = frame_id.wrapping_sub(lag);
                // Only a successful native readback initializes every byte.
                unsafe { self.pixels.set_len(bytes) };
                let pixels = std::mem::take(&mut self.pixels);
                Ok((Decoded::Frame(FramePixels::Cpu(Arc::new(pixels))), Some(decoded_id)))
            }
            2 => {
                self.readback = None;
                self.recovery = Some(KeyframeRecovery::FreshDecoder);
                Ok((Decoded::HardwareNeedsKeyframe, None))
            }
            _ => {
                rcremote::warn2!("video_readback_failed video_session=0x{:08x} codec={} epoch={} frame_id={frame_id} hresult={:#010x}",
                    self.video_session, self.codec, self.epoch, status as u32);
                Err(DecodeError::HardwareUnavailable)
            }
        }
    }

    fn readback_budget(&self) -> Duration {
        if !self.gpu {
            STAGED_READBACK_BUDGET
        } else {
            READBACK_BUDGET
        }
    }

    fn schedule_remaining_readback(&mut self) {
        let more = unsafe { rcr_mf_decoder_has_readback(self.handle.as_ptr()) != 0 };
        self.readback = more.then(|| ReadbackWake::new(Instant::now(), self.readback_budget()));
    }

    fn defer_readback(&mut self, polling: bool) {
        if polling || self.readback.is_none() {
            let now = Instant::now();
            let budget = self.readback_budget();
            let wake = self.readback.get_or_insert_with(|| ReadbackWake::new(now, budget));
            if now >= wake.expires {
                // The next video input can still retrieve a delayed output.
                self.readback = None;
            } else {
                wake.at = (now + wake.backoff).min(wake.expires);
                wake.backoff = (wake.backoff * 2).min(READBACK_MAX_BACKOFF);
            }
        }
    }
}

#[cfg(windows)]
impl Drop for H264Decoder {
    fn drop(&mut self) {
        unsafe { rcr_mf_decoder_free(self.handle.as_ptr()) };
    }
}

#[cfg(windows)]
fn uses_advanced_decoder(codec: u8) -> bool {
    matches!(codec, VIDEO_CODEC_HEVC | VIDEO_CODEC_AV1)
}

#[cfg(windows)]
fn allow_decoder_restart(codec: u8, produced: bool, last: Option<(u8, Instant)>, now: Instant) -> bool {
    produced && uses_advanced_decoder(codec)
        && !last.is_some_and(|(id, at)| id == codec && now.duration_since(at) < Duration::from_secs(30))
}

#[cfg(all(test, windows))]
#[test]
fn decoder_restart_requires_real_output_and_limits_repeated_failures() {
    let now = Instant::now();
    let last = Some((VIDEO_CODEC_AV1, now));
    assert!(!allow_decoder_restart(VIDEO_CODEC_HEVC, false, None, now));
    assert!(!allow_decoder_restart(VIDEO_CODEC_H264, true, None, now));
    assert!(allow_decoder_restart(VIDEO_CODEC_HEVC, true, last, now));
    assert!(!allow_decoder_restart(VIDEO_CODEC_AV1, true, last, now + Duration::from_secs(29)));
    assert!(allow_decoder_restart(VIDEO_CODEC_AV1, true, last, now + Duration::from_secs(30)));
}

#[cfg(all(test, windows))]
#[test]
#[ignore = "requires an AV1 hardware decoder"]
fn av1_staged_hardware_decoder_produces_a_red_frame() {
    let mut probe = gpu::MfDecoderProbe::default();
    let result = unsafe { gpu::rcr_mf_av1_decode_available(&mut probe, true) };
    assert_eq!(result, 2, "AV1 staging probe failed at stage {} with {:#010x}", probe.stage, probe.native_error);
}

#[cfg(all(test, windows))]
#[test]
#[ignore = "requires HEVC hardware encode and decode"]
fn hevc_texture_timeout_recovers_with_hardware_readback() {
    use crate::hardware_video::Encoder;

    let size = [320, 256];
    let mut stalled = H264Decoder::new(1, size, true, VIDEO_CODEC_HEVC).unwrap();
    stalled.texture_timed_out = true;
    let mut session = VideoDecoder { h264: Some(stalled), ..Default::default() };
    assert!(matches!(
        session.finish_h264(Err(DecodeError::HardwareUnavailable)),
        Ok(Decoded::HardwareNeedsKeyframe)
    ));
    assert_eq!(session.staged_output_codecs, 1 << VIDEO_CODEC_HEVC);
    assert!(session.h264.is_none());

    let mut decoder = H264Decoder::new(1, size, false, VIDEO_CODEC_HEVC).unwrap();
    let mut encoder = Encoder::with_video_codec(size[0], size[1], 60, 2_000, VIDEO_CODEC_HEVC).unwrap();
    let input = [0, 0, 255, 255].repeat((size[0] * size[1]) as usize);
    let key = (0..60).find_map(|_| encoder.push(&input, size[0] * 4, true).unwrap().1)
        .expect("HEVC encoder produced no access unit");
    assert!(key.idr);
    let mut output = decoder.push(0, &key.bytes);
    let deadline = Instant::now() + STAGED_READBACK_BUDGET;
    while matches!(output, Ok((Decoded::Buffered, _))) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
        output = decoder.read(None);
    }
    let Ok((Decoded::Frame(FramePixels::Cpu(pixels)), Some(0))) = output else {
        panic!("HEVC hardware readback did not produce the first frame");
    };
    assert!(pixels[2] > 200 && pixels[1] < 24 && pixels[0] < 24);
}

#[cfg(all(test, windows))]
#[test]
#[ignore = "requires H.264 hardware encode and Windows Media Foundation"]
fn h264_same_size_epoch_color_roundtrip() {
    use crate::hardware_video::Encoder;
    let size = [2560, 1440];
    for (epoch, channel) in [(1, 2), (2, 1), (3, 0)] {
        let mut decoder = H264Decoder::new(epoch, size, false, VIDEO_CODEC_H264).unwrap();
        let mut encoder = Encoder::with_video_codec(size[0], size[1], 60, 11_000, VIDEO_CODEC_H264).unwrap();
        let mut color = [0, 0, 0, 255];
        color[channel] = 255;
        let input = color.repeat((size[0] * size[1]) as usize);
        let mut seen = false;
        for id in 0..60 {
            let Some(key) = encoder.push(&input, size[0] * 4, true).unwrap().1 else { continue };
            assert!(key.idr);
            let mut output = decoder.push(id, &key.bytes);
            let deadline = Instant::now() + STAGED_READBACK_BUDGET;
            while matches!(output, Ok((Decoded::Buffered, _))) && decoder.readback.is_some()
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(2));
                output = decoder.read(None);
            }
            match output {
                Ok((Decoded::Frame(FramePixels::Cpu(pixels)), Some(_))) => {
                    for pixel in pixels.chunks_exact(4).step_by(8191) {
                        for i in 0..3 {
                            assert!(pixel[i].abs_diff(color[i]) < 32, "epoch={epoch} pixel={pixel:?}");
                        }
                    }
                    seen = true;
                    break;
                }
                Ok((Decoded::Buffered, _)) => continue,
                _ => panic!("H.264 readback failed in epoch {epoch}"),
            }
        }
        assert!(seen, "no output in epoch {epoch}");
    }
}

#[derive(Default)]
pub(super) struct VideoDecoder {
    video_session: u32,
    desktop: FrameAssembler,
    full_chroma: Option<full_chroma::State>,
    #[cfg(windows)]
    h264: Option<H264Decoder>,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    h264: Option<platform::Decoder>,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    consecutive_bad_hw_keyframes: u8,
    #[cfg(windows)]
    gpu_enabled: bool,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    surface_formats: u8,
    #[cfg(windows)]
    gpu_failed: bool,
    #[cfg(windows)]
    staged_output_codecs: u8,
    #[cfg(windows)]
    last_decoder_restart: Option<(u8, Instant)>,
    pub(super) last_packet: Option<u32>,
    /// Frame ID of the output returned by the most recent decode or readback.
    /// A buffered decoder can return an earlier access unit than `last_packet`.
    pub(super) output_frame_id: Option<u32>,
}

impl VideoDecoder {
    pub(super) fn for_session(video_session: u32) -> Self {
        Self { video_session, ..Self::default() }
    }

    pub(super) fn try_staged_output(&mut self, codec: u8) -> bool {
        #[cfg(windows)]
        if uses_advanced_decoder(codec)
            && self.staged_output_codecs & (1 << codec) == 0
            && !(codec == VIDEO_CODEC_AV1
                && AV1_READBACK_REQUIRED.load(std::sync::atomic::Ordering::Relaxed))
        {
            self.staged_output_codecs |= 1 << codec;
            self.discard_h264();
            return true;
        }
        let _ = codec;
        false
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(super) fn set_surface_formats(&mut self, formats: u8) {
        // Platform decoders can read back retained surfaces without losing references.
        // A GPU upgrade is applied at the keyframe requested by the renderer.
        self.surface_formats = formats;
    }

    #[cfg(windows)]
    pub(super) fn set_gpu_enabled(&mut self, enabled: bool) -> bool {
        self.gpu_enabled = enabled;
        if !enabled && self.h264.as_ref().is_some_and(|decoder| decoder.gpu) {
            self.discard_h264();
            return true;
        }
        false
    }

    pub(super) fn reset_stream(&mut self) {
        #[cfg(windows)]
        let (gpu_failed, staged_output_codecs) = (self.gpu_failed, self.staged_output_codecs);
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let formats = self.surface_formats;
        *self = Self::for_session(self.video_session);
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        { self.surface_formats = formats; }
        #[cfg(windows)]
        {
            self.gpu_failed = gpu_failed;
            self.staged_output_codecs = staged_output_codecs;
        }
    }

    /// Next idle wake for staged H.264 output. `None` means wait for input.
    pub(super) fn readback_wake_at(&self) -> Option<Instant> {
        #[cfg(windows)]
        if let Some(h264) = &self.h264 {
            if h264.recovery.is_none() {
                return h264.readback.as_ref().map(|wake| wake.at);
            }
        }
        None
    }

    /// Check a due readback once. A frame uses `output_frame_id` and leaves
    /// `last_packet` at the most recent input accepted by the receive loop.
    pub(super) fn poll_readback(&mut self, now: Instant) -> Result<Decoded, DecodeError> {
        self.output_frame_id = None;
        #[cfg(windows)]
        if self.readback_wake_at().is_some_and(|wake| now >= wake) {
            let decoder = self.h264.as_mut().unwrap();
            let result = decoder.read(None);
            if decoder.codec != VIDEO_CODEC_H264 {
                return self.finish_h264(result);
            }
            if decoder.gpu && result.is_err() {
                self.h264 = None;
                self.gpu_failed = true;
                return Ok(Decoded::HardwareNeedsKeyframe);
            }
            return self.finish_h264(result);
        }
        #[cfg(not(windows))]
        let _ = now;
        Ok(Decoded::Buffered)
    }

    pub(super) fn decode(&mut self, packet: &Packet) -> Result<Decoded, DecodeError> {
        self.output_frame_id = None;
        let begin = &packet.begin;
        let payload = packet.payload();
        let video_codec = begin.video_codec();
        if video_codec.is_none() {
            self.discard_h264();
        }
        if !codec::verify_frame(payload, begin.crc) {
            let result = Err(DecodeError::BadFrame("CRC mismatch".into()));
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            if video_codec.is_some() {
                return self.account_hw_result(begin.is_keyframe(), result);
            }
            return result;
        }
        if let Some(video_codec) = video_codec {
            if crate::full_chroma_session::is_full_chroma(video_codec) {
                self.discard_h264();
                self.desktop = FrameAssembler::new();
                let result = full_chroma::decode(&mut self.full_chroma, packet, video_codec)?;
                self.last_packet = Some(begin.frame_id);
                if matches!(&result, Decoded::Frame(_)) { self.output_frame_id = Some(begin.frame_id); }
                return Ok(result);
            }
            self.full_chroma = None;
            let result = self.decode_video(packet, video_codec);
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            return self.account_hw_result(begin.is_keyframe(), result);
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            return result;
        }
        self.full_chroma = None;
        match self.desktop.assemble(begin, &packet.tiles, payload) {
            Ok(Some(canvas)) => {
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                {
                    self.consecutive_bad_hw_keyframes = 0;
                }
                self.last_packet = Some(begin.frame_id);
                self.output_frame_id = Some(begin.frame_id);
                Ok(Decoded::Frame(FramePixels::Cpu(canvas)))
            }
            Ok(None) => Ok(Decoded::NeedsKeyframe),
            Err(error) => Err(DecodeError::BadFrame(error)),
        }
    }

    #[cfg(windows)]
    fn decode_video(&mut self, packet: &Packet, wire_codec: u8) -> Result<Decoded, DecodeError> {
        let begin = &packet.begin;
        let width = u32::from(begin.width);
        let height = u32::from(begin.height);
        let size = [width, height];
        let advanced = uses_advanced_decoder(wire_codec);
        if advanced && (!self.gpu_enabled || !crate::hardware_video::supports_size(width, height)) {
            self.discard_h264();
            return Err(DecodeError::HardwareUnavailable);
        }
        if !crate::hardware_video::supports_size(width, height)
            || begin.fmt != codec::FMT_BGRA
            || begin.stride != width * 4
            || !packet.tiles.is_empty()
        {
            return Err(DecodeError::BadFrame("Invalid video frame header".into()));
        }
        let continuous = self
            .last_packet
            .is_some_and(|id| id.wrapping_add(1) == begin.frame_id);
        let mut use_readback = if advanced {
            self.staged_output_codecs & (1 << wire_codec) != 0
                || (wire_codec == VIDEO_CODEC_AV1
                    && AV1_READBACK_REQUIRED.load(std::sync::atomic::Ordering::Relaxed))
        } else {
            self.gpu_failed
        };
        if !advanced && self.gpu_enabled && !use_readback && self.h264.is_none()
            && begin.is_keyframe()
            && prefer_readback(*LAST_H264_TEXTURE_TIMEOUT.lock().unwrap(), Instant::now())
        {
            self.gpu_failed = true;
            use_readback = true;
            rcremote::info!("video_texture_cooldown video_session=0x{:08x} codec={wire_codec} epoch={} gpu=0", self.video_session, packet.epoch);
        }
        let mut want_gpu = self.gpu_enabled && !use_readback;
        if self
            .h264
            .as_ref()
            .is_some_and(|h264| {
                h264.epoch != packet.epoch
                    || h264.size != size
                    || h264.codec != wire_codec
                    || (begin.is_keyframe() && h264.gpu != want_gpu)
            })
        {
            self.h264 = None;
        }
        if let Some(h264) = &mut self.h264 {
            if !continuous {
                h264.recovery.get_or_insert(KeyframeRecovery::Flush);
            }
            if h264.recovery.is_some() && !begin.is_keyframe() {
                self.last_packet = Some(begin.frame_id);
                return Ok(Decoded::Buffered);
            }
            if matches!(h264.recovery.take(), Some(KeyframeRecovery::Flush)) && !h264.flush() {
                if h264.gpu && !advanced {
                    self.gpu_failed = true;
                    want_gpu = false;
                    rcremote::warn2!("h264_gpu_decode_failed stage=flush");
                }
                // Drop the old transform before opening a replacement on drivers
                // that limit the number of concurrent hardware decoders.
                self.h264 = None;
            }
        }
        if self.h264.is_none() {
            if !begin.is_keyframe() {
                return Ok(Decoded::NeedsKeyframe);
            }
            if want_gpu {
                self.h264 = H264Decoder::new(packet.epoch, size, true, wire_codec);
                if self.h264.is_none() {
                    if advanced {
                        self.staged_output_codecs |= 1 << wire_codec;
                    } else {
                        self.gpu_failed = true;
                    }
                    rcremote::warn2!("gpu_decoder_unavailable codec={wire_codec} stage=init");
                }
            }
            if self.h264.is_none() {
                self.h264 = Some(
                    H264Decoder::new(packet.epoch, size, false, wire_codec)
                        .ok_or(DecodeError::HardwareUnavailable)?,
                );
            }
            // Release a potentially large desktop canvas when changing codecs.
            self.desktop = FrameAssembler::new();
            if let Some(decoder) = &mut self.h264 {
                decoder.video_session = self.video_session;
                rcremote::info!("video_decoder_started video_session=0x{:08x} codec={wire_codec} epoch={} frame_id={} width={width} height={height} status={} gpu={}",
                    decoder.video_session, packet.epoch, begin.frame_id, u8::from(decoder.gpu), u8::from(decoder.gpu || advanced));
            }
        }
        let h264 = self.h264.as_mut().unwrap();
        let mut result = h264.push(begin.frame_id, packet.payload());
        if !advanced && h264.gpu && result.is_err() {
            self.gpu_failed = true;
            self.h264 = None;
            if !begin.is_keyframe() {
                self.last_packet = Some(begin.frame_id);
                return Ok(Decoded::HardwareNeedsKeyframe);
            }
            // This access unit can start a fresh CPU-output decoder immediately.
            let mut cpu = H264Decoder::new(packet.epoch, size, false, VIDEO_CODEC_H264)
                .ok_or(DecodeError::HardwareUnavailable)?;
            cpu.video_session = self.video_session;
            result = cpu.push(begin.frame_id, packet.payload());
            self.h264 = Some(cpu);
        }
        let output = self.finish_h264(result)?;
        self.last_packet = Some(begin.frame_id);
        Ok(output)
    }

    #[cfg(windows)]
    fn finish_h264(
        &mut self,
        result: Result<(Decoded, Option<u32>), DecodeError>,
    ) -> Result<Decoded, DecodeError> {
        let (output, output_frame_id) = match result {
            Ok(decoded) => {
                if let Some(decoder) = &mut self.h264 {
                    decoder.produced_frame |= decoded.1.is_some();
                }
                decoded
            }
            Err(error) => {
                // A working transform can fail transiently during either push or
                // readback. Drop all old references and restart at an IDR once.
                if let Some(decoder) = self.h264.take() {
                    if decoder.texture_timed_out && uses_advanced_decoder(decoder.codec) {
                        self.staged_output_codecs |= 1 << decoder.codec;
                        rcremote::warn2!("video_decoder_readback codec={} reason=texture_wait_timeout", decoder.codec);
                        return Ok(Decoded::HardwareNeedsKeyframe);
                    }
                    let now = Instant::now();
                    if matches!(error, DecodeError::HardwareUnavailable)
                        && allow_decoder_restart(decoder.codec, decoder.produced_frame, self.last_decoder_restart, now)
                    {
                        self.last_decoder_restart = Some((decoder.codec, now));
                        rcremote::warn2!("video_decoder_restart codec={} size={}x{}", decoder.codec, decoder.size[0], decoder.size[1]);
                        return Ok(Decoded::HardwareNeedsKeyframe);
                    }
                }
                return Err(error);
            }
        };
        self.output_frame_id = output_frame_id;
        Ok(output)
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn decode_video(&mut self, packet: &Packet, wire_codec: u8) -> Result<Decoded, DecodeError> {
        let begin = &packet.begin;
        let size = [u32::from(begin.width), u32::from(begin.height)];
        if let Err(error) = platform::validate_size(size) {
            self.discard_h264();
            return Err(error);
        }
        if begin.fmt != codec::FMT_BGRA
            || begin.stride != size[0] * 4
            || !packet.tiles.is_empty()
        {
            self.discard_h264();
            return Err(DecodeError::BadFrame("Invalid video frame header".into()));
        }
        let codec = match wire_codec {
            VIDEO_CODEC_HEVC => platform::Codec::Hevc,
            VIDEO_CODEC_AV1 => platform::Codec::Av1,
            VIDEO_CODEC_H264 => platform::Codec::H264,
            _ => return Err(DecodeError::HardwareUnavailable),
        };
        let continuous = self.last_packet.is_some_and(|id| id.wrapping_add(1) == begin.frame_id);
        if self.h264.as_ref().is_some_and(|decoder| {
            !continuous || decoder.epoch != packet.epoch || decoder.size != size || decoder.codec != codec
        }) {
            self.discard_h264();
        }
        if self.h264.is_none() {
            if !begin.is_keyframe() {
                return Ok(Decoded::NeedsKeyframe);
            }
            self.h264 = Some(platform::Decoder::new(packet.epoch, size, codec));
            self.desktop = FrameAssembler::new();
        }
        let decoder = self.h264.as_mut().unwrap();
        match decoder.push_frame(packet.payload(), begin.is_keyframe(), self.surface_formats) {
            Ok(pixels) => {
                self.last_packet = Some(begin.frame_id);
                if let Some(pixels) = pixels {
                    self.output_frame_id = Some(begin.frame_id);
                    Ok(Decoded::Frame(match pixels {
                        platform::Frame::Cpu(data) => FramePixels::Cpu(data),
                        platform::Frame::Gpu(frame) => FramePixels::Surface(frame),
                    }))
                } else {
                    Ok(Decoded::Buffered)
                }
            }
            Err(error) => {
                self.discard_h264();
                Err(error)
            }
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn account_hw_result(
        &mut self,
        keyframe: bool,
        result: Result<Decoded, DecodeError>,
    ) -> Result<Decoded, DecodeError> {
        const BAD_KEYFRAME_LIMIT: u8 = 3;
        if matches!(result, Ok(Decoded::Frame(_))) {
            self.consecutive_bad_hw_keyframes = 0;
        } else if keyframe && matches!(result, Err(DecodeError::BadFrame(_))) {
            self.discard_h264();
            self.consecutive_bad_hw_keyframes = self.consecutive_bad_hw_keyframes.saturating_add(1);
            if self.consecutive_bad_hw_keyframes >= BAD_KEYFRAME_LIMIT {
                return Err(DecodeError::HardwareUnavailable);
            }
        }
        result
    }

    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    fn decode_video(&mut self, _: &Packet, _: u8) -> Result<Decoded, DecodeError> {
        Err(DecodeError::HardwareUnavailable)
    }

    pub(super) fn discard_h264(&mut self) {
        #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
        if self.h264.take().is_some() {
            self.desktop.need_keyframe = true;
        }
    }

    pub(super) fn reset(&mut self) {
        self.desktop.need_keyframe = true;
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        self.discard_h264();
        // The next IDR can flush the retained transform. A freshly created
        // software fallback already has no queued frames or references.
        #[cfg(windows)]
        if let Some(h264) = &mut self.h264 {
            h264.readback = None;
            h264.recovery.get_or_insert(KeyframeRecovery::Flush);
        }
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;

    #[test]
    fn repeated_bad_keyframes_trigger_fallback_even_across_packet_recovery() {
        let mut decoder = VideoDecoder::default();
        let bad = || Err(DecodeError::BadFrame("bad picture".into()));
        for _ in 0..2 {
            assert!(matches!(decoder.account_hw_result(true, bad()), Err(DecodeError::BadFrame(_))));
            decoder.reset();
            assert!(matches!(decoder.account_hw_result(false, bad()), Err(DecodeError::BadFrame(_))));
        }
        assert!(matches!(
            decoder.account_hw_result(true, bad()),
            Err(DecodeError::HardwareUnavailable)
        ));
        let frame = Ok(Decoded::Frame(FramePixels::Cpu(Arc::new(vec![0; 4]))));
        assert!(matches!(decoder.account_hw_result(true, frame), Ok(Decoded::Frame(_))));
        assert!(matches!(decoder.account_hw_result(true, bad()), Err(DecodeError::BadFrame(_))));
    }
}
