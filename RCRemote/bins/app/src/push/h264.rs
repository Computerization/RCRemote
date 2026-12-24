use super::{Picture, PreparedFrame};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use crate::hardware_video::{AccessUnit, Encoder, EncoderError};
use rcremote::{
    codec::{self, FrameBegin, FrameMode},
    proto::{VIDEO_CODEC_AV1, VIDEO_CODEC_HEVC},
    util,
};
use std::sync::Arc;

const MAX_BUFFERED_INPUTS: u8 = 4;
// Bounded subsequent access units help decoders output a static-screen frame.
// Accepted inputs without output do not advance the decoder.
const DECODER_DRAIN_OUTPUTS: u8 = 4;

#[derive(Default)]
struct DecoderDrain(u8);

impl DecoderDrain {
    fn produced(&mut self) {
        self.0 = self.0.saturating_sub(1);
    }

    fn refresh(&mut self) {
        self.0 = DECODER_DRAIN_OUTPUTS;
    }

    fn needs_input(&self) -> bool {
        self.0 != 0
    }
}

#[derive(Default)]
struct PendingOutput {
    pending: Option<(i64, u8)>,
}

impl PendingOutput {
    fn track(&mut self, pts: i64) {
        // An encoder may emit older samples as well as empty outputs.
        self.pending = Some((pts, 2 * MAX_BUFFERED_INPUTS + 1));
    }

    fn accept(&mut self, output: Option<i64>) -> Result<bool, RecoveryError> {
        let Some((pts, left)) = &mut self.pending else { return Ok(false) };
        if output.is_some_and(|output| output >= *pts) {
            self.pending = None;
            return Ok(true);
        }
        *left -= 1;
        if *left == 0 { Err(RecoveryError::BufferedTooLong) } else { Ok(false) }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum RecoveryError {
    BufferedTooLong,
    TimedOut,
}

#[derive(Debug)]
pub(super) enum EncodeError {
    Encoder(EncoderError),
    Recovery(RecoveryError),
}

impl EncodeError {
    pub(super) fn native_status(&self) -> Option<i32> {
        match self {
            Self::Encoder(EncoderError::NativeFailure(status)) => Some(*status),
            _ => None,
        }
    }
}

impl std::fmt::Display for EncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Encoder(error) => write!(f, "encoder_{error}"),
            Self::Recovery(error) => write!(f, "recovery_{error:?}"),
        }
    }
}

struct Recovery {
    requested_pts: Option<i64>,
    inputs_left: u8,
    reused_encoder: bool,
}

#[derive(Default)]
struct EncodeProgress {
    buffered: u8,
    recovery: Option<Recovery>,
    recovered_at: Option<i64>,
}

impl EncodeProgress {
    fn start_recovery(&mut self, reused_encoder: bool) -> bool {
        if self.recovery.is_some() {
            return false;
        }
        self.recovery = Some(Recovery {
            requested_pts: None,
            // A reused encoder may still return four older outputs in addition
            // to four empty pushes before emitting the requested sample.
            inputs_left: if reused_encoder {
                2 * MAX_BUFFERED_INPUTS + 1
            } else {
                MAX_BUFFERED_INPUTS + 1
            },
            reused_encoder,
        });
        true
    }

    fn accept_output(&mut self, input_pts: i64, output: Option<(i64, bool)>) -> Result<bool, RecoveryError> {
        if output.is_some() {
            self.buffered = 0;
        } else {
            self.buffered += 1;
        }

        let Some(recovery) = &mut self.recovery else {
            return if self.buffered <= MAX_BUFFERED_INPUTS {
                Ok(output
                    .is_some_and(|(pts, _)| self.recovered_at.is_none_or(|floor| pts >= floor)))
            } else {
                Err(RecoveryError::BufferedTooLong)
            };
        };
        let requested_pts = *recovery.requested_pts.get_or_insert(input_pts);
        if let Some((pts, idr)) = output {
            if pts >= requested_pts && idr {
                self.recovered_at = Some(pts);
                self.recovery = None;
                return Ok(true);
            }
            // Discard deltas until an IDR arrives. Some transforms do not
            // honor the force request on the exact input, but a later IDR can
            // still safely start the new prediction chain.
        }
        recovery.inputs_left -= 1;
        if recovery.inputs_left == 0 {
            Err(RecoveryError::TimedOut)
        } else {
            Ok(false)
        }
    }
}

