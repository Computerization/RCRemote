use super::{
    control::{self, Controls},
    desktop::{self, Update},
    encoder_recovery::EncoderRecovery,
    vt, CaptureFormat, CaptureRead, Desktop, CAPTURE_IDLE_WAIT,
};
use crate::full_chroma_session::{is_full_chroma, IdrGate, IdrStatus};
use crate::tr;
use rcremote::codec::{self, FrameBegin, FrameMode};
use rcremote::proto::{
    Frame, MsgType, VIDEO_CODEC_DESKTOP, VIDEO_CODEC_EPOCH, VIDEO_CODEC_H264, VIDEO_CODEC_HEVC,
    VIDEO_CODEC_LOSSLESS, VIDEO_CODEC_RAW,
};
use rcremote::quic;
use rcremote::rate::adaptive::{Adaptation, Profile};
use rcremote::transport::ConnectAttempt;
use rcremote::util;
use std::borrow::Cow;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

pub(super) struct Encoder {
    width: u16,
    height: u16,
    frame_id: u32,
    previous: Vec<u8>,
}

// One outstanding capture per session. Do not wait seconds for an obsolete
// raw frame; if the link cannot sustain it, return to compressed tiles.
const FRAME_BUDGET: Duration = Duration::from_millis(750);
const MAX_RELAY_KEYFRAME_WAIT: Duration = Duration::from_secs(3);
const CAPTURE_FORMAT_TIMEOUT: Duration = Duration::from_millis(500);
const DATA_SAVER_VIDEO_KBPS: u32 = 950;
const BALANCED_VIDEO_KBPS: u32 = 1_900;
const TIGHT_VIDEO_CAP_KBPS: u32 = 2_000;
const WIDE_HEVC_BUDGET_KBPS: std::ops::RangeInclusive<u32> = 5_000..=10_000;
const INPUT_ADVANCE_INTERVAL: Duration = Duration::from_millis(90);
const DIRECT_HEVC_FPS: u32 = 60;
const DIRECT_FEEDBACK_CONFIRM_US: u32 = 5_000;
const RELAY_FEEDBACK_CONFIRM_US: u32 = 4_000;
const RELAY_ENCODE_LEAD: Duration = Duration::from_millis(4);

struct CaptureCadence {
    updated_at: Instant,
    credit_ns: i64,
    input_threshold_eighths: i64,
}

impl CaptureCadence {
    fn new(now: Instant, interval: Duration, full_input_credit: bool) -> Self {
        Self {
            updated_at: now,
            credit_ns: interval.as_nanos() as i64,
            input_threshold_eighths: if full_input_credit { 0 } else { 4 },
        }
    }

    fn input_ready_at(&self, interval: Duration) -> Instant {
        let minimum = interval.as_nanos() as i64 * self.input_threshold_eighths / 8;
        self.updated_at + Duration::from_nanos((minimum - self.credit_ns).max(0) as u64)
    }

    #[cfg(test)]
    fn admit(&mut self, now: Instant, interval: Duration, input: bool, recovery: bool) -> Option<bool> {
        self.reserve(now, interval, input, recovery, Duration::ZERO).map(|(advanced, _)| advanced)
    }

    // Rendering jitter can leave a frame ready just before its send slot.
    // Begin encoding during that wait and keep the original send time and debit.
    fn reserve(
        &mut self,
        now: Instant,
        interval: Duration,
        input: bool,
        recovery: bool,
        encode_lead: Duration,
    ) -> Option<(bool, Option<Instant>)> {
        let period = interval.as_nanos() as i64;
        let elapsed = now.saturating_duration_since(self.updated_at).min(interval * 2);
        self.updated_at = now;
        // Keep a quarter frame of credit for a source with jitter around 60 Hz.
        self.credit_ns = (self.credit_ns + elapsed.as_nanos() as i64).min(period + period / 4);
        // Borrow at most one frame's credit, then wait for it to be repaid.
        let minimum = if input { period * self.input_threshold_eighths / 8 } else { period };
        let lead = encode_lead.min(interval / 2);
        let delay = Duration::from_nanos((minimum - self.credit_ns).max(0) as u64);
        if !recovery && delay > lead {
            return None;
        }
        self.credit_ns -= period;
        if recovery {
            self.credit_ns = self.credit_ns.max(0);
        }
        let send_not_before = (!recovery && !delay.is_zero()).then(|| now + delay);
        Some((self.credit_ns < 0, send_not_before))
    }
}

fn priority_for_capture(pending: Option<u64>, post_ticks: u64, capture_ticks: u64) -> Option<u64> {
    pending.filter(|_| post_ticks != 0 && capture_ticks >= post_ticks)
}

fn confirmed_capture_ticks(display: u64, callback: u64, guard: u64) -> u64 {
    display.min(callback.saturating_sub(guard))
}

#[cfg(test)]
struct CadenceTrace {
    frames: Vec<CadenceDecision>,
    omitted: usize,
}

#[cfg(test)]
struct CadenceDecision {
    sequence: u64,
    capture: super::native::CaptureTiming,
    decision_ticks: u64,
    pending_before_read: Option<u64>,
    pending_at_decision: Option<u64>,
    eligible_pending: Option<u64>,
    older_feedback: bool,
    decision: Option<bool>,
    credit_ns: i64,
    recovery: bool,
    probe_side: Option<bool>,
}

#[cfg(test)]
impl CadenceTrace {
    const LIMIT: usize = 8_192;

    fn capture(&mut self, frame: CadenceDecision) {
        if self.frames.len() < Self::LIMIT {
            self.frames.push(frame);
        } else {
            self.omitted += 1;
        }
    }
}

#[cfg(test)]
impl Drop for CadenceTrace {
    fn drop(&mut self) {
        // Print outside the hot loop so a terminal or pipe cannot stall a frame.
        for frame in &self.frames {
            let decision = match frame.decision {
                None => "defer",
                Some(false) => "admit",
                Some(true) => "advance",
            };
            let right = frame.probe_side.map_or("unknown", |side| if side { "true" } else { "false" });
            eprintln!(
                "cadence-frame sequence={} capture_ticks={} display_ticks={} decision_ticks={} pending_before={} pending_at_decision={} eligible_pending={} decision={decision} credit_ns={} recovery={} right={right} overwritten={} older_feedback={}",
                frame.sequence, frame.capture.received_at, frame.capture.display_time,
                frame.decision_ticks, frame.pending_before_read.unwrap_or(0),
                frame.pending_at_decision.unwrap_or(0), frame.eligible_pending.unwrap_or(0),
                frame.credit_ns, frame.recovery,
                frame.capture.overwritten, frame.older_feedback,
            );
        }
        eprintln!("cadence-trace recorded={} omitted={}", self.frames.len(), self.omitted);
    }
}

#[derive(Clone, Copy)]
struct Encoding {
    format: CaptureFormat,
    kbps: u32,
    limit: u32,
}

#[derive(Clone, Copy)]
struct PendingRecovery {
    epoch: u32,
    frame_id: u32,
    sent_at: Instant,
    budget: Duration,
}

fn encoding(
    (width, height): (u16, u16),
    fps: u32,
    cap: u32,
    hevc: bool,
    profile: Profile,
    refined: bool,
    nv12: bool,
) -> Encoding {
    let budget = cap * 85 / 100;
    let pixels = u64::from(width) * u64::from(height);
    let pixels_per_second = pixels * u64::from(fps);
    // Match the native converter's scratch-space limit, including portrait displays.
    let refinable =
        (48..=1920).contains(&width) && (48..=1920).contains(&height) && pixels <= 1920 * 1280;
    if refined && refinable && fps <= 60 {
        let full_hd_kbps = if hevc { 24_000 } else { 32_000 };
        let percent = if profile == Profile::DataSaver {
            85
        } else {
            100
        };
        let kbps =
            (pixels_per_second * full_hd_kbps * percent / (1920 * 1080 * 60 * 100)).max(300) as u32;
        if cap == 0 || kbps <= budget {
            return Encoding {
                format: CaptureFormat::SrgbBgra,
                kbps,
                limit: budget,
            };
        }
    }
    let percent = match (nv12 && !hevc, profile) {
        (true, Profile::Balanced) => 90,
        (true, Profile::DataSaver) => 85,
        _ => 100,
    };
    let divisor = if hevc { 30_000 } else { 20_000 };
    let kbps = (pixels_per_second * percent / (divisor * 100)).clamp(300, 15_000) as u32;
    Encoding {
        format: if nv12 {
            CaptureFormat::Nv12
        } else {
            CaptureFormat::Bgra
        },
        kbps: if cap == 0 {
            kbps
        } else {
            kbps.min(budget.max(100))
        },
        limit: 0,
    }
}

fn video_cap(requested: u32, profile: Profile, hevc: bool) -> u32 {
    let ceiling = match profile {
        Profile::DataSaver => DATA_SAVER_VIDEO_KBPS,
        Profile::Balanced if hevc && requested >= *WIDE_HEVC_BUDGET_KBPS.start() => {
            *WIDE_HEVC_BUDGET_KBPS.end()
        }
        Profile::Balanced => BALANCED_VIDEO_KBPS,
        Profile::Sharp => return requested,
    };
    if requested == 0 { ceiling } else { requested.min(ceiling) }
}

fn faster_capture_route(direct: bool, cap: u32) -> bool {
    direct || (1..=TIGHT_VIDEO_CAP_KBPS).contains(&cap)
}

fn capped_video(mut video: Encoding, cap: u32, wide_hevc: bool) -> Encoding {
    if wide_hevc && video.format == CaptureFormat::Nv12 {
        video.kbps = cap * 85 / 100;
    }
    if (1..=TIGHT_VIDEO_CAP_KBPS).contains(&cap) || wide_hevc && video.format == CaptureFormat::Nv12 {
        // Leave room for frame headers and QUIC overhead. The hardware
        // average alone can overshoot this ceiling on dense motion.
        video.limit = (cap * 9 / 10).max(1);
        video.kbps = video.kbps.min(video.limit);
    }
    video
}

fn budgeted_fps((width, height): (u16, u16), requested: u32, cap: u32) -> u32 {
    let pixels = u64::from(width) * u64::from(height);
    let supported = (u64::from(cap) * 85 / 100 * 20_000 / pixels).max(12) as u32;
    if requested <= supported {
        return requested;
    }
    [120, 90, 60, 45, 30, 24, 20, 15, 12]
        .into_iter()
        .find(|&fps| fps <= supported)
        .unwrap_or(12)
}

fn direct_bitrate(kbps: u32, fps: u32, pressure_fps: u32, profile: Profile) -> u32 {
    let percent = match profile {
        Profile::Balanced => 80,
        Profile::DataSaver => 55,
        Profile::Sharp => 100,
    };
    let bitrate_cadence = if pressure_fps == 0 { fps } else { fps.min(pressure_fps) };
    // Lower the bitrate in proportion to the pressure stage while keeping
    // the actual cadence fixed.
    let bits = u64::from(kbps) * percent * u64::from(bitrate_cadence);
    ((bits / (100 * u64::from(fps))) as u32).max(kbps.min(100))
}

fn wire_time(bytes: usize, kbps: u32) -> Duration {
    Duration::from_micros((bytes as u64 * 8_000).div_ceil(u64::from(kbps)))
}

/// A hardware H.264 session can exceed its configured data rate on a dense
/// desktop. Pace capture before encoding so unsent inputs cannot leave holes
/// in the controller's prediction chain.
#[derive(Default)]
struct H264Pacer {
    kbps: u32,
    ready: Option<Instant>,
}

impl H264Pacer {
    fn configure(&mut self, codec: u8, cap: u32) {
        let target = if codec == VIDEO_CODEC_H264 && (1..=TIGHT_VIDEO_CAP_KBPS).contains(&cap) {
            (cap * 9 / 10).max(1)
        } else {
            0
        };
        if self.kbps != target {
            self.kbps = target;
            self.ready = None;
        }
    }

    fn sent(&mut self, now: Instant, bytes: usize, interval: Duration, keyframe: bool) {
        if self.kbps == 0 {
            return;
        }
        let wire = wire_time(bytes, self.kbps);
        // Let recovery pictures through immediately and bound the pause
        // before the next prediction. The media budget leaves headroom
        // for occasional recovery pictures and headers.
        let wire = if keyframe { wire.min(interval * 2) } else { wire };
        let earliest = now.checked_sub(interval).unwrap_or(now);
        let previous = self.ready.unwrap_or(earliest).max(earliest);
        self.ready = Some(previous + wire);
    }
}