struct ActiveEncoder {
    encoder: Encoder,
    format: (u32, u32, u32, u8),
    bitrate: u32,
    bitrate_change: PendingOutput,
}

#[derive(Default)]
pub(super) struct HardwareStream {
    encoder: Option<ActiveEncoder>,
    progress: EncodeProgress,
    capture: PendingOutput,
    trailing: DecoderDrain,
}

impl HardwareStream {
    pub(super) fn can_restart_after(&self, error: &EncodeError) -> bool {
        // A new transform must first prove that it can start a prediction chain.
        // The native texture rejection sentinel (-10) needs the BGRA path instead.
        self.progress.recovered_at.is_some()
            && match error {
                EncodeError::Encoder(EncoderError::NativeFailure(status)) => *status != -10,
                EncodeError::Recovery(RecoveryError::BufferedTooLong) => true,
                _ => false,
            }
    }

    /// A same-display backend swap changes the prediction boundary, not the
    /// encoder's CPU BGRA input contract. Keep its monotonic PTS but forget any
    /// in-flight recovery. encode() will force a fresh IDR or rebuild on error.
    pub(super) fn restart_prediction_chain(&mut self) {
        self.progress = EncodeProgress::default();
        self.capture = PendingOutput::default();
        self.trailing = DecoderDrain::default();
        if let Some(active) = &mut self.encoder {
            active.bitrate_change = PendingOutput::default();
        }
    }

    pub(super) fn needs_input(&self) -> bool {
        self.progress.buffered != 0
            || self.progress.recovery.is_some()
            || self.capture.pending.is_some()
            || self.trailing.needs_input()
            || self
                .encoder
                .as_ref()
                .is_some_and(|active| active.bitrate_change.pending.is_some())
    }

    fn encode(
        &mut self,
        picture: Picture,
        data: &[u8],
        texture: Option<&ID3D11Texture2D>,
        fps: u32,
        target: u32,
        keyframe: bool,
        fresh_capture: bool,
        video_codec: u8,
    ) -> Result<Option<AccessUnit>, EncodeError> {
        let format = (picture.width as u32, picture.height as u32, fps, video_codec);
        let mut retuned = false;
        if let Some(active) = &mut self.encoder {
            if active.format != format {
                *self = Self::default();
            } else if active.bitrate != target {
                if active.encoder.set_bitrate(target) {
                    active.bitrate = target;
                    retuned = true;
                } else {
                    *self = Self::default();
                }
            }
        }
        loop {
            let reused_encoder = self.encoder.is_some();
            let active = match &mut self.encoder {
                Some(active) => active,
                slot @ None => {
                    let started = std::time::Instant::now();
                    let encoder = Encoder::with_video_codec(format.0, format.1, fps, target, video_codec).map_err(EncodeError::Encoder)?;
                    rcremote::info!("video_init codec={video_codec} size={}x{} fps={fps} target_kbps={target} elapsed_ms={}", format.0, format.1, started.elapsed().as_millis());
                    slot.insert(ActiveEncoder {
                        encoder,
                        format,
                        bitrate: target,
                        bitrate_change: PendingOutput::default(),
                    })
                }
            };
            let starting_recovery =
                (keyframe || !reused_encoder) && self.progress.start_recovery(reused_encoder);
            // A fresh prediction chain already needs an IDR on its first input.
            // It can recover even when the driver rejects ForceKeyFrame.
            let force_idr = starting_recovery && reused_encoder;
            let applying_bitrate = std::mem::take(&mut retuned);
            let retry_with_new_encoder = reused_encoder
                && (applying_bitrate
                    || active.bitrate_change.pending.is_some()
                    || self
                        .progress
                        .recovery
                        .as_ref()
                        .is_some_and(|r| r.reused_encoder));
            let output = active.encoder
                .submit(data, picture.stride() as u32, texture, force_idr)
                .map_err(EncodeError::Encoder);
            match output.and_then(|(input_pts, unit)| {
                // A transform can accept SetValue and fail later when it
                // produces the first sample submitted at the new rate.
                if applying_bitrate {
                    active.bitrate_change.track(input_pts);
                }
                // Older samples can keep arriving without advancing past the
                // bitrate change. Bound that wait so the encoder can be replaced.
                active
                    .bitrate_change
                    .accept(unit.as_ref().map(|unit| unit.pts))
                    .map_err(EncodeError::Recovery)?;
                if fresh_capture || starting_recovery {
                    self.capture.track(input_pts);
                }
                let send = self
                    .progress
                    .accept_output(input_pts, unit.as_ref().map(|unit| (unit.pts, unit.idr)))
                    .map_err(EncodeError::Recovery)?;
                let unit = unit.filter(|_| send);
                if unit.is_some() {
                    self.trailing.produced();
                }
                if self.capture.accept(unit.as_ref().map(|unit| unit.pts))
                    .map_err(EncodeError::Recovery)?
                {
                    self.trailing.refresh();
                }
                Ok(unit)
            }) {
                // Retry on a fresh encoder once, including when the reused
                // transform rejected the control call or ignored the force.
                Err(error) if retry_with_new_encoder => {
                    rcremote::warn2!("video_encoder_retry codec={video_codec} input={} size={}x{} fps={fps} target_kbps={target} reason={error}",
                        if texture.is_some() { "texture" } else { "bgra" }, format.0, format.1);
                    *self = Self::default();
                }
                result => return result,
            }
        }
    }