fn fallback(
    state: &Controls,
    writer: &std::sync::Mutex<rcremote::net::ConnWriter>,
    failed: u8,
    revision: u64,
) -> Result<(), String> {
    let mut selection = state.selection.lock().unwrap();
    if selection.revision == revision
        && state
            .codec
            .compare_exchange(
                failed,
                VIDEO_CODEC_DESKTOP,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    {
        selection.revision = selection.revision.wrapping_add(1);
        state.keyframe.store(true, Ordering::Release);
        writer
            .lock()
            .unwrap()
            .send(&Frame::new(
                MsgType::VideoCodec,
                selection.request,
                vec![VIDEO_CODEC_DESKTOP],
            ))
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

impl Encoder {
    pub(super) fn new(width: u16, height: u16) -> Self {
        Self {
            width,
            height,
            frame_id: 1,
            previous: Vec::new(),
        }
    }

    pub(super) fn run(
        mut self,
        video_sender: &quic::video::Sender,
        desktop: &mut impl Desktop,
        state: &Controls,
        attempt: &ConnectAttempt,
        writer: &std::sync::Mutex<rcremote::net::ConnWriter>,
    ) -> Result<(), String> {
        let mut pixels = Vec::new();
        let mut surface = None;
        let mut hardware = None;
        let mut full_chroma = crate::full_chroma_session::Encoder::default();
        let mut idr_gate = IdrGate::default();
        let mut active = VIDEO_CODEC_DESKTOP;
        let mut next_slot = Instant::now();
        let mut previous_interval = Duration::ZERO;
        let mut pending_pixels = false;
        let mut sent_frame = false;
        let mut needs_keyframe = true;
        let mut pending_recovery = None::<PendingRecovery>;
        let mut retry_wait = None;
        let mut encoder_recovery = EncoderRecovery::default();
        let mut last_sent_surface = None;
        #[cfg(test)]
        let immediate_static_retry = std::env::var_os("RCR_LATENCY_STATIC_RETRY_BASELINE").is_none();
        #[cfg(not(test))]
        let immediate_static_retry = true;
        let overlap_recovery = !cfg!(test) || std::env::var_os("RCR_LATENCY_SYNC_RECOVERY").is_none();
        #[cfg(test)]
        let earlier_relay_overlap = std::env::var_os("RCR_LATENCY_RELAY_OVERLAP_BASELINE").is_none();
        #[cfg(not(test))]
        let earlier_relay_overlap = true;
        #[cfg(test)]
        let retry_experiment = std::env::var("RCR_LATENCY_RECOVERY_RETRY").ok();
        #[cfg(test)]
        let restart_after_timeout = std::env::var_os("RCR_LATENCY_VT_TIMEOUT_BASELINE").is_none();
        #[cfg(not(test))]
        let restart_after_timeout = true;
        let mut started = Instant::now();
        let mut epoch = 1u32;
        let mut active_revision = 0;
        let mut epoch_pending = false;
        let mut announce_epoch = false;
        let mut applied_mode = None;
        writer
            .lock()
            .unwrap()
            .send(&Frame::new(
                MsgType::VideoCodec,
                0,
                vec![VIDEO_CODEC_EPOCH, 0],
            ))
            .map_err(|error| error.to_string())?;
        let mut capture = (control::MAX_FPS, CaptureFormat::Bgra, false);
        let mut capture_ready = true;
        let mut allow_nv12 = desktop.supports_capture_formats();
        let mut allow_refined = allow_nv12 && cfg!(target_arch = "aarch64");
        let mut hardware_limit = 0;
        let mut last_lossless = None::<(Instant, usize)>;
        let mut h264_pacer = H264Pacer::default();
        #[cfg(test)]
        let h264_pacing_enabled = std::env::var_os("RCR_LATENCY_UNPACED_H264").is_none();
        #[cfg(test)]
        let h264_input_priority = std::env::var_os("RCR_LATENCY_H264_NO_PRIORITY").is_none();
        #[cfg(test)]
        let legacy_pace_poll = std::env::var_os("RCR_LATENCY_H264_PACE_POLL").is_some();
        #[cfg(not(test))]
        let h264_input_priority = true;
        let mut last_advance = None::<Instant>;
        #[cfg(test)]
        let mut allow_faster_capture = std::env::var_os("RCR_LATENCY_HEVC_CAPTURE_CLOCK").is_some();
        #[cfg(not(test))]
        let mut allow_faster_capture = cfg!(target_arch = "aarch64");
        #[cfg(test)]
        let relay_clock_override = std::env::var("RCR_LATENCY_HEVC_RELAY_CLOCK").ok();
        #[cfg(test)]
        let clock_input = std::env::var_os("RCR_LATENCY_HEVC_CLOCK_NO_INPUT").is_none();
        #[cfg(not(test))]
        let clock_input = true;
        #[cfg(test)]
        let full_input_credit = std::env::var_os("RCR_LATENCY_FULL_INPUT_CREDIT").is_some();
        #[cfg(not(test))]
        let full_input_credit = false;
        #[cfg(test)]
        let earlier_feedback = std::env::var_os("RCR_LATENCY_FEEDBACK_SLACK").is_some();
        #[cfg(test)]
        let test_refined_capture = std::env::var_os("RCR_LATENCY_REFINED_CAPTURE").is_some();
        #[cfg(test)]
        let test_h264_clock = std::env::var_os("RCR_LATENCY_H264_CAPTURE_CLOCK").is_some();
        #[cfg(not(test))]
        let test_refined_capture = false;
        #[cfg(test)]
        let test_capture_rate = desktop.test_capture_rate();
        #[cfg(not(test))]
        let test_capture_rate: Option<u32> = None;
        let mut capture_cadence = None::<CaptureCadence>;
        #[cfg(test)]
        let use_feedback_history = std::env::var_os("RCR_LATENCY_FEEDBACK_HISTORY").is_some();
        #[cfg(not(test))]
        let use_feedback_history = true;
        let mut feedback_history_enabled = false;
        #[cfg(test)]
        let retain_early_feedback = std::env::var_os("RCR_LATENCY_RETAIN_EARLY_FEEDBACK").is_some();
        #[cfg(not(test))]
        let retain_early_feedback = false;
        #[cfg(test)]
        let encode_feedback_early = std::env::var_os("RCR_LATENCY_ENCODE_FEEDBACK_EARLY").is_some();
        #[cfg(not(test))]
        let encode_feedback_early = false;
        let mut early_feedback_ready_at = None::<Instant>;
        #[cfg(test)]
        let mut cadence_trace = std::env::var_os("RCR_LATENCY_TRACE_CADENCE").map(|_| CadenceTrace {
            frames: Vec::with_capacity(CadenceTrace::LIMIT),
            omitted: 0,
        });
        #[cfg(not(test))]
        let h264_pacing_enabled = true;
        let policy = &state.quality.policy;
        let mut adaptation = Adaptation::default();
        let mut pressure = (Instant::now(), 0u64, 0u64, 0u64);
        let mut pressure_settings = None;
        let route = if state.direct { "direct" } else { "relay" };
        let feedback_guard = super::native::host_time_interval_ticks(if state.direct {
            DIRECT_FEEDBACK_CONFIRM_US
        } else {
            RELAY_FEEDBACK_CONFIRM_US
        });
        let mut last_video_settings = None;
        let mut report_at = Instant::now();
        let mut sent_count = 0u32;
        let mut sent_keys = 0u32;
        let mut sent_bytes = 0usize;
        let mut dropped_count = 0u32;
        let mut queue_max = Duration::ZERO;
        let mut ack_max = Duration::ZERO;
        let mut overlapped_recoveries = 0u32;
        #[cfg(test)]
        let coalesce_peer_requests = std::env::var_os("RCR_LATENCY_DUPLICATE_RECOVERY_BASELINE").is_none();
        #[cfg(not(test))]
        let coalesce_peer_requests = true;
        #[cfg(test)]
        let duplicate_recovery_probe = std::env::var_os("RCR_LATENCY_DUPLICATE_RECOVERY").is_some();
        let mut recovery_gate_max = Duration::ZERO;
        #[cfg(test)]
        let mut recovery_received_at = None;
        #[cfg(test)]
        let enable_key_promotion = std::env::var_os("RCR_LATENCY_KEY_PROMOTION_BASELINE").is_none();
        #[cfg(not(test))]
        let enable_key_promotion = true;
        #[cfg(test)]
        let wake_paced_recovery = std::env::var_os("RCR_LATENCY_PACED_RECOVERY_BASELINE").is_none();
        #[cfg(not(test))]
        let wake_paced_recovery = true;
        while !state.done.load(Ordering::Acquire) && !attempt.is_cancelled() {
            let pacing_revision = state.pacing_revision();
            let requested = state.requested.lock().unwrap().take();
            if let Some(mode) = requested {
                if (mode.0, mode.1) != desktop.dimensions() && desktop.modes().contains(&mode) {
                    match desktop.resize(mode) {
                        Ok(()) => {
                            // A fresh epoch isolates late QUIC packets and invalidates the old
                            // delta baseline without reconnecting or restarting the input sink.
                            let (w, h) = desktop.dimensions();
                            epoch_pending = true;
                            self = Self::new(w, h);
                            pixels.clear();
                            surface = None;
                            hardware = None;
                            pending_pixels = false;
                            sent_frame = false;
                            started = Instant::now();
                            next_slot = started;
                            applied_mode = Some(crate::display::Resolution(w, h));
                        }
                        Err(err) => rcremote::warn2!("[mac-host] resize rejected: {err}"),
                    }
                }
            }
            let now = Instant::now();
            let (selection, mode) = {
                let selection = state.selection.lock().unwrap();
                (*selection, state.codec.load(Ordering::Acquire))
            };
            let hevc = mode == VIDEO_CODEC_HEVC;
            let vt_mode = mode == VIDEO_CODEC_H264 || hevc;
            let full_chroma_mode = is_full_chroma(mode);
            let codec = match mode {
                VIDEO_CODEC_HEVC => "hevc",
                VIDEO_CODEC_H264 => "h264",
                VIDEO_CODEC_RAW => "raw",
                VIDEO_CODEC_LOSSLESS => "lossless",
                _ => "desktop",
            };
            let requested_cap = state.kbps.load(Ordering::Relaxed);
            let profile = state.profile();
            let cap = if vt_mode { video_cap(requested_cap, profile, hevc) } else { requested_cap };
            let size = (self.width, self.height);
            let wide_hevc = hevc
                && allow_nv12
                && u32::from(size.0) * u32::from(size.1) <= 1920 * 1280
                && WIDE_HEVC_BUDGET_KBPS.contains(&cap);
            let requested_fps = state.fps.load(Ordering::Relaxed);
            let capture_wake = state.capture_wake.is_some() && (state.direct || vt_mode);
            let tight_timer_hevc = cfg!(target_arch = "aarch64")
                && !state.direct && !capture_wake && hevc && requested_fps <= DIRECT_HEVC_FPS
                && u32::from(size.0) * u32::from(size.1) <= 1920 * 1280
                && (1..=TIGHT_VIDEO_CAP_KBPS).contains(&cap);
            let adaptive = (vt_mode && (state.direct || cap != 0)).then_some(profile);
            // On a direct connection a bitrate cap is a byte budget. Retain
            // the requested temporal cadence and reduce bits per frame first.
            // With an explicit HEVC budget, start at the requested motion rate
            // and let measured relay pressure select a lower stage.
            // The timer fallback still has native HEVC rate control. Apply
            // the configured limit to the encoder and adapt FPS to observed
            // pressure, rather than applying the legacy bit-per-pixel floor.
            let initial_pressure_budget = if state.direct || wide_hevc || tight_timer_hevc { 0 } else { cap };
            adaptation.configure(policy, adaptive, initial_pressure_budget);
            if pressure_settings != Some((mode, adaptive, cap)) {
                pressure_settings = Some((mode, adaptive, cap));
                pressure = (now, 0, 0, 0);
            } else if adaptive.is_some()
                && now.duration_since(pressure.0) >= Duration::from_millis(policy.sample_ms)
            {
                let percent = (pressure.2 * 100).checked_div(pressure.1).unwrap_or(0) as u32;
                adaptation.observe(policy, percent, pressure.3);
                pressure = (now, 0, 0, 0);
            }
            let limit = adaptation.stage(policy).max_fps;
            h264_pacer.configure(mode, if h264_pacing_enabled { cap } else { 0 });
            // A tight byte budget on a native video session should lower bits
            // per frame without adding a second wait for visible input feedback.
            let fps = if !state.direct && ((capture_wake && wide_hevc) || tight_timer_hevc) {
                if limit == 0 { requested_fps } else { requested_fps.min(limit) }
            } else if !state.direct && adaptive.is_some() && !(capture_wake && cap <= TIGHT_VIDEO_CAP_KBPS) {
                budgeted_fps(
                    size,
                    if limit == 0 {
                        requested_fps
                    } else {
                        requested_fps.min(limit)
                    },
                    cap,
                )
            } else {
                requested_fps
            };
            let test_hevc_budget = wide_hevc || (hevc && (1..=TIGHT_VIDEO_CAP_KBPS).contains(&cap));
            let force_refined = test_refined_capture && test_hevc_budget && allow_refined && fps <= DIRECT_HEVC_FPS;
            let video = if force_refined {
                Encoding {
                    format: CaptureFormat::SrgbBgra,
                    kbps: cap * 85 / 100,
                    limit: cap * 9 / 10,
                }
            } else if vt_mode {
                let refined = allow_refined && !wide_hevc && (!state.direct || profile == Profile::Sharp);
                let mut video = capped_video(
                    encoding(size, fps, cap, hevc, profile, refined, allow_nv12),
                    cap,
                    wide_hevc,
                );
                if state.direct && !(1..=TIGHT_VIDEO_CAP_KBPS).contains(&cap) {
                    // An explicit HEVC cap already includes protocol headroom.
                    let bitrate_profile = if wide_hevc { Profile::Sharp } else { profile };
                    video.kbps = direct_bitrate(video.kbps, fps, limit, bitrate_profile);
                }
                video
            } else {
                Encoding {
                    format: CaptureFormat::Bgra,
                    kbps: 0,
                    limit: 0,
                }
            };
            let clock_codec = hevc && ((1..=TIGHT_VIDEO_CAP_KBPS).contains(&cap) || wide_hevc);
            #[cfg(test)]
            let clock_codec = clock_codec || (test_h264_clock && mode == VIDEO_CODEC_H264
                && state.direct && WIDE_HEVC_BUDGET_KBPS.contains(&cap));
            let route_supports_faster_capture = faster_capture_route(state.direct, cap);
            #[cfg(test)]
            let route_supports_faster_capture = state.direct || match relay_clock_override.as_deref() {
                Some("legacy") => false,
                Some("1") => true,
                _ => route_supports_faster_capture,
            };
            let faster_capture = allow_faster_capture
                && route_supports_faster_capture
                && capture_wake
                && clock_codec
                && fps == DIRECT_HEVC_FPS
                && u32::from(size.0) * u32::from(size.1) <= 1920 * 1280
                && (video.format == CaptureFormat::Nv12 || force_refined);
            let capture_fps = if faster_capture { test_capture_rate.unwrap_or(fps * 2) } else { fps };
            let fast_relay = faster_capture && !state.direct && hevc;
            let input_priority = (h264_input_priority && h264_pacer.kbps != 0)
                || (faster_capture && clock_input);
            if state.input_priority.configure(input_priority) {
                last_advance = None;
            }
            let settings = (mode, size, video.format, requested_fps, fps, capture_fps, cap, video.kbps);
            if last_video_settings != Some(settings) {
                last_video_settings = Some(settings);
                let (width, height) = size;
                rcremote::info!(
                    "[mac-host] settings route={route} codec={codec} {width}x{height} source={:?} requested_fps={requested_fps} capture_fps={capture_fps} cap_kbps={cap} encoder_kbps={}",
                    video.format, video.kbps,
                );
            }
            if now.saturating_duration_since(report_at) >= Duration::from_secs(2) {
                if sent_count != 0 || dropped_count != 0 {
                    let elapsed = now.duration_since(report_at);
                    rcremote::info!(
                        "[mac-host] video route={route} codec={codec} window_ms={} fps={:.1} frames={sent_count} keyframes={sent_keys} kbps={} dropped={dropped_count} queue_max_ms={:.1} key_ack_max_ms={:.1} overlapped_recoveries={overlapped_recoveries} recovery_gate_max_ms={:.1} rtt_ms={}",
                        elapsed.as_millis(), f64::from(sent_count) / elapsed.as_secs_f64(),
                        sent_bytes as u128 * 8 / elapsed.as_millis(), queue_max.as_secs_f64() * 1000.0,
                        ack_max.as_secs_f64() * 1000.0, recovery_gate_max.as_secs_f64() * 1000.0,
                        video_sender.rtt().as_millis(),
                    );
                }
                report_at = now;
                sent_count = 0;
                sent_keys = 0;
                sent_bytes = 0;
                dropped_count = 0;
                queue_max = Duration::ZERO;
                ack_max = Duration::ZERO;
                overlapped_recoveries = 0;
                recovery_gate_max = Duration::ZERO;
            }
            let format_changed = capture.1 != video.format;
            if capture != (capture_fps, video.format, fast_relay) {
                match desktop.configure_capture(capture_fps, video.format, fast_relay) {
                    Ok(()) => {
                        capture = (capture_fps, video.format, fast_relay);
                        capture_ready = true;
                    }
                    Err(error) if faster_capture => {
                        rcremote::warn2!("[mac-host] faster capture unavailable: {error}");
                        allow_faster_capture = false;
                        continue;
                    }
                    Err(error) if format_changed && video.format != CaptureFormat::Bgra => {
                        rcremote::warn2!("[mac-host] capture format unavailable: {error}");
                        if video.format == CaptureFormat::SrgbBgra {
                            allow_refined = false;
                        } else {
                            allow_nv12 = false;
                        }
                        continue;
                    }
                    Err(error) if format_changed => return Err(error),
                    Err(error) => {
                        rcremote::warn2!("[mac-host] capture FPS update rejected: {error}");
                        capture.0 = capture_fps;
                        capture_ready = false;
                    }
                }
            }
            let capture_driven = capture_ready && capture_wake && !full_chroma_mode;
            let interval = Duration::from_secs(1) / fps;
            if !faster_capture || !capture_driven {
                capture_cadence = None;
                early_feedback_ready_at = None;
            }
            let feedback_enabled = use_feedback_history && hevc && faster_capture && capture_driven && clock_input;
            if feedback_enabled != feedback_history_enabled {
                state.feedback_history.lock().unwrap().configure(feedback_enabled);
                feedback_history_enabled = feedback_enabled;
            }
            if interval != previous_interval {
                early_feedback_ready_at = None;
                previous_interval = interval;
                next_slot = now;
            }
            let selection_changed = mode != active || selection.revision != active_revision;
            let reset = selection_changed || format_changed || hardware_limit != video.limit;
            // ScreenCaptureKit drives native video. Keep the sender timer for
            // relay desktop updates and rejected capture configurations.
            let recovery_due = hevc && wake_paced_recovery && (
                needs_keyframe
                    || state.keyframe.load(Ordering::Acquire)
                    || state.peer_keyframe_requested.load(Ordering::Acquire)
            );
            let mut send_at = if capture_driven || recovery_due {
                now
            } else {
                next_slot.checked_sub(interval / 8).unwrap_or(next_slot)
            };
            if let Some((at, bytes)) = last_lossless.filter(|_| cap != 0) {
                send_at = send_at.max(at + wire_time(bytes, cap));
            }
            let idr_status = if full_chroma_mode && !reset && !epoch_pending {
                idr_gate.poll(video_sender, epoch, now)
            } else {
                IdrStatus::Ready
            };
            let failed = if full_chroma_mode {
                idr_status == IdrStatus::Recover
            } else if let Some(pending) = pending_recovery {
                let (confirmed, failed) = video_sender.take_frame_status(pending.epoch);
                if confirmed == Some(pending.frame_id) {
                    encoder_recovery.keyframe_confirmed(pending.epoch, pending.frame_id);
                    pending_recovery = None;
                    false
                } else if failed == Some(pending.frame_id) || pending.sent_at.elapsed() >= pending.budget {
                    pending_recovery = None;
                    true
                } else {
                    false
                }
            } else {
                video_sender.needs_keyframe()
            };
            if failed {
                dropped_count += 1;
                if state.direct && adaptive.is_some() {
                    pressure.2 += 1;
                }
                state.keyframe.store(true, Ordering::Release);
            }
            let h264_due = h264_pacer.ready.filter(|_| {
                !needs_keyframe && !state.keyframe.load(Ordering::Acquire)
                    && !state.peer_keyframe_requested.load(Ordering::Acquire)
            });
            let pending_input = state.input_priority.pending();
            // A discrete input or a substantial pointer move can borrow a
            // frame slot. Sending it advances the same byte budget, so
            // subsequent animation repays the time used by the early frame.
            let advance = pending_input.is_some() && h264_due.is_some_and(|due| due > now)
                && last_advance.is_none_or(|previous| now.duration_since(previous) >= INPUT_ADVANCE_INTERVAL);
            if let Some(due) = h264_due.filter(|_| !advance) {
                send_at = send_at.max(due);
            }
            if let Some(wait) = send_at
                .checked_duration_since(Instant::now())
                .filter(|_| !epoch_pending && !reset)
            {
                // ScreenCaptureKit retains the newest frame while the sender is paced.
                if h264_due.is_some() {
                    #[cfg(test)]
                    if legacy_pace_poll {
                        thread::sleep(wait.min(Duration::from_millis(3)));
                        continue;
                    }
                    // Input, configuration changes and recovery requests wake the sender.
                    // Recheck asynchronous transport failures at least once per frame.
                    state.wait_while_paced(pacing_revision, wait.min(interval).min(super::POLL));
                } else if hevc && wake_paced_recovery {
                    // A peer requesting a new decoding baseline can wake the
                    // timer-driven path as well as the native capture path.
                    state.wait_while_paced(pacing_revision, wait.min(super::POLL));
                } else {
                    thread::sleep(wait.min(super::POLL));
                }
                continue;
            }

            let forced = state.keyframe.swap(false, Ordering::AcqRel);
            let requested_by_peer = state.peer_keyframe_requested.swap(false, Ordering::AcqRel);
            #[cfg(test)]
            if requested_by_peer {
                recovery_received_at = *state.peer_keyframe_received.lock().unwrap();
            }
            let forced = forced || requested_by_peer;
            needs_keyframe |= forced;
            epoch_pending |= reset;
            if epoch_pending {
                epoch_pending = false;
                announce_epoch = true;
                pending_recovery = None;
                idr_gate = IdrGate::default();
                full_chroma = crate::full_chroma_session::Encoder::default();
                capture_cadence = None;
                early_feedback_ready_at = None;
                epoch = epoch.wrapping_add(1).max(1);
                desktop.refresh();
                surface = None;
                pending_pixels = false;
                hardware = None;
                hardware_limit = video.limit;
                sent_frame = false;
                needs_keyframe = true;
                retry_wait = None;
                encoder_recovery.reset_epoch();
                if feedback_history_enabled {
                    state.feedback_history.lock().unwrap().configure(true);
                }
                last_sent_surface = None;
                started = Instant::now();
                active = mode;
                active_revision = selection.revision;
                if reset {
                    last_lossless = None;
                }
                if vt_mode {
                    // Do not retain two CPU canvases while encoding surfaces.
                    pixels = Vec::new();
                    self.previous = Vec::new();
                }
            }
            if idr_status == IdrStatus::Wait && !forced {
                // ScreenCaptureKit retains the newest picture while we wait.
                thread::sleep(Duration::from_millis(5));
                continue;
            }
            if forced && (capture_driven || vt_mode && surface.is_none()) {
                desktop.refresh();
            }
            if vt_mode {
                let wait = retry_wait.unwrap_or_else(|| {
                    if pending_recovery.is_some() { interval.min(CAPTURE_IDLE_WAIT) } else { CAPTURE_IDLE_WAIT }
                });
                #[cfg(test)]
                let wait = match retry_experiment.as_deref() {
                    Some("baseline") => CAPTURE_IDLE_WAIT,
                    Some("one-frame") if retry_wait.is_some() => interval.min(CAPTURE_IDLE_WAIT),
                    _ => wait,
                };
                // Prefer a newer surface until the retained input frame can use its slot.
                let wait = early_feedback_ready_at.map_or(wait, |ready| {
                    wait.min(ready.saturating_duration_since(Instant::now()))
                });
                match desktop.read_surface(wait)? {
                    CaptureRead::Frame(latest) => {
                        surface = Some(latest);
                        pending_pixels = true;
                    }
                    CaptureRead::Idle if retry_wait.is_some() => {
                        // Prefer a fresh frame until the retry deadline, then
                        // ask capture to return its most recent surface.
                        desktop.refresh();
                        continue;
                    }
                    CaptureRead::Idle => {}
                    CaptureRead::Interrupted => continue,
                }
            } else {
                let len = usize::from(self.width) * usize::from(self.height) * 4;
                pixels.resize(len, 0);
                self.previous.resize(len, 0);
                match desktop.read(&mut pixels)? {
                    CaptureRead::Frame(()) => pending_pixels = true,
                    CaptureRead::Idle => {}
                    CaptureRead::Interrupted => continue,
                }
            }
            if !pending_pixels && !sent_frame {
                if vt_mode
                    && video.format != CaptureFormat::Bgra
                    && started.elapsed() >= CAPTURE_FORMAT_TIMEOUT
                {
                    if faster_capture {
                        rcremote::warn2!("[mac-host] faster capture delivered no frames; reverting to {fps} FPS");
                        allow_faster_capture = false;
                        started = Instant::now();
                    } else if video.format == CaptureFormat::SrgbBgra {
                        allow_refined = false;
                    } else {
                        allow_nv12 = false;
                    }
                    continue;
                }
                if started.elapsed() > Duration::from_secs(5) {
                    if vt_mode {
                        fallback(state, writer, mode, selection.revision)?;
                        continue;
                    }
                    return Err(tr!(
                        "未收到 Mac 屏幕画面。",
                        "No frames arrived from the Mac display."
                    )
                    .into());
                }
                continue;
            }
            if hevc && coalesce_peer_requests {
                // A request arriving during capture can use this surface.
                let requested_by_peer = state.peer_keyframe_requested.swap(false, Ordering::AcqRel);
                #[cfg(test)]
                if requested_by_peer {
                    recovery_received_at = *state.peer_keyframe_received.lock().unwrap();
                }
                needs_keyframe |= requested_by_peer;
            }
            let mut recovery = needs_keyframe;
            let mut promoted_recovery = false;
            if !pending_pixels && !recovery {
                continue;
            }
            let now = Instant::now();
            #[cfg(test)]
            let pending_before_read = pending_input;
            let capture_ticks = (faster_capture && capture_driven).then(|| desktop.captured_display_ticks()).flatten();
            let verified_ticks = capture_ticks.map(|display| {
                if hevc {
                    if let Some(callback) = desktop.captured_callback_ticks() {
                        return confirmed_capture_ticks(display, callback, feedback_guard);
                    }
                }
                display
            });
            let eligible_ticks = if state.direct { capture_ticks } else { verified_ticks };
            let (pending_input, retire_input) = if let (Some(post_ticks), Some(eligible), Some(verified)) =
                (&state.input_priority_ticks, eligible_ticks, verified_ticks)
            {
                // Allow early feedback on direct connections, but keep the input pending
                // until a surface is likely to show it. Relay borrows through the same guard.
                let pending = state.input_priority.pending();
                let posted = post_ticks.load(Ordering::Relaxed);
                (priority_for_capture(pending, posted, eligible), priority_for_capture(pending, posted, verified))
            } else {
                (pending_input, pending_input)
            };
            let feedback_ticks = verified_ticks.filter(|_| feedback_history_enabled && pending_pixels);
            let older_feedback = pending_input.is_none() && feedback_history_enabled && pending_pixels
                && eligible_ticks.is_some_and(|ticks| state.feedback_history.lock().unwrap().represented_by(ticks));
            let (_hevc_advance, send_not_before) = if faster_capture && capture_driven {
                let cadence = capture_cadence.get_or_insert_with(|| {
                    let cadence = CaptureCadence::new(now, interval, full_input_credit);
                    #[cfg(test)]
                    if hevc && earlier_feedback && !full_input_credit {
                        return CaptureCadence { input_threshold_eighths: 3, ..cadence };
                    }
                    cadence
                });
                let input_feedback = pending_input.is_some() || older_feedback;
                let lead = if hevc && input_feedback && encode_feedback_early {
                    interval / 2
                } else if fast_relay {
                    RELAY_ENCODE_LEAD
                } else {
                    Duration::ZERO
                };
                let decision = cadence.reserve(now, interval, input_feedback, recovery, lead);
                #[cfg(test)]
                if let Some(trace) = cadence_trace.as_mut() {
                    if let (Some(pixel), Some((_, timing))) = (surface.as_ref(), desktop.measurement()) {
                        trace.capture(CadenceDecision {
                            sequence: pixel.1,
                            capture: timing,
                            decision_ticks: unsafe { super::latency_test::mach_absolute_time() },
                            pending_before_read,
                            pending_at_decision: state.input_priority.pending(),
                            eligible_pending: pending_input,
                            older_feedback,
                            decision: decision.map(|(advanced, _)| advanced),
                            credit_ns: cadence.credit_ns,
                            recovery,
                            probe_side: desktop.captured_input_probe_side(),
                        });
                    }
                }
                let Some(admission) = decision else {
                    if retain_early_feedback && hevc && input_feedback && pending_pixels {
                        early_feedback_ready_at = Some(cadence.input_ready_at(interval));
                    } else {
                        early_feedback_ready_at = None;
                        pending_pixels = false;
                        surface = None;
                    }
                    continue;
                };
                early_feedback_ready_at = None;
                admission
            } else {
                (false, None)
            };
            let h264_advance = advance && h264_due.is_some_and(|due| now < due);
            #[cfg(test)]
            let input_advance = h264_advance || _hevc_advance;
            if let Some(input_generation) = retire_input.filter(|_| pending_pixels) {
                state.input_priority.acknowledge(input_generation);
                if h264_advance {
                    last_advance = Some(now);
                }
            }
            if !capture_driven {
                next_slot = (next_slot + interval).max(now + interval * 3 / 4);
            }
            #[cfg(test)]
            let measurement = desktop.measurement().filter(|_| vt_mode);
            #[cfg(test)]
            let capture_to_encode_us = measurement.and_then(|(_, timing)| {
                super::native::CaptureTiming::timestamp_age_us(timing.received_at)
            });
            #[cfg(test)]
            let mut encode_time = Duration::ZERO;
            #[cfg(test)]
            let mut frame_check_wait = Duration::ZERO;
            let captured_sequence = surface.as_ref().filter(|_| vt_mode).map(|surface| surface.1);
            #[cfg(test)]
            if duplicate_recovery_probe && hevc && recovery && sent_frame {
                // Give the loopback controller a repeatable window for a
                // second request while this recovery is still being prepared.
                thread::sleep(Duration::from_millis(40));
            }
            let update = if full_chroma_mode {
                let source = if pending_pixels { &pixels } else { &self.previous };
                let encoded = desktop.encode_with_frame_check(|| full_chroma.encode(
                    mode, [self.width.into(), self.height.into()], fps, cap, source,
                    recovery, self.frame_id, 0,
                ))?;
                match encoded {
                    Ok(encoded) => Update { begin: encoded.begin, tiles: Vec::new(), payload: Cow::Owned(encoded.bytes) },
                    Err(error) => {
                        rcremote::warn2!("[mac-host] full_chroma_encode_failed: {error}");
                        full_chroma = crate::full_chroma_session::Encoder::default();
                        fallback(state, writer, mode, selection.revision)?;
                        continue;
                    }
                }
            } else if vt_mode {
                let Some(pixel) = surface.as_ref() else {
                    state.keyframe.store(true, Ordering::Release);
                    continue;
                };
                let mut encode = || {
                    if hardware.is_none() {
                        hardware = Some(vt::Encoder::with_video_codec(
                            size,
                            mode,
                            video.format,
                            video.limit,
                        )?);
                    }
                    let encoder = hardware.as_mut().unwrap();
                    #[cfg(test)]
                    if recovery && sent_frame && hevc && video.format == CaptureFormat::Nv12 {
                        if let Some(faults) = desktop.encoder_timeout_injection()
                            .filter(|faults| faults.remaining.load(Ordering::Acquire) != 0)
                        {
                            encoder.timeout_next_for_test();
                            faults.started.store(true, Ordering::Release);
                            let result = encoder.encode_capture(pixel.0, pixel.1, fps, video.kbps, recovery);
                            if let Err(error) = &result {
                                if error.is_timeout() {
                                    faults.deadline_ms.fetch_add(error.output_deadline_ms(), Ordering::Relaxed);
                                    faults.remaining.fetch_sub(1, Ordering::AcqRel);
                                }
                            }
                            return result;
                        }
                    }
                    #[cfg(test)]
                    let prepared_probe = desktop.prepared_recovery_probe();
                    #[cfg(test)]
                    let probe_enabled = prepared_probe.is_some();
                    #[cfg(not(test))]
                    let probe_enabled = false;
                    if hevc && sent_frame && !recovery && (enable_key_promotion || probe_enabled) {
                        encoder.encode_capture_with_recovery(pixel.0, pixel.1, fps, video.kbps, || {
                            #[cfg(test)]
                            if prepared_probe.is_some_and(|probe| probe.enter()) {
                                let deadline = Instant::now() + Duration::from_secs(1);
                                loop {
                                    let revision = state.pacing_revision();
                                    let remaining = deadline.saturating_duration_since(Instant::now());
                                    if state.peer_keyframe_requested.load(Ordering::Acquire)
                                        || remaining.is_zero() || state.done.load(Ordering::Acquire) {
                                        break;
                                    }
                                    state.wait_while_paced(revision, remaining);
                                }
                            }
                            promoted_recovery = enable_key_promotion
                                && state.peer_keyframe_requested.load(Ordering::Acquire)
                                && state.peer_keyframe_requested.swap(false, Ordering::AcqRel);
                            #[cfg(test)]
                            if promoted_recovery {
                                recovery_received_at = *state.peer_keyframe_received.lock().unwrap();
                            }
                            promoted_recovery
                        })
                    } else {
                        encoder.encode_capture(pixel.0, pixel.1, fps, video.kbps, recovery)
                    }
                };
                let result = desktop.encode_with_frame_check(|| {
                    #[cfg(test)]
                    if recovery && sent_frame && retry_wait.is_none()
                        && measurement.is_some() && retry_experiment.is_some()
                    {
                        return Ok(None);
                    }
                    let result = encode();
                    #[cfg(test)]
                    if measurement.is_some() {
                        encode_time = now.elapsed();
                    }
                    result
                })?;
                #[cfg(test)]
                if measurement.is_some() && !encode_time.is_zero() {
                    frame_check_wait = now.elapsed().saturating_sub(encode_time);
                }
                surface = None;
                // A request consumed at submission still needs a random-access
                // frame if VideoToolbox skipped the frame or the send fails.
                if promoted_recovery {
                    recovery = true;
                    needs_keyframe = true;
                }
                match result {
                    Ok(Some((packet, idr))) if idr || !recovery => {
                        retry_wait = None;
                        started = Instant::now();
                        self.encoded(packet, idr, mode == VIDEO_CODEC_HEVC)
                    }
                    Ok(None) if started.elapsed() < Duration::from_secs(5) => {
                        dropped_count += 1;
                        #[cfg(test)]
                        if let Some((samples, timing)) = measurement {
                            let _ = samples.send(super::latency_test::Sample {
                                at: now, timing, fps, encode_time, capture_to_encode_us,
                                frame_check_wait, input_advance, keyframe: recovery, sent: None,
                            });
                        }
                        pending_pixels = false;
                        if recovery {
                            // A requested IDR still needs to be delivered. A
                            // skipped prediction consumes no wire frame ID.
                            if capture_driven {
                                // A transient skip only needs a brief wait for a
                                // newer capture. If the driver keeps skipping,
                                // limit retries to the normal capture cadence.
                                let first_retry = retry_wait.is_none();
                                // The capture already repeated the last delivered surface.
                                // Retry it immediately once, taking newer pixels if available.
                                if immediate_static_retry && first_retry
                                    && captured_sequence.is_some_and(|sequence| sequence != 0)
                                    && captured_sequence == last_sent_surface
                                {
                                    desktop.refresh();
                                }
                                let delay = if first_retry { interval / 4 } else { interval };
                                retry_wait = Some(delay.min(CAPTURE_IDLE_WAIT));
                            } else {
                                state.keyframe.store(true, Ordering::Release);
                            }
                        }
                        continue;
                    }
                    Err(error) if error.is_timeout() && restart_after_timeout && hevc && sent_frame
                        && video.format == CaptureFormat::Nv12 && encoder_recovery.try_restart(Instant::now()) =>
                    {
                        rcremote::warn2!("[mac-host] restarting timed-out HEVC encoder in epoch {epoch}: {error}");
                        dropped_count += 1;
                        hardware = None;
                        started = Instant::now();
                        pending_pixels = false;
                        retry_wait = None;
                        state.keyframe.store(true, Ordering::Release);
                        continue;
                    }
                    other => {
                        let reason = match other {
                            Err(error) => error.to_string(),
                            Ok(None) => "hardware kept dropping frames".into(),
                            Ok(Some(_)) => "IDR missing".into(),
                        };
                        rcremote::warn2!("[mac-host] VideoToolbox fallback: {reason}");
                        match video.format {
                            CaptureFormat::SrgbBgra => allow_refined = false,
                            CaptureFormat::Nv12 => allow_nv12 = false,
                            CaptureFormat::Bgra => {
                                fallback(state, writer, mode, selection.revision)?
                            }
                        }
                        continue;
                    }
                }
            } else {
                let current = if pending_pixels {
                    &pixels
                } else {
                    &self.previous
                };
                let Some(update) = desktop.encode_with_frame_check(|| {
                    desktop::encode(
                        current,
                        &self.previous,
                        self.width,
                        self.height,
                        self.frame_id,
                        recovery,
                        mode == VIDEO_CODEC_RAW,
                        mode == VIDEO_CODEC_LOSSLESS,
                    )
                })? else {
                    pending_pixels = false;
                    continue;
                };
                update
            };
            if state.done.load(Ordering::Acquire) || attempt.is_cancelled() {
                break;
            }
            #[cfg(test)]
            let mut recovery_gate_wait = Duration::ZERO;
            if let Some(pending) = pending_recovery.take() {
                // Only the capture and encode may overlap the ACK. Hold the
                // next frame until the previous recovery baseline is delivered.
                let waiting = Instant::now();
                let left = pending.budget.saturating_sub(pending.sent_at.elapsed());
                let confirmed = video_sender.wait_for_keyframe(pending.epoch, pending.frame_id, left);
                let gate_wait = waiting.elapsed();
                recovery_gate_max = recovery_gate_max.max(gate_wait);
                #[cfg(test)]
                {
                    recovery_gate_wait = gate_wait;
                }
                if !confirmed {
                    dropped_count += 1;
                    pending_pixels = false;
                    state.keyframe.store(true, Ordering::Release);
                    continue;
                }
                encoder_recovery.keyframe_confirmed(pending.epoch, pending.frame_id);
                if state.done.load(Ordering::Acquire) || attempt.is_cancelled() {
                    break;
                }
            }
            if let Some(ready) = send_not_before.filter(|_| !recovery) {
                #[cfg(test)]
                let waiting = Instant::now();
                loop {
                    let revision = state.pacing_revision();
                    let Some(wait) = ready.checked_duration_since(Instant::now()) else {
                        break;
                    };
                    if wait.is_zero() || state.done.load(Ordering::Acquire) || attempt.is_cancelled() {
                        break;
                    }
                    state.wait_while_paced(revision, wait);
                }
                if state.done.load(Ordering::Acquire) || attempt.is_cancelled() {
                    break;
                }
                #[cfg(test)]
                if measurement.is_some() {
                    eprintln!(
                        "Mac early feedback encode route={route} frame={} lead_us={} gate_us={}",
                        update.begin.frame_id,
                        ready.duration_since(now).as_micros(),
                        waiting.elapsed().as_micros(),
                    );
                }
            }
            let selection_changed = {
                let current = state.selection.lock().unwrap();
                current.revision != selection.revision
                    || state.codec.load(Ordering::Acquire) != mode
            };
            if selection_changed {
                state.keyframe.store(true, Ordering::Release);
                continue;
            }
            // Keep the current picture visible until a keyframe for the new
            // codec or resolution is ready. Recovery at the same settings
            // uses a new keyframe without resetting the controller's viewport.
            if announce_epoch {
                if selection.request != 0 {
                    let mut payload = vec![VIDEO_CODEC_EPOCH, mode];
                    payload.extend_from_slice(&epoch.to_le_bytes());
                    writer
                        .lock()
                        .unwrap()
                        .send(&Frame::new(MsgType::VideoCodec, selection.request, payload))
                        .map_err(|error| error.to_string())?;
                }
                super::publish_display(writer, desktop, epoch)?;
                if let Some(mode) = applied_mode.take() {
                    *state.applied.lock().unwrap() = Some(mode);
                }
                announce_epoch = false;
            }
            let sent_at = Instant::now();
            let wire_bytes = quic::video::wire_bytes(update.tiles.len(), update.payload.len());
            let mut extra = Duration::ZERO;
            if mode == VIDEO_CODEC_LOSSLESS {
                last_lossless = Some((sent_at, wire_bytes));
                // Allow large, incompressible BGRA updates to finish before the receiver's deadline.
                extra = Duration::from_millis((update.payload.len() as u64).div_ceil(2500));
            }
            if recovery && !state.direct && cap != 0 {
                extra = extra.max(wire_time(wire_bytes, cap).min(MAX_RELAY_KEYFRAME_WAIT));
            }
            let budget = if state.direct && vt_mode && !update.begin.is_keyframe() {
                // A predictive frame that takes too long to arrive stalls all
                // of its dependents. Expire it promptly and recover within this epoch.
                Duration::from_millis(policy.max_frame_age_ms)
                    .max(video_sender.rtt().saturating_mul(3))
                    .min(FRAME_BUDGET)
            } else {
                FRAME_BUDGET + extra
            };
            let rtt = video_sender.rtt();
            // A large relay keyframe can occupy the confirmation path for
            // longer than its RTT. Allow the next capture and encode to run
            // earlier on the relay while keeping the confirmation gate.
            let overlap_floor = if !state.direct && earlier_relay_overlap { interval / 4 } else { interval / 2 };
            let defer_recovery = overlap_recovery && hevc && capture_driven && sent_frame && recovery
                && (overlap_floor..=interval * 4).contains(&rtt);
            let confirm = recovery && !defer_recovery && !full_chroma_mode;
            if hevc && coalesce_peer_requests && recovery && update.begin.is_keyframe() {
                // A complete recovery frame is ready to go on the wire. It
                // satisfies peer requests received before this send. Keep
                // newer requests and internal recovery signals pending.
                let merged = state.peer_keyframe_requested.swap(false, Ordering::AcqRel);
                #[cfg(test)]
                if merged && duplicate_recovery_probe {
                    eprintln!("Mac merged duplicate keyframe request route={route} id={}", update.begin.frame_id);
                }
                #[cfg(not(test))]
                let _ = merged;
            }
            let result = match update.payload {
                Cow::Borrowed(bytes) => {
                    video_sender.send(epoch, &update.begin, &update.tiles, bytes, budget, confirm)
                }
                Cow::Owned(bytes) => video_sender.send_owned(
                    epoch,
                    &update.begin,
                    &update.tiles,
                    bytes,
                    budget,
                    confirm,
                ),
            };
            let report = result.map_err(|error| format!("Mac video transport: {error}"))?;
            if let Some(ticks) = feedback_ticks.filter(|_| report.delivered) {
                state.feedback_history.lock().unwrap().presented(ticks);
            }
            if report.delivered && defer_recovery {
                overlapped_recoveries += 1;
                pending_recovery = Some(PendingRecovery {
                    epoch,
                    frame_id: update.begin.frame_id,
                    sent_at,
                    budget,
                });
            }
            queue_max = queue_max.max(report.queued_in);
            if let Some(ack) = report.confirmed_in {
                ack_max = ack_max.max(ack);
            }
            #[cfg(test)]
            if let Some((samples, timing)) = measurement {
                let after_enqueue = sent_at.elapsed().saturating_sub(report.queued_in);
                let queue_age = |age: u64| age.saturating_sub(after_enqueue.as_micros() as u64);
                let _ = samples.send(super::latency_test::Sample {
                    at: now, timing, fps, encode_time, capture_to_encode_us,
                    frame_check_wait, input_advance, keyframe: update.begin.is_keyframe(),
                    sent: Some(super::latency_test::SendTiming {
                        epoch,
                        id: update.begin.frame_id,
                        queued_at: sent_at + report.queued_in,
                        recovery_received_at: recovery.then_some(recovery_received_at).flatten(),
                        promoted_recovery,
                        recovery_ack_deferred: defer_recovery,
                        recovery_gate_wait,
                        display_to_queue_us: timing.age_us().map(queue_age),
                        capture_to_queue_us: super::native::CaptureTiming::timestamp_age_us(timing.received_at).map(queue_age),
                        rtt: video_sender.rtt(),
                        delivered: report.delivered,
                        wire_bytes,
                        fixture: desktop.captured_fixture(),
                    }),
                });
            }
            if adaptive.is_some() {
                pressure.1 += 1;
                pressure.2 += u64::from(!report.delivered || report.queued_in > interval);
                pressure.3 += u64::from(report.delivered);
            }
            self.frame_id = self.frame_id.wrapping_add(1);
            if report.delivered {
                if recovery && update.begin.is_keyframe() {
                    #[cfg(test)]
                    {
                        recovery_received_at = None;
                    }
                    encoder_recovery.keyframe_sent(epoch, update.begin.frame_id, report.confirmed_in.is_some());
                }
                if full_chroma_mode {
                    if update.begin.is_keyframe() {
                        idr_gate.sent_idr(
                            epoch, update.begin.frame_id, sent_at + budget, recovery,
                        );
                    } else {
                        idr_gate.sent_delta(Instant::now());
                    }
                }
                h264_pacer.sent(sent_at, wire_bytes, interval, update.begin.is_keyframe());
                sent_count += 1;
                sent_keys += u32::from(update.begin.is_keyframe());
                sent_bytes += wire_bytes;
                sent_frame = true;
                needs_keyframe = false;
                last_sent_surface = captured_sequence;
                if pending_pixels && !vt_mode {
                    std::mem::swap(&mut self.previous, &mut pixels);
                }
                pending_pixels = false;
            } else {
                dropped_count += 1;
                if mode == VIDEO_CODEC_RAW {
                    fallback(state, writer, mode, selection.revision)?;
                }
                needs_keyframe = true;
                if capture_driven {
                    state.keyframe.store(true, Ordering::Release);
                }
            }
        }
        Ok(())
    }

    fn encoded(&self, packet: Vec<u8>, idr: bool, hevc: bool) -> Update<'static> {
        let begin = FrameBegin {
            frame_id: self.frame_id,
            width: self.width,
            height: self.height,
            stride: u32::from(self.width) * 4,
            fmt: codec::FMT_BGRA,
            chunks: 0,
            comp: 0,
            crc: util::crc32(&packet),
            monitor: 0,
            ts_ms: util::now_ms(),
            mode: if hevc {
                if idr {
                    FrameMode::HevcKey
                } else {
                    FrameMode::HevcDelta
                }
            } else if idr {
                FrameMode::H264Key
            } else {
                FrameMode::H264Delta
            } as u8,
            tile: 0,
            tile_count: 0,
        };
        Update {
            begin,
            tiles: Vec::new(),
            payload: Cow::Owned(packet),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::control::{Input, InputSink};
    use super::*;
    use rcremote::net::Conn;
    use rcremote::quic::{Listener, QuicTransport};
    use rcremote::transport::TransportKind;

    #[test]
    fn faster_relay_capture_requires_a_tight_video_budget() {
        assert!(faster_capture_route(true, 8_000));
        assert!(faster_capture_route(false, BALANCED_VIDEO_KBPS));
        assert!(faster_capture_route(false, TIGHT_VIDEO_CAP_KBPS));
        assert!(!faster_capture_route(false, TIGHT_VIDEO_CAP_KBPS + 1));
        assert!(!faster_capture_route(false, 0));
    }

    #[test]
    fn direct_hevc_priority_waits_for_capture_at_or_after_input() {
        assert_eq!(priority_for_capture(Some(7), 200, 199), None);
        assert_eq!(priority_for_capture(Some(7), 200, 200), Some(7));
        assert_eq!(priority_for_capture(Some(7), 200, 201), Some(7));
        assert_eq!(priority_for_capture(None, 200, 201), None);
        assert_eq!(priority_for_capture(Some(7), 0, 201), None);
    }

    #[test]
    fn direct_hevc_cadence_follows_a_source_with_sixty_hz_jitter() {
        let start = Instant::now();
        let interval = Duration::from_secs(1) / DIRECT_HEVC_FPS;
        let mut cadence = CaptureCadence::new(start, interval, false);
        // Initial recovery establishes the phase. A slower source may still
        // deliver subsequent frames slightly before their nominal deadlines.
        assert_eq!(cadence.admit(start, interval, false, true), Some(false));
        for frame in 1..240 {
            let jitter = Duration::from_millis(u64::from(frame % 4));
            let now = start + interval * frame + jitter;
            assert_eq!(cadence.admit(now, interval, frame % 7 == 0, false), Some(false));
        }
    }

    #[test]
    fn direct_hevc_cadence_limits_a_fast_source_even_with_continuous_input() {
        let start = Instant::now();
        let interval = Duration::from_secs(1) / DIRECT_HEVC_FPS;
        let mut cadence = CaptureCadence::new(start, interval, false);
        assert_eq!(cadence.admit(start, interval, false, true), Some(false));
        assert_eq!(cadence.admit(start + interval / 2, interval, true, false), Some(true));
        assert_eq!(cadence.admit(start + interval, interval, true, false), None);
        let admitted = (3..=240)
            .filter(|tick| cadence.admit(start + interval / 2 * *tick, interval, true, false).is_some())
            .count();
        assert_eq!(admitted + 1, 120);
    }

    #[test]
    fn deferred_input_frame_can_use_its_slot_without_another_capture() {
        let start = Instant::now();
        let interval = Duration::from_secs(1) / DIRECT_HEVC_FPS;
        let mut cadence = CaptureCadence::new(start, interval, false);
        assert_eq!(cadence.admit(start, interval, false, true), Some(false));
        assert_eq!(cadence.admit(start + interval / 4, interval, true, false), None);
        let ready = cadence.input_ready_at(interval);
        assert_eq!(ready, start + interval / 2);
        assert_eq!(cadence.admit(ready - Duration::from_nanos(1), interval, true, false), None);
        assert_eq!(cadence.admit(ready, interval, true, false), Some(true));
        assert_eq!(cadence.admit(ready + interval / 2, interval, true, false), None);
    }

    #[test]
    fn feedback_encoding_can_start_before_its_send_slot() {
        let start = Instant::now();
        let interval = Duration::from_millis(16);
        let lead = interval / 2;
        let mut cadence = CaptureCadence::new(start, interval, false);
        assert_eq!(cadence.reserve(start, interval, false, true, lead), Some((false, None)));
        let first = start + interval / 4;
        assert_eq!(cadence.reserve(first, interval, false, false, lead), None);
        assert_eq!(
            cadence.reserve(first, interval, true, false, lead),
            Some((true, Some(start + interval / 2))),
        );
        assert_eq!(cadence.reserve(start + interval * 3 / 4, interval, true, false, lead), None);
        for frame in 1..=60 {
            let now = start + interval * frame;
            assert_eq!(
                cadence.reserve(now, interval, true, false, lead),
                Some((true, Some(now + interval / 2))),
            );
        }
        let recovery = start + interval * 60 + interval / 4;
        assert_eq!(cadence.reserve(recovery, interval, true, true, lead), Some((false, None)));
    }

    #[test]
    fn input_advance_with_full_credit_still_sustains_sixty_fps() {
        let start = Instant::now();
        let interval = Duration::from_secs(1) / DIRECT_HEVC_FPS;
        let step = interval / 4;
        let mut cadence = CaptureCadence::new(start, interval, true);
        assert_eq!(cadence.admit(start, interval, false, true), Some(false));
        assert_eq!(cadence.admit(start + step, interval, true, false), Some(true));
        assert_eq!(cadence.admit(start + step * 2, interval, true, false), None);

        let admitted = (3..=480)
            .filter(|tick| cadence.admit(start + step * *tick, interval, true, false).is_some())
            .count();
        assert_eq!(admitted + 1, 120);
    }

    #[test]
    fn direct_pressure_reduces_bitrate_without_reducing_capture_cadence() {
        let encoding = encoding((1920, 1246), 60, 5_000, true, Profile::Balanced, false, true);
        assert_eq!(encoding.kbps, 4_250);
        assert_eq!(budgeted_fps((1920, 1246), 60, 5_000), 30);
        assert_eq!(direct_bitrate(encoding.kbps, 60, 0, Profile::Balanced), 3_400);
        assert_eq!(direct_bitrate(encoding.kbps, 60, 30, Profile::Balanced), 1_700);
        assert_eq!(direct_bitrate(encoding.kbps, 60, 0, Profile::DataSaver), 2_337);
        assert_eq!(direct_bitrate(encoding.kbps, 60, 0, Profile::Sharp), 4_250);
        assert_eq!(direct_bitrate(80, 60, 30, Profile::DataSaver), 80);
    }

    #[test]
    fn refinement_respects_the_video_budget_and_capture_cadence() {
        let plan =
            |fps, cap, hevc| encoding((1920, 1080), fps, cap, hevc, Profile::Balanced, true, true);
        let hevc = plan(60, 30_000, true);
        assert!(hevc.format == CaptureFormat::SrgbBgra);
        assert_eq!((hevc.kbps, hevc.limit), (24_000, 25_500));
        assert!(plan(60, 30_000, false).format == CaptureFormat::Nv12);
        assert!(plan(120, 0, true).format == CaptureFormat::Nv12);
        assert_eq!(budgeted_fps((1920, 1080), 120, 8_000), 60);
        let mac = |fps| {
            encoding(
                (1920, 1246),
                fps,
                40_000,
                true,
                Profile::Balanced,
                true,
                true,
            )
        };
        assert!(mac(45).format == CaptureFormat::SrgbBgra);
        assert!(mac(60).format == CaptureFormat::SrgbBgra);
        assert!(mac(61).format == CaptureFormat::Nv12);
    }

    #[test]
    fn sub_megabit_video_reserves_room_for_overhead() {
        for hevc in [false, true] {
            let video = encoding((1920, 1246), 60, 950, hevc, Profile::Balanced, true, true);
            let video = capped_video(video, 950, false);
            assert_eq!(video.format, CaptureFormat::Nv12);
            assert_eq!((video.kbps, video.limit), (807, 855));
        }
    }

    #[test]
    fn capture_confirmation_waits_past_the_input_even_with_future_display_metadata() {
        assert_eq!(confirmed_capture_ticks(112, 104, 5), 99);
        assert_eq!(priority_for_capture(Some(7), 100, confirmed_capture_ticks(112, 104, 5)), None);
        assert_eq!(priority_for_capture(Some(7), 100, confirmed_capture_ticks(112, 105, 5)), Some(7));
        assert_eq!(confirmed_capture_ticks(100, 114, 5), 100);
    }

    #[test]
    fn relay_encode_lead_reuses_the_original_send_slot() {
        let start = Instant::now();
        let interval = Duration::from_millis(16);
        let mut cadence = CaptureCadence::new(start, interval, false);
        assert_eq!(cadence.admit(start, interval, false, true), Some(false));
        assert_eq!(cadence.reserve(start + Duration::from_millis(13), interval, false, false,
                                   RELAY_ENCODE_LEAD), Some((true, Some(start + interval))));
        assert_eq!(cadence.reserve(start + Duration::from_millis(21), interval, false, false,
                                   RELAY_ENCODE_LEAD), None);
    }

    #[test]
    fn video_profiles_cap_hardware_video_without_raising_a_smaller_request() {
        assert_eq!(video_cap(0, Profile::Balanced, true), 1_900);
        assert_eq!(video_cap(900, Profile::Balanced, true), 900);
        assert_eq!(video_cap(20_000, Profile::Balanced, true), 10_000);
        assert_eq!(video_cap(5_000, Profile::Balanced, false), 1_900);
        assert_eq!(video_cap(0, Profile::Balanced, false), 1_900);
        assert_eq!(video_cap(0, Profile::DataSaver, true), 950);
        assert_eq!(video_cap(450, Profile::DataSaver, true), 450);
        assert_eq!(video_cap(10_000, Profile::DataSaver, true), 950);
        assert_eq!(video_cap(40_000, Profile::Sharp, true), 40_000);
    }

    #[test]
    fn explicit_wide_hevc_budget_keeps_nv12_and_reserves_transport_headroom() {
        for requested in [5_000, 10_000] {
            let cap = video_cap(requested, Profile::Balanced, true);
            assert_eq!(cap, requested);
            let video = encoding((1920, 1246), 60, cap, true, Profile::Balanced, false, true);
            let video = capped_video(video, cap, true);
            assert_eq!(video.format, CaptureFormat::Nv12);
            assert_eq!((video.kbps, video.limit), (cap * 85 / 100, cap * 9 / 10));
        }
    }

    #[test]
    fn sub_megabit_h264_paces_predictions_and_keeps_keyframe_wait_bounded() {
        let start = Instant::now();
        let interval = Duration::from_secs(1) / 60;
        let mut pacer = H264Pacer::default();
        pacer.configure(VIDEO_CODEC_H264, 950);
        pacer.sent(start, 32_000, interval, true);
        assert!(pacer.ready.unwrap() <= start + interval * 2);
        pacer.sent(start + interval * 2, 6_000, interval, false);
        assert!(pacer.ready.unwrap() >= start + interval * 3);
        pacer.configure(VIDEO_CODEC_HEVC, 950);
        assert!(pacer.ready.is_none());
    }

    struct TestInput;
    impl InputSink for TestInput {
        fn send(&mut self, _: Input) {}
    }

    struct TestDesktop;
    impl Desktop for TestDesktop {
        type Input = TestInput;
        fn dimensions(&self) -> (u16, u16) {
            (64, 64)
        }
        fn input(&self) -> TestInput {
            TestInput
        }
        fn read(&mut self, pixels: &mut [u8]) -> Result<CaptureRead<()>, String> {
            thread::sleep(Duration::from_millis(5));
            pixels.fill(127);
            Ok(CaptureRead::Frame(()))
        }
    }

    #[test]
    fn codec_switches_confirm_fresh_epochs_and_recovery_keeps_the_viewport() {
        const TIMEOUT: Duration = Duration::from_secs(5);
        let listener = Listener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let host = thread::spawn(move || {
            let incoming = listener.accept(TIMEOUT).unwrap();
            let (transport, _) = incoming.establish(TransportKind::Direct).unwrap();
            let conn = Conn::new(Box::new(transport)).unwrap();
            super::super::stream(
                conn, || Ok(TestDesktop), &ConnectAttempt::default(), || true,
                &super::super::SessionQuality::default(),
            ).unwrap();
        });
        let transport =
            QuicTransport::connect(&address, TIMEOUT, &ConnectAttempt::default()).unwrap();
        let conn = Conn::new(Box::new(transport)).unwrap();
        let (mut reader, mut writer) = conn.into_split();
        let mut video = reader.video_receiver().unwrap();
        let mut previous_epoch = 1;
        let mut last_keyframe = 0;
        for (request, modes) in [(1, vec![VIDEO_CODEC_LOSSLESS]), (3, vec![VIDEO_CODEC_DESKTOP, VIDEO_CODEC_LOSSLESS])] {
            let first_request = request + 1 - modes.len() as u32;
            for (index, mode) in modes.into_iter().enumerate() {
                writer
                    .send(&Frame::new(
                        MsgType::VideoCodec,
                        first_request + index as u32,
                        vec![mode],
                    ))
                    .unwrap();
            }
            let deadline = Instant::now() + TIMEOUT;
            let epoch = loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(!remaining.is_zero(), "epoch confirmation timed out");
                let Some(frame) = reader.recv_timeout(remaining).unwrap() else {
                    continue;
                };
                if frame.msg_type != MsgType::VideoCodec as u16 || frame.seq != request {
                    continue;
                }
                if let [VIDEO_CODEC_EPOCH, VIDEO_CODEC_LOSSLESS, a, b, c, d] =
                    frame.payload.as_slice()
                {
                    let epoch = u32::from_le_bytes([*a, *b, *c, *d]);
                    if epoch > previous_epoch {
                        break epoch;
                    }
                }
            };
            // Confirmation must precede its ScreenInfo on the control stream.
            let screen = reader.recv_timeout(TIMEOUT).unwrap().unwrap();
            assert_eq!(
                (screen.msg_type, screen.seq),
                (MsgType::ScreenInfo as u16, epoch)
            );
            let deadline = Instant::now() + TIMEOUT;
            loop {
                assert!(Instant::now() < deadline, "new epoch keyframe timed out");
                if let Some(packet) = video.try_recv() {
                    if packet.epoch == epoch {
                        assert!(packet.begin.is_keyframe());
                        assert_eq!(packet.begin.fmt, codec::FMT_BGRA);
                        last_keyframe = packet.begin.frame_id;
                        break;
                    }
                } else {
                    thread::sleep(Duration::from_millis(2));
                }
            }
            previous_epoch = epoch;
        }

        writer
            .send(&Frame::new(MsgType::RequestKeyFrame, 0, vec![]))
            .unwrap();
        let deadline = Instant::now() + TIMEOUT;
        loop {
            assert!(Instant::now() < deadline, "recovery keyframe timed out");
            if let Some(frame) = reader.recv_timeout(Duration::from_millis(10)).unwrap() {
                assert_ne!(frame.msg_type, MsgType::ScreenInfo as u16);
                assert_ne!(frame.msg_type, MsgType::VideoCodec as u16);
            }
            if let Some(packet) = video.try_recv() {
                assert_eq!(packet.epoch, previous_epoch);
                if packet.begin.is_keyframe() && packet.begin.frame_id > last_keyframe {
                    break;
                }
            }
        }
        writer
            .send(&Frame::new(MsgType::Disconnect, 0, vec![]))
            .unwrap();
        host.join().unwrap();
    }
}