    pub(super) fn prepare(
        &mut self,
        picture: Picture,
        data: Arc<Vec<u8>>,
        texture: Option<&ID3D11Texture2D>,
        settings: (u32, u32),
        frame_id: u32,
        monitor: u8,
        keyframe: bool,
        fresh_capture: bool,
        video_codec: u8,
    ) -> Result<Option<PreparedFrame>, EncodeError> {
        let width = picture.width as u32;
        let height = picture.height as u32;
        let (fps, limit) = settings;
        let target = target_bitrate(width, height, fps, limit);
        let Some(unit) = self.encode(picture, &data, texture, fps, target, keyframe, fresh_capture, video_codec)? else {
            return Ok(None);
        };
        if keyframe {
            self.trailing.refresh();
        }
        let begin = FrameBegin {
            frame_id,
            width: width as u16,
            height: height as u16,
            stride: picture.stride() as u32,
            fmt: codec::FMT_BGRA,
            chunks: 0,
            comp: 0,
            crc: util::crc32(&unit.bytes),
            monitor,
            ts_ms: util::now_ms(),
            mode: match (video_codec, unit.idr) {
                (VIDEO_CODEC_AV1, true) => FrameMode::Av1Key,
                (VIDEO_CODEC_AV1, false) => FrameMode::Av1Delta,
                (VIDEO_CODEC_HEVC, true) => FrameMode::HevcKey,
                (VIDEO_CODEC_HEVC, false) => FrameMode::HevcDelta,
                (_, true) => FrameMode::H264Key,
                (_, false) => FrameMode::H264Delta,
            } as u8,
            tile: 0,
            tile_count: 0,
        };
        Ok(Some(PreparedFrame {
            begin,
            tiles: Vec::new(),
            payload: unit.bytes,
            data,
            picture,
            next_tile: 0,
        }))
    }
}

pub(super) fn target_bitrate(width: u32, height: u32, fps: u32, relay_limit: u32) -> u32 {
    // About 0.05 bits per pixel per frame. Leave room for variable frame sizes
    // within the same negotiated relay budget; direct sessions need no limiter.
    let pixels_per_second = u64::from(width) * u64::from(height) * u64::from(fps);
    let motion_rate = pixels_per_second.div_ceil(20_000).clamp(1_200, 60_000) as u32;
    if relay_limit == 0 {
        motion_rate
    } else {
        // A positive relay limit must never become the native encoder's
        // invalid zero bitrate after integer rounding.
        motion_rate.min((u64::from(relay_limit) * 85 / 100).max(1) as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::ffi::c_void;

    extern "C" {
        fn rcr_mf_decoder_new(width: u32, height: u32) -> *mut c_void;
        fn rcr_mf_decoder_push(
            decoder: *mut c_void,
            data: *const u8,
            bytes: usize,
            bgra: *mut u8,
            bgra_len: usize,
        ) -> i32;
        fn rcr_mf_decoder_free(decoder: *mut c_void);
    }

    struct Decoder(*mut c_void);
    impl Drop for Decoder {
        fn drop(&mut self) {
            unsafe { rcr_mf_decoder_free(self.0) };
        }
    }

    #[test]
    #[ignore = "requires a Windows hardware H.264 encoder"]
    fn native_dynamic_full_hd_60fps_codec_timings() {
        use std::collections::HashSet;
        use std::time::Instant;

        const WIDTH: u32 = 1920;
        const HEIGHT: u32 = 1080;
        const FPS: u32 = 60;
        const KBPS: u32 = 12_000;
        const WARMUP: usize = 32;
        const FRAMES: usize = 240;

        let stride = WIDTH * 4;
        let mut source = vec![0u8; (stride * HEIGHT) as usize];
        let mut decoded = vec![0u8; source.len()];
        let mut encoder = Encoder::new(WIDTH, HEIGHT, FPS, KBPS).expect("hardware encoder");
        let decoder = Decoder(unsafe { rcr_mf_decoder_new(WIDTH, HEIGHT) });
        assert!(!decoder.0.is_null(), "cannot create decoder");

        let mut encode_us = Vec::with_capacity(FRAMES);
        let mut decode_us = Vec::with_capacity(FRAMES);
        let mut output_pts = HashSet::new();
        let mut outputs = 0;
        let mut decoded_frames = 0;
        let mut bytes = 0;
        let mut first_pixels = HashSet::new();

        for frame in 0..WARMUP + FRAMES {
            // Scroll a full-screen colored grid and move a high-contrast overlay.
            // Generate pixels outside both timed sections.
            let overlay_x = frame * 41 % (WIDTH as usize - 240);
            let overlay_y = frame * 31 % (HEIGHT as usize - 120);
            for (y, row) in source.chunks_exact_mut(stride as usize).enumerate() {
                let sy = y + frame * 13;
                for (x, pixel) in row.chunks_exact_mut(4).enumerate() {
                    let sx = x + frame * 19;
                    let shade = if ((sx / 24) ^ (sy / 24)) & 1 == 0 { 24 } else { 112 };
                    let color = if (overlay_x..overlay_x + 240).contains(&x)
                        && (overlay_y..overlay_y + 120).contains(&y)
                    {
                        let ink = if (x / 4 + y / 9) % 5 == 0 { 32 } else { 232 };
                        [ink, ink, ink, 255]
                    } else {
                        [shade, ((sx / 3 + sy) & 255) as u8, 240 - shade, 255]
                    };
                    pixel.copy_from_slice(&color);
                }
            }

            let measure = frame >= WARMUP;
            let started = Instant::now();
            let (input_pts, unit) = encoder.push(&source, stride, false).expect("encode input");
            if measure {
                encode_us.push(started.elapsed().as_micros() as u64);
            }
            let Some(unit) = unit else { continue };
            assert!(unit.pts <= input_pts);
            assert!(output_pts.insert(unit.pts), "duplicate encoder output PTS");
            if output_pts.len() == 1 {
                assert!(unit.idr, "first access unit must be an IDR");
            }
            let started = Instant::now();
            let status = unsafe {
                rcr_mf_decoder_push(
                    decoder.0, unit.bytes.as_ptr(), unit.bytes.len(),
                    decoded.as_mut_ptr(), decoded.len(),
                )
            };
            let elapsed = started.elapsed();
            assert!(matches!(status, 0 | 1), "decoder status {status:#x}");
            if measure {
                outputs += 1;
                bytes += unit.bytes.len();
                decode_us.push(elapsed.as_micros() as u64);
                if status == 1 {
                    decoded_frames += 1;
                    first_pixels.insert([decoded[0], decoded[1], decoded[2]]);
                }
            }
        }

        assert!(outputs >= FRAMES - 8, "only {outputs} of {FRAMES} measured inputs produced output");
        assert!(decoded_frames > 1 && first_pixels.len() > 1, "no changing decoded output");
        println!(
            "1920x1080@60 target_kbps={KBPS} measured_inputs={FRAMES} encoded={outputs} decoded={decoded_frames} bytes={bytes} nominal_kbps={:.1}",
            bytes as f64 * 0.008 * f64::from(FPS) / FRAMES as f64,
        );
        for (stage, samples) in [("encode", &mut encode_us), ("decode", &mut decode_us)] {
            samples.sort_unstable();
            let percentile = |p: usize| samples[(samples.len() * p).div_ceil(100) - 1];
            let mean = samples.iter().sum::<u64>() as f64 / samples.len() as f64;
            let over_budget = samples.iter().filter(|&&us| us * u64::from(FPS) > 1_000_000).count();
            println!(
                "{stage}: calls={} mean_us={mean:.1} p50_us={} p95_us={} p99_us={} max_us={} over_60fps_budget={over_budget}",
                samples.len(), percentile(50), percentile(95), percentile(99), percentile(100),
            );
        }
    }

    #[test]
    fn static_screen_feeds_delayed_decoder_a_bounded_number_of_outputs() {
        let mut drain = DecoderDrain::default();
        drain.refresh();
        let mut later_outputs = 0;
        let mut idr_visible = false;
        while drain.needs_input() {
            drain.produced();
            later_outputs += 1;
            // The fake decoder buffers the IDR until the third later AU.
            idr_visible |= later_outputs == 3;
        }
        assert!(idr_visible);
        assert_eq!(later_outputs, usize::from(DECODER_DRAIN_OUTPUTS));
        assert!(!drain.needs_input());

        // Emitting a fresh capture restarts the finite allowance.
        drain.refresh();
        drain.produced();
        drain.refresh();
        for _ in 0..DECODER_DRAIN_OUTPUTS { drain.produced(); }
        assert!(!drain.needs_input());
    }

    #[test]
    fn delayed_trailing_outputs_reach_static_decoder_and_stop() {
        let mut drain = DecoderDrain::default();
        let mut progress = EncodeProgress::default();
        drain.refresh(); // The final captured frame has just been emitted.
        let mut inputs = 0;
        let mut outputs = 0;
        while drain.needs_input() || progress.buffered != 0 {
            inputs += 1;
            // Three empty pushes are valid; subsequent pushes return a sample.
            let unit = (inputs >= 4).then_some((inputs - 3, false));
            if progress.accept_output(inputs, unit).unwrap() {
                drain.produced();
                outputs += 1;
            }
            assert!(inputs <= 16, "static-screen draining must stop");
        }
        assert_eq!(outputs, DECODER_DRAIN_OUTPUTS);
        assert_eq!(inputs, i64::from(DECODER_DRAIN_OUTPUTS) + 3);
    }

    #[test]
    fn draining_without_encoder_output_still_times_out() {
        let mut drain = DecoderDrain::default();
        let mut progress = EncodeProgress::default();
        drain.refresh();
        for input in 0..i64::from(MAX_BUFFERED_INPUTS) {
            assert_eq!(progress.accept_output(input, None), Ok(false));
            assert!(drain.needs_input());
        }
        assert_eq!(
            progress.accept_output(i64::from(MAX_BUFFERED_INPUTS), None),
            Err(RecoveryError::BufferedTooLong),
        );
    }

    #[test]
    fn static_capture_wait_is_bounded_even_if_encoder_returns_only_old_samples() {
        let mut capture = PendingOutput::default();
        capture.track(100);
        for _ in 0..2 * MAX_BUFFERED_INPUTS {
            assert_eq!(capture.accept(Some(99)), Ok(false));
        }
        assert_eq!(capture.accept(Some(99)), Err(RecoveryError::BufferedTooLong));

        capture.track(200);
        assert_eq!(capture.accept(None), Ok(false));
        assert_eq!(capture.accept(Some(199)), Ok(false));
        assert_eq!(capture.accept(Some(200)), Ok(true));
        assert!(capture.pending.is_none());
    }

    #[test]
    fn bitrate_change_wait_is_bounded_with_continuous_old_output() {
        let mut bitrate_change = PendingOutput::default();
        let mut progress = EncodeProgress::default();
        bitrate_change.track(100);
        for pts in 1..=2 * MAX_BUFFERED_INPUTS {
            let pts = i64::from(pts);
            assert_eq!(progress.accept_output(100, Some((pts, false))), Ok(true));
            assert_eq!(bitrate_change.accept(Some(pts)), Ok(false));
        }
        assert_eq!(
            bitrate_change.accept(Some(99)),
            Err(RecoveryError::BufferedTooLong)
        );
        bitrate_change.track(100);
        assert_eq!(bitrate_change.accept(Some(100)), Ok(true));
        assert!(bitrate_change.pending.is_none());
    }

    #[test]
    fn relay_budget_rounding_keeps_a_valid_encoder_bitrate() {
        assert_eq!(target_bitrate(1920, 1080, 60, 1), 1);
        assert_eq!(target_bitrate(1920, 1080, 60, 2), 1);
        assert_eq!(target_bitrate(1920, 1080, 60, 5_000), 4_250);
        assert_eq!(target_bitrate(1920, 1080, 60, 0), 6_221);
    }

    #[test]
    fn recovery_skips_older_output_even_if_it_is_an_idr() {
        let mut progress = EncodeProgress::default();
        assert!(progress.start_recovery(true));
        assert_eq!(progress.accept_output(40, Some((20, true))), Ok(false));
        assert!(!progress.start_recovery(true));
        assert_eq!(progress.accept_output(50, Some((40, true))), Ok(true));
        assert_eq!(progress.accept_output(60, Some((30, false))), Ok(false));
        assert_eq!(progress.accept_output(70, Some((50, false))), Ok(true));
    }

    #[test]
    fn recovery_discards_requested_and_later_deltas_until_an_idr() {
        let mut progress = EncodeProgress::default();
        assert!(progress.start_recovery(true));
        assert_eq!(progress.accept_output(20, Some((20, false))), Ok(false));
        assert_eq!(progress.accept_output(30, Some((30, false))), Ok(false));
        assert_eq!(progress.accept_output(40, Some((40, true))), Ok(true));
        assert_eq!(progress.accept_output(50, Some((50, false))), Ok(true));
    }

    #[test]
    fn recovery_accepts_a_later_idr_and_discards_older_output() {
        let mut progress = EncodeProgress::default();
        assert!(progress.start_recovery(true));
        assert_eq!(progress.accept_output(20, None), Ok(false));
        assert_eq!(progress.accept_output(30, Some((30, true))), Ok(true));
        assert_eq!(progress.accept_output(40, Some((20, false))), Ok(false));
        assert_eq!(progress.accept_output(50, Some((40, false))), Ok(true));
    }

    #[test]
    fn recovery_allows_four_old_outputs_and_an_empty_push() {
        let mut progress = EncodeProgress::default();
        assert!(progress.start_recovery(true));
        for (input, old) in (40..44).zip(36..40) {
            assert_eq!(progress.accept_output(input, Some((old, true))), Ok(false));
        }
        assert_eq!(progress.accept_output(44, None), Ok(false));
        assert_eq!(progress.accept_output(45, Some((40, true))), Ok(true));
    }

    #[test]
    fn reused_encoder_has_a_bounded_wait_for_recovery() {
        let mut progress = EncodeProgress::default();
        assert!(progress.start_recovery(true));
        for input in 0..i64::from(2 * MAX_BUFFERED_INPUTS) {
            assert_eq!(progress.accept_output(input, None), Ok(false));
        }
        assert_eq!(progress.accept_output(8, None), Err(RecoveryError::TimedOut));
    }

    #[test]
    fn reused_encoder_that_only_returns_deltas_still_times_out() {
        let mut progress = EncodeProgress::default();
        assert!(progress.start_recovery(true));
        for input in 0..i64::from(2 * MAX_BUFFERED_INPUTS) {
            assert_eq!(progress.accept_output(input, Some((input, false))), Ok(false));
        }
        assert_eq!(progress.accept_output(8, Some((8, false))), Err(RecoveryError::TimedOut));
    }

    #[test]
    fn fresh_encoder_can_return_an_idr_after_four_buffered_pushes() {
        let mut progress = EncodeProgress::default();
        assert!(progress.start_recovery(false));
        for input in 0..i64::from(MAX_BUFFERED_INPUTS) {
            assert_eq!(progress.accept_output(input, None), Ok(false));
            assert!(!progress.start_recovery(false));
        }
        assert_eq!(progress.accept_output(4, Some((0, true))), Ok(true));
    }

    #[test]
    #[ignore = "requires a Windows hardware HEVC encoder"]
    fn native_hevc_encodes_the_aligned_odd_window() {
        let (width, height) = (2461, 1900);
        let picture = Picture::hardware_window(width, height);
        let source = Arc::new(vec![128; width * height * 4]);
        let data = picture.window_hardware_pixels(&source, width, height, width * 4);
        let mut stream = HardwareStream::default();
        let frame = (0..12).find_map(|id| {
            stream.prepare(picture, data.clone(), None, (60, 0), id, 0, id == 0, true, rcremote::proto::VIDEO_CODEC_HEVC)
                .unwrap_or_else(|error| panic!("HEVC could not encode the odd window: {error}"))
        }).expect("HEVC recovery frame");
        assert!(frame.begin.is_keyframe());
        assert_eq!((frame.begin.width, frame.begin.height), (2460, 1900));
    }

    #[test]
    #[ignore = "requires a Windows hardware H.264 encoder"]
    fn native_static_bitrate_changes_drain_to_idle() {
        let picture = Picture { width: 640, height: 360, format: codec::FMT_BGRA };
        let data = Arc::new(vec![128; picture.stride() * picture.height]);
        let mut stream = HardwareStream::default();
        let mut frame_id = 0;
        for limit in [0, 1_000, 500, 0] {
            let mut inputs = 0;
            let mut outputs = 0;
            loop {
                let fresh = frame_id == 0;
                if stream.prepare(picture, data.clone(), None, (60, limit), frame_id, 0, fresh, fresh, rcremote::proto::VIDEO_CODEC_H264)
                    .unwrap_or_else(|error| panic!("static bitrate change to {limit}: {error}"))
                    .is_some()
                {
                    outputs += 1;
                }
                inputs += 1;
                frame_id += 1;
                if !stream.needs_input() { break; }
                assert!(inputs < 48, "static bitrate change to {limit} never became idle");
            }
            assert!(outputs > 0, "no output after bitrate change to {limit}");
        }
    }

    #[test]
    fn runtime_restart_requires_an_established_chain_and_preserves_texture_fallback() {
        let mut stream = HardwareStream::default();
        let timeout = EncodeError::Encoder(EncoderError::NativeFailure(0x8007_05b4u32 as i32));
        let buffered = EncodeError::Recovery(RecoveryError::BufferedTooLong);
        assert!(!stream.can_restart_after(&timeout));
        assert!(!stream.can_restart_after(&buffered));
        assert!(stream.progress.start_recovery(false));
        assert_eq!(stream.progress.accept_output(0, Some((0, true))), Ok(true));
        assert!(stream.can_restart_after(&timeout));
        assert!(stream.can_restart_after(&buffered));
        assert!(!stream.can_restart_after(&EncodeError::Encoder(EncoderError::NativeFailure(-10))));
        assert!(!stream.can_restart_after(&EncodeError::Encoder(EncoderError::UnsupportedSize)));
    }

    #[test]
    fn backend_swap_rejects_old_inflight_keyframes() {
        let mut stream = HardwareStream::default();
        assert!(stream.progress.start_recovery(true));
        assert!(!stream.progress.accept_output(10, None).unwrap());
        stream.capture.track(10);
        stream.trailing.refresh();
        stream.restart_prediction_chain();
        assert!(!stream.needs_input());
        assert!(stream.progress.start_recovery(true));
        assert!(!stream.progress.accept_output(11, Some((10, true))).unwrap());
        assert!(!stream.progress.accept_output(12, Some((11, false))).unwrap());
        assert!(stream.progress.accept_output(13, Some((12, true))).unwrap());
    }

    #[test]
    #[ignore = "requires a Windows hardware H.264 encoder"]
    fn native_full_hd_fps_changes_and_keyframe_retry() {
        let picture = Picture { width: 1920, height: 1080, format: codec::FMT_BGRA };
        let data = Arc::new(vec![128; picture.stride() * picture.height]);
        let mut stream = HardwareStream::default();
        let mut frame_id = 0;
        for fps in [60, 120, 60] {
            let mut frames = 0;
            for _ in 0..40 {
                let frame = stream.prepare(picture, data.clone(), None, (fps, 0), frame_id, 0, frames == 0, true, rcremote::proto::VIDEO_CODEC_H264)
                    .unwrap_or_else(|error| panic!("encoder at {fps} fps: {error}"));
                let Some(frame) = frame else { continue };
                if frames == 0 {
                    assert!(frame.begin.is_keyframe(), "new encoder must start with an IDR");
                }
                frame_id += 1;
                frames += 1;
                if frames >= 4 { break; }
            }
            assert!(frames >= 4, "insufficient output at {fps} fps");
            stream.restart_prediction_chain();
            let mut recovered = false;
            for _ in 0..12 {
                if let Some(frame) = stream.prepare(picture, data.clone(), None, (fps, 0), frame_id, 0, true, true, rcremote::proto::VIDEO_CODEC_H264)
                    .unwrap_or_else(|error| panic!("keyframe recovery at {fps} fps: {error}"))
                {
                    assert!(frame.begin.is_keyframe(), "recovery must return an IDR");
                    frame_id += 1;
                    recovered = true;
                    break;
                }
            }
            assert!(recovered, "no recovery IDR at {fps} fps");
        }
    }

    #[test]
    #[ignore = "requires a Windows hardware H.264 encoder"]
    fn native_encoder_fps_change_starts_a_decodable_new_chain() {
        let picture = Picture { width: 640, height: 360, format: codec::FMT_BGRA };
        let data = Arc::new(vec![128; picture.stride() * picture.height]);
        let mut stream = HardwareStream::default();
        let mut frame_id = 0;
        for fps in [120, 60] {
            let decoder = Decoder(unsafe { rcr_mf_decoder_new(picture.width as u32, picture.height as u32) });
            assert!(!decoder.0.is_null(), "cannot create decoder");
            let mut decoded = vec![0; data.len()];
            let mut frames = 0;
            let mut decoded_frames = 0;
            for _ in 0..40 {
                let frame = stream.prepare(picture, data.clone(), None, (fps, 0), frame_id, 0, frames == 0, true, rcremote::proto::VIDEO_CODEC_H264)
                    .unwrap_or_else(|error| panic!("encoder at {fps} fps: {error}"));
                let Some(frame) = frame else { continue };
                if frames == 0 {
                    assert!(frame.begin.is_keyframe(), "new encoder must start with an IDR");
                }
                let status = unsafe {
                    rcr_mf_decoder_push(decoder.0, frame.payload.as_ptr(), frame.payload.len(),
                        decoded.as_mut_ptr(), decoded.len())
                };
                assert!(status >= 0 && status != 2, "decoder failed: {status:#x}");
                decoded_frames += usize::from(status == 1);
                frame_id += 1;
                frames += 1;
                if frames >= 6 && decoded_frames > 0 { break; }
            }
            assert!(frames >= 6 && decoded_frames > 0, "no decodable output at {fps} fps");
        }
    }
}
