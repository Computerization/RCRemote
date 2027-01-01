//! 采集、差分、限速和推送。

use crate::capturer::{Captured, Capturer};
use crate::display::{DisplayChange, DisplayModes, Resolution};
use crate::telemetry::{HostTimings, StallDetector, StallStage, Timing};
use rcremote::assembler::MAX_FRAME_BYTES;
use rcremote::codec::{self, FrameBegin, FrameMode, TileDesc};
use rcremote::net::ConnWriter;
use rcremote::proto::*;
use rcremote::quic::video::{wire_bytes, OfferReport};
use rcremote::rate::adaptive::{Adaptation, Policy, Stage};
use rcremote::rate::path_observation::{PathObservation, PathObserver};
use rcremote::rate::RateLimiter;
use rcremote::util;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod silence;
mod delta;
mod h264;
mod picture;
mod timer;
use delta::DeltaSlice;
use picture::Picture;

const ENCODER_RESTART_COOLDOWN: Duration = Duration::from_secs(30);

fn display_limited_fps(requested: u32, refresh: Option<u32>) -> u32 {
    // Windows rounds some displays down to 59 or 119 Hz. Let the original
    // cadence stand when the mode is within one Hz of the request.
    refresh.filter(|hz| hz.saturating_add(1) < requested).unwrap_or(requested)
}

#[test]
fn hardware_video_respects_known_display_cadence() {
    assert_eq!(display_limited_fps(60, Some(17)), 17);
    assert_eq!(display_limited_fps(60, Some(30)), 30);
    assert_eq!(display_limited_fps(60, Some(59)), 60);
    assert_eq!(display_limited_fps(30, Some(60)), 30);
    assert_eq!(display_limited_fps(60, None), 60);
}

#[derive(Default)]
struct EncoderRestart {
    last: Option<(u32, Instant)>,
}

impl EncoderRestart {
    fn claim(&mut self, revision: u32, now: Instant) -> bool {
        if self.last.is_some_and(|(previous_revision, restarted)| {
            previous_revision == revision && now.duration_since(restarted) < ENCODER_RESTART_COOLDOWN
        }) {
            return false;
        }
        self.last = Some((revision, now));
        true
    }
}

#[test]
fn runtime_encoder_restart_is_rate_limited_per_codec_revision() {
    let now = Instant::now();
    let mut restart = EncoderRestart::default();
    assert!(restart.claim(1, now));
    assert!(!restart.claim(1, now + ENCODER_RESTART_COOLDOWN - Duration::from_millis(1)));
    assert!(restart.claim(1, now + ENCODER_RESTART_COOLDOWN));
    assert!(!restart.claim(1, now + ENCODER_RESTART_COOLDOWN));
    assert!(restart.claim(2, now + ENCODER_RESTART_COOLDOWN));
}

pub struct PushCtx {
    pub cfg: Arc<crate::server::ServerConfig>,
    pub state: Arc<Mutex<crate::server::SessionState>>,
    pub writer: Arc<Mutex<ConnWriter>>,
    pub stats: Arc<crate::server::Stats>,
    pub session: u64,
    pub relayed: bool,
    pub offer_id: Option<String>,
}

#[derive(Default)]
struct StreamWindow {
    capture: Timing,
    captured_frames: Timing,
    capture_gap: Timing,
    cached_encode_ticks: u64,
    encode: Timing,
    queue: Timing,
    confirm: Timing,
    send_gap: Timing,
    frames: u64,
    last_sent_codec: Option<&'static str>,
    failed_frames: u64,
    idle: u64,
    dxgi_pointer_only: u64,
    dxgi_timeouts: u64,
    unchanged: u64,
    faults: u64,
    full: u64,
    rate_waits: u64,
    rate_debt_ticks: u64,
    network_waits: u64,
    stream_credit_waits: u64,
    ticks: u64,
    replaced: u64,
    delta_slices: u64,
    region_scans: u64,
    bytes: u64,
    keyframe_bytes: u64,
    header_bytes: u64,
}

impl StreamWindow {
    fn pressure(&self, elapsed: Duration) -> u32 {
        let waits = (self.rate_waits + self.network_waits) * 100 / self.ticks.max(1);
        let writes = self.queue.total().as_micros() * 100 / elapsed.as_micros().max(1);
        waits.max(writes.min(100) as u64) as u32
    }

    fn report(&self, ctx: &PushCtx, elapsed: Duration, backend: &str, live_fps: u32, refresh: Option<u32>, video: &rcremote::quic::video::Sender) {
        let frames = self.frames;
        let seconds = elapsed.as_secs_f64();
        let fps = (frames as f64 / seconds).round() as u64;
        let capture_fps = self.captured_frames.count() as f64 / seconds;
        let kbps = (self.bytes as f64 * 0.008 / seconds).round() as u64;
        ctx.stats.real_fps.store(fps, Ordering::Relaxed);
        ctx.stats.real_kbps.store(kbps, Ordering::Relaxed);
        ctx.stats
            .limited
            .store(u64::from(self.rate_waits > 0), Ordering::Relaxed);
        ctx.stats.set_host_timings(HostTimings {
            capture_us: self.captured_frames.average_us(),
            encode_us: self.encode.average_us(),
            enqueue_us: self.queue.average_us(),
            confirm_us: self.confirm.average_us(),
            capture_fps_tenths: Some((capture_fps * 10.0).round() as u64),
            display_hz: refresh.map(u64::from),
        });
        let (target_fps, selected_codec) = {
            let state = ctx.state.lock().unwrap();
            (state.fps, stream_codec_label(state.hardware_video, state.hevc, state.av1, state.desktop_codec))
        };
        let codec = self.last_sent_codec.unwrap_or(selected_codec);
        let codec_id = match codec {
            "h264" => VIDEO_CODEC_H264,
            "hevc" => VIDEO_CODEC_HEVC,
            "av1" => VIDEO_CODEC_AV1,
            "h264_444" => VIDEO_CODEC_H264_444,
            "avc444" => VIDEO_CODEC_AVC444,
            "raw" => VIDEO_CODEC_RAW,
            "lossless" => VIDEO_CODEC_LOSSLESS,
            _ => VIDEO_CODEC_DESKTOP,
        };
        let video_session = ctx.session as u32;
        rcremote::info!("video_send video_session=0x{video_session:08x} codec={codec_id} transport={} target_fps={target_fps} fps={fps} frames={frames} kbps={kbps} keyframe={} bytes={} replaced={} send_failed={} stream_busy={} quic_rtt_ms={} capture_us={} encode_us={} confirm_us={}",
            u8::from(!ctx.relayed), self.full, self.bytes, self.replaced, self.failed_frames, self.stream_credit_waits,
            video.rtt().as_millis(), self.capture.average_us().unwrap_or(0), self.encode.average_us().unwrap_or(0),
            self.confirm.average_us().unwrap_or(0));
        if let Some(offer_id) = ctx.offer_id.as_deref() {
            crate::telemetry::record_usage(
                offer_id,
                "host",
                if ctx.relayed { "relay" } else { "direct" },
                codec,
                target_fps,
                fps.min(u64::from(u32::MAX)) as u32,
                video.rtt().as_millis().min(u128::from(u32::MAX)) as u32,
                kbps.min(u64::from(u32::MAX)) as u32,
                self.replaced.saturating_add(self.failed_frames).min(u64::from(u32::MAX)) as u32,
            );
        }
        rcremote::info!(
            "[host:{:016x}] stream window_ms={} backend={backend} codec={codec} target_fps={target_fps} effective_fps={live_fps} scheduler_ticks={} capture_ticks={} captured={} capture_fps={capture_fps:.1} idle={} dxgi_pointer_only={} dxgi_timeouts={} unchanged={} failures={} sent={} fps={fps} kbps={kbps} full={} rate_wait_ticks={} rate_debt_ticks={} network_wait_ticks={} stream_credit_wait_ticks={} replaced={} region_scans={} capture_ms={} encode_ms={} queue_ms={} confirm_ms={}",
            ctx.session, elapsed.as_millis(), self.ticks, self.capture.count(), self.captured_frames.count(), self.idle,
            self.dxgi_pointer_only, self.dxgi_timeouts, self.unchanged,
            self.faults, frames, self.full, self.rate_waits, self.rate_debt_ticks, self.network_waits, self.stream_credit_waits, self.replaced,
            self.region_scans, self.capture, self.encode, self.queue, self.confirm
        );
        rcremote::info!("[host:{:016x}] stream_p90_p99_ms capture={} encode={} enqueue={} confirm={} send_gap={} send_gap_avg_max={} capture_gap={} cached_encode_ticks={}",
            ctx.session, self.captured_frames.tails(), self.encode.tails(), self.queue.tails(), self.confirm.tails(), self.send_gap.tails(), self.send_gap,
            self.capture_gap.tails(), self.cached_encode_ticks);
        rcremote::info!("[host:{:016x}] video_bytes window_ms={} keyframe={} delta={} headers={} split_delta_parts={}",
            ctx.session, elapsed.as_millis(), self.keyframe_bytes, self.bytes - self.keyframe_bytes, self.header_bytes, self.delta_slices);
    }
}

fn stream_codec_label(hardware: bool, hevc: bool, av1: bool, desktop_codec: u8) -> &'static str {
    if desktop_codec == VIDEO_CODEC_H264_444 { return "h264_444"; }
    if desktop_codec == VIDEO_CODEC_AVC444 { return "avc444"; }
    if hardware {
        return match hardware_codec(hevc, av1) {
            VIDEO_CODEC_AV1 => "av1",
            VIDEO_CODEC_HEVC => "hevc",
            _ => "h264",
        };
    }
    match desktop_codec {
        VIDEO_CODEC_RAW => "raw",
        VIDEO_CODEC_LOSSLESS => "lossless",
        _ => "delta",
    }
}

fn hardware_codec(hevc: bool, av1: bool) -> u8 {
    if av1 {
        VIDEO_CODEC_AV1
    } else if hevc {
        VIDEO_CODEC_HEVC
    } else {
        VIDEO_CODEC_H264
    }
}

fn next_video_tick(scheduled: Instant, started: Instant, interval: Duration) -> Instant {
    let next = scheduled + interval;
    if next <= started + interval / 2 {
        // After a stall, resume at the configured cadence without a short catch-up tick.
        started + interval
    } else {
        next
    }
}

fn expired_video_delta(begin: &FrameBegin, age: Duration, limit: Duration) -> bool {
    begin.is_video() && !begin.is_keyframe() && age > limit
}

#[cfg(test)]
#[test]
fn video_60fps_recovers_cadence_after_stall() {
    let scheduled = Instant::now();
    let interval = Duration::from_secs_f64(1.0 / 60.0);
    let late = scheduled + Duration::from_millis(2);
    assert_eq!(
        next_video_tick(scheduled, late, interval),
        scheduled + interval,
    );

    for delay in [interval / 2 + Duration::from_micros(1), interval * 4] {
        let stalled = scheduled + delay;
        let resumed = next_video_tick(scheduled, stalled, interval);
        assert_eq!(resumed, stalled + interval);
        assert_eq!(
            next_video_tick(resumed, resumed, interval),
            resumed + interval,
        );
    }
}

#[cfg(test)]
#[test]
fn predictive_video_delta_can_expire_between_tick_start_and_offer() {
    let mut begin = FrameBegin {
        frame_id: 1,
        width: 1920,
        height: 1080,
        stride: 7680,
        fmt: codec::FMT_BGRA,
        chunks: 0,
        comp: 0,
        crc: 0,
        monitor: 0,
        ts_ms: 0,
        mode: FrameMode::H264Delta as u8,
        tile: 0,
        tile_count: 0,
    };
    let limit = Duration::from_millis(100);
    let at_offer = limit + Duration::from_millis(1);
    for (delta, key) in [(FrameMode::H264Delta, FrameMode::H264Key), (FrameMode::HevcDelta, FrameMode::HevcKey), (FrameMode::Av1Delta, FrameMode::Av1Key)] {
        begin.mode = delta as u8;
        assert!(!expired_video_delta(&begin, limit, limit));
        assert!(expired_video_delta(&begin, at_offer, limit));
        begin.mode = key as u8;
        assert!(!expired_video_delta(&begin, at_offer, limit));
    }
    begin.mode = FrameMode::Tiles as u8;
    assert!(!expired_video_delta(&begin, at_offer, limit));
}

fn stream_stage(
    adaptive: &Adaptation,
    policy: &Policy,
    relayed: bool,
    hardware_video: bool,
) -> Stage {
    // H.264 adapts to the relay budget through its encoder bitrate and the
    // send limiter. Its cadence only needs the configured tier's ceiling.
    let stage = if relayed && hardware_video {
        adaptive.configured_stage(policy)
    } else {
        adaptive.stage(policy)
    };
    Stage {
        // Preserve capture geometry and keep direct routes at the requested cadence.
        max_edge: 0,
        max_fps: if relayed { stage.max_fps } else { 0 },
        min_kbps: 0,
        ..stage
    }
}

#[cfg(test)]
#[test]
fn relay_h264_cadence_uses_the_bandwidth_tier_during_pressure() {
    let policy = Policy::default();
    let mut adaptive = Adaptation::default();
    let profile = Some(rcremote::rate::adaptive::Profile::Balanced);
    adaptive.configure(&policy, profile, 20_000);

    // The first pressured window can put a new relay stream on the 30 FPS rung.
    adaptive.observe(&policy, policy.downgrade_percent, 30);
    for _ in 0..policy.recover_windows {
        adaptive.observe(&policy, policy.recover_percent + 1, 30);
    }
    let desktop = stream_stage(&adaptive, &policy, true, false);
    assert_eq!(desktop.max_fps, 30);
    assert_eq!(desktop.max_edge, 0);
    assert_eq!(stream_stage(&adaptive, &policy, false, false).max_fps, 0);
    let h264 = stream_stage(&adaptive, &policy, true, true);
    assert_eq!(h264.max_fps, 0);
    assert_eq!(h264.max_edge, 0);

    // A ceiling on the tier selected by the relay's effective bitrate still applies.
    adaptive.configure(&policy, profile, 4_000);
    adaptive.observe(&policy, policy.downgrade_percent, 30);
    assert_eq!(stream_stage(&adaptive, &policy, true, false).max_fps, 24);
    let limited_h264 = stream_stage(&adaptive, &policy, true, true);
    assert_eq!(limited_h264.max_fps, 30);
    assert_eq!(limited_h264.max_edge, 0);
    assert_eq!(stream_stage(&adaptive, &policy, false, true).max_fps, 0);
}

#[cfg(test)]
#[test]
fn successful_keyframe_confirmation_does_not_count_as_queue_pressure() {
    let mut window = StreamWindow { ticks: 10, ..StreamWindow::default() };
    window.queue.record(Duration::from_millis(10));
    window.confirm.record(Duration::from_millis(80));
    assert_eq!(window.pressure(Duration::from_millis(100)), 10);
    window.network_waits = 3;
    assert_eq!(window.pressure(Duration::from_millis(100)), 30);
    assert_eq!(window.rate_waits, 0);
}

struct PreparedFrame {
    begin: FrameBegin,
    tiles: Vec<TileDesc>,
    payload: Vec<u8>,
    data: Arc<Vec<u8>>,
    picture: Picture,
    next_tile: usize,
}

struct PendingFrame {
    frame: PreparedFrame,
    retry_slice: Option<DeltaSlice>,
    prepared_at: Instant,
}

struct Baseline<'a> {
    pixels: &'a [u8],
    damage: Option<&'a [[i32; 4]]>,
    last_partial_tile: Option<(usize, usize)>,
}

#[derive(Default)]
struct TickTimes {
    capture: Option<Duration>,
    encode: Option<Duration>,
    packetize: Option<Duration>,
    enqueue: Option<Duration>,
    confirm: Option<Duration>,
}

pub(crate) static INSTALLING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn run(ctx: PushCtx) -> Result<(), String> {
    let monitor = ctx.state.lock().unwrap().monitor;
    // The pre-login host captures the sign-in screen: this thread must live on
    // the Winlogon desktop for the lifetime of the session.
    let _winlogon = if crate::server::is_prelogin() {
        Some(crate::prelogin::Attached::attach().ok_or("无法附着登录桌面")?)
    } else {
        None
    };
    if !crate::server::is_prelogin() {
        crate::awake::refresh();
    }
    let mut cap = Capturer::new_with(monitor, ctx.cfg.force_gdi)?;
    let workers = std::thread::available_parallelism()
        .map(|n| (n.get() / 2).clamp(1, 8))
        .unwrap_or(2);
    let mut frame_id = 1u32;
    let mut epoch = 0u32;
    let policy = load_policy(ctx.cfg.media_policy.as_ref());
    let max_frame_age = Duration::from_millis(policy.max_frame_age_ms);
    let keyframe_deadline = Duration::from_millis(policy.keyframe_deadline_ms);
    let report_interval = Duration::from_millis(policy.sample_ms);
    let video = ctx.writer.lock().unwrap().video_sender().ok_or("画面需要 QUIC 会话")?;
    let mut previous_path = video.transport_stats();
    let path_sample_interval = Duration::from_millis(200);
    let mut next_path_sample = Instant::now();
    let mut path_observer = PathObserver::new(path_sample_interval);
    let mut path = PathObservation::InsufficientData;
    let mut adaptive = Adaptation::default();
    let mut previous = None::<(Picture, Arc<Vec<u8>>)>;
    let mut latest = None::<Arc<Vec<u8>>>;
    let gpu_enabled = std::env::var_os("RCR_GPU_ENCODE").as_deref() != Some(std::ffi::OsStr::new("0"));
    let mut gpu_allowed = gpu_enabled;
    let mut gpu_reported = false;
    let mut latest_needs_encoding = false;
    let mut last_partial_tile = None;
    let mut pending: Option<PendingFrame> = None;
    let mut display_change = None::<(DisplayChange, Instant, bool)>;
    let mut last_refresh_request = None::<(usize, u32)>;
    let mut limiter = RateLimiter::new(ctx.cfg.bitrate_kbps);
    let mut next_frame = Instant::now();
    let timer = timer::FrameTimer::new();
    let mut first_frame = silence::FirstFrame::default();
    let mut silence = silence::Watch::default();
    let mut capture_at = Instant::now();
    let mut last_report = Instant::now();
    let mut last_sent: Option<Instant> = None;
    let mut last_capture: Option<Instant> = None;
    let mut last_tick: Option<Instant> = None;
    let mut tick_times = TickTimes::default();
    let mut stalls = StallDetector::new(report_interval);
    let mut window = StreamWindow::default();
    let mut last_fps = 0;
    let mut need_keyframe = true;
    let mut recovery_ack = None::<(u32, Instant, bool)>;
    let mut waiting_for_stream = false;
    let mut encoding = None;
    let mut codec_epoch_pending = false;
    let video_session = ctx.session as u32;
    let mut bitrate_refresh = false;
    let mut hardware = h264::HardwareStream::default();
    let mut encoder_restart = EncoderRestart::default();
    let mut full_chroma = crate::full_chroma_session::Encoder::default();
    let mut desktop_waiting = false;
    let mut announced_install = false;
    let mut paused_at = Instant::now();
    let mut uac_hint = false;
    let mut next_prompt_probe = Instant::now();
    // Winlogon desktop label most recently announced to the controller.
    let mut secure_label = None::<u8>;
    let mut window_request = 0;
    let mut window_selected = false;
    let mut window_failed = false;
    let mut window_secure = None;
    let mut display_refresh = None;
    let mut refresh_monitor = None;

    loop {
        let installing = INSTALLING.load(Ordering::Acquire);
        if installing != announced_install {
            ctx.writer.lock().unwrap().send(&Frame::new(
                MsgType::HostUpdating, 0, vec![u8::from(installing)],
            )).map_err(|error| error.to_string())?;
            announced_install = installing;
        }
        let desktop_active = cap.poll_desktop();
        let (
            alive,
            target_fps,
            display_goal,
            quality,
            bitrate,
            paused,
            monitor,
            true_color,
            hardware_video,
            hevc,
            av1,
            desktop_codec,
            codec_revision,
            codec_request,
            profile,
            keyframe,
            display_request,
            desktop_interrupted_by_input,
            last_motion,
            window_selection,
        ) = {
            let mut s = ctx.state.lock().unwrap();
            (
                s.alive.load(Ordering::Acquire),
                s.fps,
                s.display_goal,
                s.quality,
                s.workspace_bitrate().0,
                s.paused,
                s.monitor,
                s.true_color,
                s.hardware_video,
                s.hevc,
                s.av1,
                s.desktop_codec,
                s.video_codec_revision,
                s.video_codec_request,
                s.stream_profile,
                std::mem::take(&mut s.want_keyframe),
                if desktop_active { s.display_request.take() } else { None },
                std::mem::take(&mut s.desktop_interrupted_by_input),
                s.last_motion,
                s.take_window_selection(),
            )
        };
        if !alive || util::is_shutdown() {
            break;
        }
        if desktop_interrupted_by_input {
            cap.interrupt_capture();
        }
        if let Some((request, target)) = window_selection {
            window_request = request;
            window_selected = target.is_some();
            window_failed = false;
            cap.select_window(target);
            if let Some((change, _, _)) = display_change.take() {
                if change.virtual_display {
                    last_refresh_request = None;
                }
                change.restore();
            }
        }
        let abandoned_virtual_change = !window_selected && monitor != cap.monitor_index
            && display_change.as_ref().is_some_and(|(change, ..)| change.virtual_display);
        if abandoned_virtual_change {
            if let Some((change, _, _)) = display_change.take() {
                change.restore();
            }
            last_refresh_request = None;
            cap.display_changed();
        }
        let secure = window_selected.then(crate::secure_desktop::active_secure_epoch).flatten();
        if window_secure != secure {
            cap.interrupt_capture();
        }
        window_secure = secure;
        let desktop_interrupted = cap.take_desktop_interruption();
        if desktop_interrupted || window_selection.is_some() || abandoned_virtual_change {
            last_capture = None;
            first_frame = silence::FirstFrame::default();
            previous = None;
            latest = None;
            pending = None;
            recovery_ack = None;
            latest_needs_encoding = false;
            last_sent = None;
            hardware = h264::HardwareStream::default();
            need_keyframe = true;
        }
        if desktop_interrupted {
            let mut state = ctx.state.lock().unwrap();
            state.block_desktop_input();
            state.clear_window_surface();
            drop(state);
            send_desktop_available(&ctx.writer, false)?;
            uac_hint = false;
            secure_label = None;
            next_prompt_probe = Instant::now();
            paused_at = next_prompt_probe;
            if !desktop_waiting {
                rcremote::info!("[host:{:016x}] desktop_paused", ctx.session);
            }
            desktop_waiting = true;
        }
        if !desktop_active {
            let now = Instant::now();
            if desktop_waiting && now >= next_prompt_probe {
                next_prompt_probe = now + Duration::from_millis(if paused_at.elapsed().as_secs() < 2 { 120 } else { 750 });
                let hint = crate::capture::uac_prompt_may_be_active();
                if hint != uac_hint {
                    ctx.writer.lock().unwrap().send(&Frame::new(
                        MsgType::DesktopPauseHint, 0, vec![u8::from(hint)],
                    )).map_err(|error| error.to_string())?;
                    uac_hint = hint;
                }
            }
            last_tick = None;
            path_observer.reset();
            path = PathObservation::InsufficientData;
            std::thread::sleep(Duration::from_millis(if paused_at.elapsed().as_secs() < 2 { 16 } else { 100 }));
            continue;
        }
        // Winlogon secure desktop streaming through the SYSTEM bridge: announce the
        // kind once per transition so the controller can label the picture. The
        // first byte stays 0 because the desktop is not paused; a paused desktop
        // keeps using the UAC probe hint below.
        if let Some(kind) = if crate::server::is_prelogin() {
            Some(crate::secure_desktop::SecureKind::Logon)
        } else {
            crate::secure_desktop::secure_kind()
        } {
            let label = match kind {
                crate::secure_desktop::SecureKind::Consent => 1u8,
                crate::secure_desktop::SecureKind::Logon => 2u8,
                crate::secure_desktop::SecureKind::Unknown => 3u8,
            };
            if secure_label != Some(label) {
                secure_label = Some(label);
                ctx.writer.lock().unwrap().send(&Frame::new(
                    MsgType::DesktopPauseHint, 0, vec![0, label],
                )).map_err(|error| error.to_string())?;
            }
        } else if secure_label.take().is_some() {
            ctx.writer.lock().unwrap().send(&Frame::new(
                MsgType::DesktopPauseHint, 0, vec![0, 0],
            )).map_err(|error| error.to_string())?;
        }
        if window_failed && window_secure.is_none() {
            std::thread::sleep(Duration::from_millis(60));
            continue;
        }
        adaptive.configure(&policy, profile, bitrate);
        let elapsed = last_report.elapsed();
        let refresh_source = (!window_selected && secure_label.is_none()
            && monitor != usize::from(ALL_MONITORS)).then_some(monitor);
        let previous_refresh = display_refresh;
        if refresh_monitor != refresh_source || elapsed >= report_interval {
            refresh_monitor = refresh_source;
            display_refresh = refresh_source.and_then(crate::display::refresh_hz);
        }
        let completed_window = if elapsed >= report_interval {
            if !paused && !desktop_waiting {
                adaptive.observe(&policy, window.pressure(elapsed), window.frames);
            }
            let completed = std::mem::take(&mut window);
            completed.report(&ctx, elapsed, cap.backend_name(), last_fps, previous_refresh, &video);
            let current = video.transport_stats();
            rcremote::info!("[host:{:016x}] quic_path window_ms={} observation={path:?} rtt_ms={} min_rtt_ms={} cwnd_bytes={} udp_tx_bytes={} packets_sent={} packets_lost={} bytes_lost={} congestion_events={}",
                ctx.session, elapsed.as_millis(), current.path.rtt.as_millis(), current.path.min_rtt.as_millis(), current.path.cwnd,
                current.udp_tx.bytes.saturating_sub(previous_path.udp_tx.bytes),
                current.path.sent_packets.saturating_sub(previous_path.path.sent_packets),
                current.path.lost_packets.saturating_sub(previous_path.path.lost_packets),
                current.path.lost_bytes.saturating_sub(previous_path.path.lost_bytes),
                current.path.congestion_events.saturating_sub(previous_path.path.congestion_events));
            previous_path = current;
            last_report = Instant::now();
            Some(completed)
        } else {
            None
        };
        let is_full_chroma = crate::full_chroma_session::is_full_chroma(desktop_codec);
        let stage = stream_stage(&adaptive, &policy, ctx.relayed, hardware_video || is_full_chroma);
        let fps = if stage.max_fps == 0 {
            target_fps
        } else {
            target_fps.min(stage.max_fps)
        };
        // Match hardware-video pacing to a single desktop display. Re-encoding
        // the previous picture at the requested rate wastes bandwidth and hides
        // the cadence that the controller can use for motion interpolation.
        let fps = if hardware_video { display_limited_fps(fps, display_refresh) } else { fps };
        let hardware_settings = (hardware_video || is_full_chroma).then_some((fps, bitrate));
        let encoder_settings = |(fps, limit)| {
            (fps, h264::target_bitrate(cap.width as u32, cap.height as u32, fps, limit))
        };
        let active_codec = if hardware_video { hardware_codec(hevc, av1) } else { desktop_codec };
        let codec_mode = (active_codec, codec_revision);
        let next_encoding = (true_color, quality, stage, hardware_settings, codec_mode);
        let (confirmed_keyframe, failed_frame) = video.take_frame_status(epoch);
        let expired_video = failed_frame.is_some();
        window.network_waits += u64::from(expired_video);
        window.failed_frames += u64::from(expired_video);
        if let Some((id, queued_at, secure_frame)) = recovery_ack {
            if confirmed_keyframe == Some(id) {
                let confirmed_in = queued_at.elapsed();
                rcremote::info!("video_keyframe_confirmed video_session=0x{video_session:08x} codec={active_codec} request={codec_request} epoch={epoch} frame_id={id} elapsed_ms={}", confirmed_in.as_millis());
                window.confirm.record(confirmed_in);
                tick_times.confirm = Some(confirmed_in);
                recovery_ack = None;
                if desktop_waiting {
                    let mut state = ctx.state.lock().unwrap();
                    // A brief Winlogon screen can disappear before its ACK arrives.
                    // Do not re-enable input on a different desktop.
                    let switched = !crate::server::is_prelogin()
                        && secure_frame != crate::secure_desktop::secure_active();
                    if switched || !state.resume_desktop_input() {
                        if let Some(request) = display_request {
                            state.display_request.get_or_insert(request);
                        }
                        drop(state);
                        // The desktop can switch again after the loop's first check.
                        // The ACK was consumed, so rebuild and send a new recovery frame.
                        cap.interrupt_capture();
                        continue;
                    }
                    drop(state);
                    send_desktop_available(&ctx.writer, true)?;
                    rcremote::info!("[host:{:016x}] desktop_resumed", ctx.session);
                    desktop_waiting = false;
                }
                if let Some((change, started, _)) = display_change.take() {
                    rcremote::info!("[host:{:016x}] display_mode_confirmed refresh_hz={} recovery_ms={}", ctx.session, change.refresh_hz, started.elapsed().as_millis());
                    change.confirm();
                }
            } else if failed_frame == Some(id) || queued_at.elapsed() >= keyframe_deadline {
                rcremote::warn2!("video_keyframe_confirmation_failed video_session=0x{video_session:08x} codec={active_codec} request={codec_request} epoch={epoch} frame_id={id} elapsed_ms={}", queued_at.elapsed().as_millis());
                recovery_ack = None;
                need_keyframe = true;
            }
        }
        let old_encoder = encoding.and_then(|(_, _, _, settings, _)| settings).map(encoder_settings);
        let new_encoder = hardware_settings.map(encoder_settings);
        let codec_changed = encoding.is_some_and(|(_, _, _, _, old_mode)| old_mode != codec_mode);
        let encoder_changed = codec_changed
            || old_encoder.map(|(fps, _)| fps) != new_encoder.map(|(fps, _)| fps);
        if encoder_changed {
            bitrate_refresh = false;
        } else if old_encoder != new_encoder {
            bitrate_refresh = true;
        }
        let settings_changed = encoding != Some(next_encoding);
        let expired_video = expired_video && recovery_ack.is_none();
        if encoder_changed && !hardware_video {
            // Hardware video does not establish a desktop-delta baseline.
            previous = None;
        }
        if encoder_changed {
            full_chroma = crate::full_chroma_session::Encoder::default();
            hardware = h264::HardwareStream::default();
        }
        if codec_changed {
            recovery_ack = None;
            last_partial_tile = None;
            gpu_allowed = gpu_enabled;
            gpu_reported = false;
            codec_epoch_pending = true;
        }
        if keyframe || expired_video || encoder_changed || (!hardware_video && settings_changed) {
            // Repeated requests can share the recovery IDR already waiting for
            // bandwidth or stream credit. A queued delta cannot repair a gap.
            if let Some(PendingFrame { frame, .. }) = pending.take_if(|pending| {
                let begin = &pending.frame.begin;
                encoder_changed || !need_keyframe || !begin.is_video() || !begin.is_keyframe()
            }) {
                need_keyframe |= frame.begin.is_video();
                latest_needs_encoding |= !frame.begin.is_video();
                recycle(&mut cap, frame.data);
            }
        }
        encoding = Some(next_encoding);
        need_keyframe |= keyframe || expired_video || encoder_changed;
        if let Some(expired) = pending.take_if(|item| {
            expired_video_delta(
                &item.frame.begin,
                item.prepared_at.elapsed(),
                max_frame_age.max(video.rtt().saturating_mul(3)),
            )
        }) {
            // Skipping a predictive unit invalidates its dependents. Recover
            // from a fresh IDR using the latest pixels, even on a static screen.
            window.replaced += 1;
            need_keyframe = true;
            recycle(&mut cap, expired.frame.data);
        }
        limiter.set_kbps(bitrate);
        cap.set_target_fps(fps);
        if last_fps != fps {
            next_frame = Instant::now();
            last_fps = fps;
            last_tick = None;
        }

        let display_request = display_request.filter(|_| !window_selected);
        let display_hz = display_goal.unwrap_or(target_fps);
        let adjust_virtual_refresh = display_goal.is_some() && epoch != 0 && !paused && !desktop_waiting
            && display_change.is_none()
            && refresh_source == Some(cap.monitor_index)
            && last_refresh_request != Some((monitor, display_hz));
        let automatic_change_pending = display_change.as_ref().is_some_and(|(_, _, automatic)| *automatic);
        if let Some(request) = display_request.filter(|(index, _)| {
            usize::from(*index) == monitor && automatic_change_pending
        }) {
            // Keep a user's resolution request queued while an automatic change recovers.
            ctx.state.lock().unwrap().display_request.get_or_insert(request);
        } else if display_request.is_some() || adjust_virtual_refresh {
            let automatic = display_request.is_none();
            let mode_started = Instant::now();
            // Use the FPS received from the controller, before applying host pacing caps.
            let result = match display_request {
                Some((index, resolution)) if usize::from(index) == monitor && display_change.is_none() => {
                    DisplayChange::apply(index, resolution, display_hz)
                }
                Some(_) => Err("请选择当前的单个远端屏幕，等待上一次切换完成".into()),
                None => DisplayChange::apply_virtual_refresh(monitor, display_hz),
            };
            if automatic || result.is_ok() {
                last_refresh_request = Some((monitor, display_hz));
            }
            match result {
                Ok(Some(change)) => {
                    rcremote::info!(
                        "[host:{:016x}] display_mode monitor={monitor} size={}x{} refresh_hz={} display_hz={display_hz} target_fps={target_fps} elapsed_ms={}",
                        ctx.session,
                        change.target.0,
                        change.target.1,
                        change.refresh_hz,
                        mode_started.elapsed().as_millis(),
                    );
                    last_capture = None;
                    display_refresh = Some(change.refresh_hz);
                    display_change = Some((change, Instant::now(), automatic));
                    pending = None;
                    previous = None;
                    latest = None;
                    hardware = h264::HardwareStream::default();
                    recovery_ack = None;
                    need_keyframe = true;
                    cap.display_changed();
                }
                Ok(None) => {}
                Err(error) if automatic => rcremote::warn2!(
                    "[host:{:016x}] virtual_refresh_failed monitor={monitor} display_hz={display_hz} error={error}",
                    ctx.session
                ),
                Err(error) => send_error(&ctx.writer, &error)?,
            }
        }
        if display_change
            .as_ref()
            .is_some_and(|(_, started, _)| started.elapsed() >= Duration::from_secs(6))
        {
            let (change, started, automatic) = display_change.take().unwrap();
            let restored = change.restore();
            display_refresh = refresh_source.and_then(crate::display::refresh_hz);
            rcremote::warn2!("[host:{:016x}] display_mode_unconfirmed restored={restored} recovery_ms={}", ctx.session, started.elapsed().as_millis());
            pending = None;
            previous = None;
            latest = None;
            hardware = h264::HardwareStream::default();
            recovery_ack = None;
            need_keyframe = true;
            cap.display_changed();
            if !automatic {
                send_error(
                    &ctx.writer,
                    if restored {
                        "新分辨率暂时无法采集，已恢复原分辨率"
                    } else {
                        "无法确认新分辨率的画面，请重新选择"
                    },
                )?;
            }
        }

        if !window_selected && monitor != cap.monitor_index {
            pending = None;
            if let Err(e) = cap.switch_monitor(monitor) {
                rcremote::warn2!(
                    "[host:{:016x}] switch_monitor_failed index={monitor} error={e}",
                    ctx.session
                );
                let mut state = ctx.state.lock().unwrap();
                if state.monitor == monitor {
                    state.monitor = cap.monitor_index;
                }
                drop(state);
                send_error(&ctx.writer, &format!("无法切换屏幕  /  {e}"))?;
            }
        }
        if paused {
            last_capture = None;
            last_sent = None;
            last_tick = None;
            path_observer.reset();
            path = PathObservation::InsufficientData;
            std::thread::sleep(Duration::from_millis(60));
            continue;
        }

        timer.sleep_until(next_frame);
        let start = Instant::now();
        let interval = Duration::from_secs_f64(1.0 / f64::from(fps));
        next_frame = next_video_tick(next_frame, start, interval);
        if start >= next_path_sample {
            path = path_observer.observe(start, &video.transport_stats());
            next_path_sample = start + path_sample_interval;
        }
        let last_times = std::mem::take(&mut tick_times);
        if let Some(event) = last_tick.replace(start).and_then(|previous| {
            stalls.observe_gap(previous, start, (interval * 3).max(Duration::from_millis(50)))
        }) {
            // The previous tick can be the last sample of the reporting window.
            let timings = completed_window.as_ref().unwrap_or(&window);
            let stages = [
                StallStage { name: "capture", elapsed: last_times.capture, window: Some(&timings.capture) },
                StallStage { name: "encode", elapsed: last_times.encode, window: Some(&timings.encode) },
                StallStage { name: "packetize", elapsed: last_times.packetize, window: None },
                StallStage { name: "enqueue", elapsed: last_times.enqueue, window: Some(&timings.queue) },
                StallStage { name: "confirm", elapsed: last_times.confirm, window: Some(&timings.confirm) },
            ];
            rcremote::info!(
                "[host:{:016x}] scheduler {} backend={} path={path:?}",
                ctx.session,
                event.snapshot(&stages, Some(video.rtt())),
                cap.backend_name(),
            );
        }
        window.ticks += 1;

        // An oversized update can borrow from the bitrate bucket. During debt,
        // poll capture at the frame-age interval to keep detecting display changes.
        let capture_due = capture_at.elapsed() >= max_frame_age || (waiting_for_stream && !hardware_video);
        waiting_for_stream = false;
        let rate_debt = previous.is_some()
            && !cap.needs_keyframe
            && !limiter.can_send_frame(wire_bytes(0, 0));
        window.rate_debt_ticks += u64::from(rate_debt);
        if rate_debt && !capture_due && recovery_ack.is_none() {
            window.rate_waits += u64::from(pending.is_some() || latest_needs_encoding);
            continue;
        }

        if pending.is_none() || capture_due || cap.needs_keyframe {
            // OS update regions refer to the last capture. Only narrow the
            // comparison if that exact capture is also the network baseline.
            let damage_matches_baseline = !need_keyframe
                && previous
                    .as_ref()
                    .zip(latest.as_ref())
                    .is_some_and(|((_, sent), captured)| Arc::ptr_eq(sent, captured));
            let gdi_source = (hardware_video && !desktop_waiting && display_change.is_none()
                && !cap.needs_keyframe && cap.backend_name() == "GDI")
                .then_some((cap.monitor_index, cap.origin, cap.width, cap.height));
            let capture_started = Instant::now();
            let grabbed = cap.grab_stream(damage_matches_baseline, hardware_video && gpu_allowed);
            if window_selected && cap.secure_epoch != window_secure {
                cap.interrupt_capture();
                continue;
            }
            if window_selected && window_secure.is_none() {
                if let Err(error) = &grabbed {
                    rcremote::warn2!("window_capture_failed video_session=0x{video_session:08x} error={error}");
                    ctx.state.lock().unwrap().clear_window_surface();
                    cap.select_window(None);
                    let mut payload = Writer::new();
                    payload.u32(window_request).str("");
                    ctx.writer.lock().unwrap().send(&Frame::new(MsgType::WindowSurface, 0, payload.finish()))
                        .map_err(|error| error.to_string())?;
                    window_failed = true;
                    continue;
                }
            }
            let capture_time = capture_started.elapsed();
            let acquisition = cap.take_dxgi_acquisitions();
            let silent = matches!(grabbed, Ok(None)) && acquisition.timeouts > 0
                && acquisition.pointer_only == 0 && !cap.needs_keyframe
                && last_motion.is_some_and(|t| t.elapsed() < Duration::from_millis(300));
            let starved = first_frame.observe(Instant::now(), cap.needs_keyframe
                && cap.backend_name() == "DXGI" && !cap.desktop_unavailable()
                && !crate::secure_desktop::secure_active() && matches!(grabbed, Ok(None)));
            let moving = silence.observe(Instant::now(), silent.then(|| silence::cursor(&cap)).flatten());
            if starved || moving {
                if starved {
                    crate::awake::refresh();
                }
                let fallback = cap.recover_silent_dxgi();
                rcremote::warn2!("video_dxgi_recovery video_session=0x{video_session:08x} first_frame={starved} motion={moving} gdi={fallback}");
                if fallback {
                    let _ = send_error(&ctx.writer, crate::client::CAPTURE_RECOVERY);
                }
                continue;
            }
            window.dxgi_pointer_only += acquisition.pointer_only;
            window.dxgi_timeouts += acquisition.timeouts;
            tick_times.capture = Some(capture_time);
            window.capture.record(capture_time);
            capture_at = start;
            if cap.desktop_unavailable() {
                continue;
            }
            let size = Resolution(cap.width as u16, cap.height as u16);
            let grabbed = match grabbed {
                Ok(Some(data)) if display_change.as_ref().is_some_and(|(change, ..)| size != change.target) => {
                    // DXGI may still return a frame from the previous mode.
                    // Keep the old viewport until pixels match the new mode.
                    if let Captured::Pixels(pixels) = data { cap.recycle(pixels); }
                    continue;
                }
                grabbed => grabbed,
            };
            // Announcing a new epoch invalidates the viewer's texture. Hold it
            // until capture has real pixels, even when DXGI reports idle forever.
            if cap.needs_keyframe && matches!(grabbed, Ok(None)) {
                window.idle += 1;
                continue;
            }
            if cap.needs_keyframe && matches!(grabbed, Ok(Some(_))) {
                previous = None;
                latest = None;
                latest_needs_encoding = false;
                pending = None;
                recovery_ack = None;
                last_partial_tile = None;
                let same_source = gdi_source == Some((cap.monitor_index, cap.origin, cap.width, cap.height));
                if same_source && cap.backend_name() == "DXGI" && matches!(&grabbed, Ok(Some(_))) {
                    hardware.restart_prediction_chain();
                } else {
                    hardware = h264::HardwareStream::default();
                }
                need_keyframe = true;
                cap.needs_keyframe = false;
                {
                    let mut state = ctx.state.lock().unwrap();
                    state.origin = cap.origin;
                    state.size = (cap.width, cap.height);
                }
                epoch = next_screen_epoch(epoch);
                ctx.state.lock().unwrap().set_window_surface(window_request, epoch, cap.window_surface, window_secure);
                send_screen_info(&ctx.writer, &cap, epoch, active_codec, codec_request, window_request)?;
                rcremote::info!("video_epoch_sent video_session=0x{video_session:08x} codec={active_codec} request={codec_request} epoch={epoch} width={} height={}", cap.width, cap.height);
                codec_epoch_pending = false;
                rcremote::info!(
                    "[host:{:016x}] screen backend={} monitor={} size={}x{} refresh_hz={}",
                    ctx.session,
                    cap.backend_name(),
                    cap.monitor_index,
                    cap.width,
                    cap.height,
                    crate::display::refresh_hz(cap.monitor_index).unwrap_or(0),
                );
            }
            if codec_epoch_pending && epoch != 0 && !cap.needs_keyframe {
                epoch = next_screen_epoch(epoch);
                ctx.state.lock().unwrap().set_window_surface(window_request, epoch, cap.window_surface, window_secure);
                send_screen_info(&ctx.writer, &cap, epoch, active_codec, codec_request, window_request)?;
                rcremote::info!("video_epoch_sent video_session=0x{video_session:08x} codec={active_codec} request={codec_request} epoch={epoch} width={} height={}", cap.width, cap.height);
                codec_epoch_pending = false;
            }

            let width = usize::from(size.0);
            let height = usize::from(size.1);
            let stride = cap.stride;
            let changed = match grabbed {
                Ok(Some(data)) => {
                    window.captured_frames.record(capture_time);
                    let captured_at = Instant::now();
                    if let Some(previous_capture) = last_capture.replace(captured_at) {
                        window.capture_gap.record(captured_at.duration_since(previous_capture));
                    }
                    // Keep one access unit while waiting for bandwidth. The next
                    // H.264 unit depends on it, even if a newer capture is ready.
                    if let Some(PendingFrame { frame, .. }) =
                        pending.take_if(|pending| !pending.frame.begin.is_video())
                    {
                        window.replaced += 1;
                        recycle(&mut cap, frame.data);
                    }
                    let pixels = match data {
                        Captured::Pixels(data) => Some(Arc::new(data)),
                        Captured::Texture => None,
                    };
                    if let Some(old) = std::mem::replace(&mut latest, pixels) {
                        recycle(&mut cap, old);
                    }
                    true
                }
                Ok(None) => {
                    if cap.consecutive_failures == 0 {
                        window.idle += 1;
                    } else {
                        window.faults += 1;
                    }
                    false
                }
                Err(_) if display_change.is_some() => {
                    window.faults += 1;
                    continue;
                }
                Err(e) => return Err(format!("采集失败: {e}")),
            };
            latest_needs_encoding |= changed;
            if recovery_ack.is_some() {
                // Keep capturing the freshest pixels. Dependent updates wait
                // for the recovery frame to be acknowledged by QUIC.
                continue;
            }
            if rate_debt && previous.is_some() {
                window.rate_waits += u64::from(pending.is_some() || latest_needs_encoding);
                continue;
            }
            let hardware_window = hardware_video && cap.window_surface.is_some();
            let picture = if hardware_window {
                Picture::hardware_window(width, height)
            } else if hardware_video || desktop_codec != VIDEO_CODEC_DESKTOP {
                Picture { width, height, format: codec::FMT_BGRA }
            } else {
                Picture::new(width, height, true_color, stage).for_update(
                    previous.as_ref().map(|(picture, _)| *picture),
                    need_keyframe || settings_changed,
                    MAX_FRAME_BYTES,
                )
            };
            let full = need_keyframe || previous.as_ref().is_none_or(|(sent, _)| *sent != picture);
            let texture = cap.texture().filter(|_| gpu_allowed && hardware_video && latest.is_none());
            if pending.is_none() && (latest_needs_encoding || full || bitrate_refresh || hardware.needs_input())
                && (texture.is_some() || latest.is_some())
            {
                let fresh_capture = latest_needs_encoding || (full && !hardware.needs_input());
                latest_needs_encoding = false;
                bitrate_refresh = false;
                let start = Instant::now();
                // GPU frames never feed the CPU scaler or delta path. Only their
                // compressed payload and metadata survive the synchronous submit.
                let data = latest.as_ref().map(|source| {
                    if hardware_window {
                        picture.window_hardware_pixels(source, width, height, stride)
                    } else {
                        picture.pixels(source, width, height, stride)
                    }
                }).unwrap_or_default();
                let damage = if damage_matches_baseline && changed && latest.as_ref().is_some_and(|source| Arc::ptr_eq(source, &data)) {
                    cap.damage()
                } else {
                    None
                };
                window.region_scans += u64::from(damage.is_some() && !full);
                let frame = if let Some(settings) = hardware_settings.filter(|_| hardware_video) {
                    window.cached_encode_ticks += u64::from(!fresh_capture);
                    match hardware.prepare(picture, data, texture, settings, frame_id, cap.monitor_index as u8, full, fresh_capture, active_codec) {
                        Ok(frame) => {
                            if texture.is_some() && !gpu_reported {
                                gpu_reported = true;
                                rcremote::info!("video_encoder_texture_input video_session=0x{video_session:08x} codec={active_codec} request={codec_request} epoch={epoch} gpu=1");
                            }
                            frame
                        }
                        Err(error) if (av1 || hevc) && hardware.can_restart_after(&error)
                            && encoder_restart.claim(codec_revision, Instant::now()) =>
                        {
                            let codec = stream_codec_label(true, hevc, av1, desktop_codec);
                            let target = h264::target_bitrate(width as u32, height as u32, settings.0, settings.1);
                            rcremote::warn2!("[host:{:016x}] {codec}_encoder_restart frame={frame_id} size={width}x{height} fps={} target_kbps={target} input={} reason={error}",
                                ctx.session, settings.0, if texture.is_some() { "texture" } else { "bgra" });
                            hardware = h264::HardwareStream::default();
                            need_keyframe = true;
                            continue;
                        }
                        Err(error) if texture.is_some() => {
                            // Reacquire the desktop and announce a fresh epoch before BGRA.
                            // A rejected texture can belong to a stale duplication session.
                            let codec = stream_codec_label(true, hevc, av1, desktop_codec);
                            rcremote::warn2!("[host:{:016x}] video_path=bgra_{codec} frame={frame_id} size={width}x{height} fps={fps} fallback={error}", ctx.session);
                            gpu_allowed = false;
                            cap.display_changed();
                            cap.needs_keyframe = true;
                            hardware = h264::HardwareStream::default();
                            previous = None;
                            need_keyframe = true;
                            continue;
                        }
                        Err(error) => {
                            let fallback = {
                                let mut state = ctx.state.lock().unwrap();
                                if state.hardware_video && state.video_codec_revision == codec_revision {
                                    state.video_codec_revision = codec_revision.wrapping_add(1);
                                    state.hardware_video = false;
                                    state.hevc = false;
                                    state.av1 = false;
                                    state.desktop_codec = VIDEO_CODEC_DESKTOP;
                                    state.want_keyframe = true;
                                    true
                                } else {
                                    false
                                }
                            };
                            if fallback {
                                ctx.writer.lock().unwrap().send(&Frame::new(
                                    MsgType::VideoCodec, codec_request, vec![VIDEO_CODEC_DESKTOP],
                                )).map_err(|error| error.to_string())?;
                            }
                            let codec = stream_codec_label(true, hevc, av1, desktop_codec);
                            let target = h264::target_bitrate(width as u32, height as u32, settings.0, settings.1);
                            rcremote::warn2!("video_encoder_unavailable video_session=0x{video_session:08x} codec={active_codec} request={codec_request} epoch={epoch} frame_id={frame_id} width={width} height={height} fps={} target_kbps={target} status={} hresult={} encoder={codec} reason={error}",
                                settings.0, u8::from(fallback), error.native_status().unwrap_or(0));
                            hardware = h264::HardwareStream::default();
                            need_keyframe = true;
                            continue;
                        }
                    }
                } else if is_full_chroma {
                    let target = h264::target_bitrate(picture.width as u32, picture.height as u32, fps, bitrate);
                    match full_chroma.encode(desktop_codec, [picture.width as u32, picture.height as u32],
                        fps, target, &data, full, frame_id, cap.monitor_index as u8) {
                        Ok(encoded) => Some(PreparedFrame { begin: encoded.begin, tiles: Vec::new(),
                            payload: encoded.bytes, data, picture, next_tile: 0 }),
                        Err(error) => {
                            full_chroma = crate::full_chroma_session::Encoder::default();
                            let fallback = {
                                let mut state = ctx.state.lock().unwrap();
                                if state.video_codec_revision == codec_revision && state.desktop_codec == desktop_codec {
                                    state.video_codec_revision = codec_revision.wrapping_add(1);
                                    state.desktop_codec = VIDEO_CODEC_DESKTOP;
                                    state.want_keyframe = true;
                                    true
                                } else { false }
                            };
                            if fallback {
                                ctx.writer.lock().unwrap().send(&Frame::new(MsgType::VideoCodec, codec_request,
                                    vec![VIDEO_CODEC_DESKTOP])).map_err(|e| e.to_string())?;
                            }
                            rcremote::warn2!("[host] full_chroma_encode_failed codec={desktop_codec} reason={error}");
                            need_keyframe = true;
                            continue;
                        }
                    }
                } else {
                    prepare_frame(
                        picture,
                        data,
                        previous.as_ref().filter(|_| !full).map(|(_, pixels)| Baseline {
                            pixels, damage, last_partial_tile,
                        }),
                        stage,
                        quality,
                        &policy,
                        workers,
                        frame_id,
                        cap.monitor_index as u8,
                        ctx.cfg.chunk_size,
                        MAX_FRAME_BYTES,
                        desktop_codec,
                    )
                };
                pending = frame.map(|frame| PendingFrame {
                    frame,
                    retry_slice: None,
                    prepared_at: start,
                });
                let encode_time = start.elapsed();
                tick_times.encode = Some(encode_time);
                window.encode.record(encode_time);
                window.unchanged += u64::from(pending.is_none() && !hardware.needs_input());
            }
        }

        let Some(PendingFrame { frame: prepared, .. }) = pending.as_ref() else {
            continue;
        };
        let full_bytes = wire_bytes(prepared.tiles.len(), prepared.payload.len());
        let burst_bytes = (u64::from(bitrate) * u64::from(policy.delta_burst_ms) / 8) as usize;
        let slice_end = if prepared.next_tile > 0
            || (ctx.relayed && burst_bytes != 0 && !need_keyframe
                && prepared.begin.mode == FrameMode::Tiles as u8 && full_bytes > burst_bytes)
        {
            // Preserve progress on an oversized tile and when a limit changes
            // in the middle of a delta. A normal burst fits inside the bucket.
            let target = if burst_bytes == 0 { usize::MAX } else { burst_bytes };
            let Some(end) = prepared.slice_end(target, limiter.allowance()) else {
                window.rate_waits += 1;
                continue;
            };
            Some(end)
        } else if previous.is_some() && !limiter.can_send_frame(full_bytes) {
            window.rate_waits += 1;
            continue;
        } else {
            None
        };
        {
            let state = ctx.state.lock().unwrap();
            if !state.alive.load(Ordering::Acquire) { break; }
            if state.video_codec_revision != codec_revision {
                need_keyframe = true;
                continue;
            }
        }
        if !cap.poll_desktop() {
            continue;
        }
        let end = slice_end.filter(|&end| end != prepared.tiles.len() || prepared.next_tile != 0);
        if ctx.relayed && (hardware_video || is_full_chroma) {
            let age_limit = max_frame_age.max(video.rtt().saturating_mul(3));
            if let Some(expired) = pending.take_if(|item| {
                expired_video_delta(&item.frame.begin, item.prepared_at.elapsed(), age_limit)
            }) {
                // Sleep and capture can exhaust the frame's remaining lifetime.
                window.replaced += 1;
                need_keyframe = true;
                recycle(&mut cap, expired.frame.data);
                continue;
            }
        }
        let mut offered = pending.take().unwrap();
        let (begin, tiles, payload) = if let Some(end) = end {
            let pack_started = Instant::now();
            let DeltaSlice { begin, tiles, payload, .. } =
                offered.take_delta_slice(end, frame_id, ctx.cfg.chunk_size);
            tick_times.packetize = Some(pack_started.elapsed());
            (begin, tiles, payload)
        } else {
            offered.retry_slice = None;
            let prepared = &mut offered.frame;
            (prepared.begin.clone(), std::mem::take(&mut prepared.tiles), std::mem::take(&mut prepared.payload))
        };
        let bytes = wire_bytes(tiles.len(), payload.len());
        let deadline = if need_keyframe {
            keyframe_deadline
        } else {
            max_frame_age.max(video.rtt().saturating_mul(3)).min(keyframe_deadline)
        };
        let payload_len = payload.len();
        let confirms_recovery = need_keyframe && begin.is_keyframe();
        let send_started = Instant::now();
        let delivery = match video.offer_owned(epoch, &begin, &tiles, payload, deadline, false) {
            Ok(OfferReport::Sent(report)) => report,
            Ok(OfferReport::StreamBusy(payload)) => {
                window.stream_credit_waits += 1;
                window.network_waits += 1;
                waiting_for_stream = true;
                if let Some(end) = end {
                    offered.retry_slice = Some(DeltaSlice { end, begin, tiles, payload });
                } else {
                    offered.frame.tiles = tiles;
                    offered.frame.payload = payload;
                }
                pending = Some(offered);
                continue;
            }
            Err(error) => {
                if !ctx.state.lock().unwrap().alive.load(Ordering::Acquire) || util::is_shutdown() {
                    break;
                }
                window.report(&ctx, last_report.elapsed(), cap.backend_name(), last_fps, display_refresh, &video);
                return Err(error.to_string());
            }
        };
        window.queue.record(delivery.queued_in);
        tick_times.enqueue = Some(delivery.queued_in);
        if delivery.delivered {
            limiter.consume(bytes);
        }
        if !delivery.delivered {
            if begin.is_keyframe() {
                rcremote::warn2!("video_keyframe_queue_failed video_session=0x{video_session:08x} codec={active_codec} request={codec_request} epoch={epoch} frame_id={} bytes={payload_len} elapsed_ms={}", begin.frame_id, send_started.elapsed().as_millis());
            }
            window.failed_frames += 1;
            window.network_waits += 1;
            need_keyframe = true;
            frame_id = frame_id.wrapping_add(1);
            latest_needs_encoding |= !begin.is_video();
            recycle(&mut cap, offered.frame.data);
            continue;
        }
        if confirms_recovery {
            recovery_ack = Some((begin.frame_id, send_started, cap.backend_name() == "Winlogon"));
            rcremote::info!("video_keyframe_queued video_session=0x{video_session:08x} codec={active_codec} request={codec_request} epoch={epoch} frame_id={} bytes={payload_len} elapsed_ms={}", begin.frame_id, send_started.elapsed().as_millis());
        }
        if let Some(previous) = last_sent.replace(Instant::now()) {
            window.send_gap.record(previous.elapsed());
        }
        window.frames += 1;
        window.last_sent_codec = Some(stream_codec_label(begin.is_video(), begin.is_hevc(), begin.is_av1(), desktop_codec));
        window.delta_slices += u64::from(end.is_some());
        need_keyframe = false;
        window.full += u64::from(begin.is_keyframe());
        window.bytes += payload_len as u64;
        if begin.is_keyframe() {
            window.keyframe_bytes += payload_len as u64;
        }
        window.header_bytes += (bytes - payload_len) as u64;
        ctx.stats.frames.fetch_add(1, Ordering::Relaxed);
        ctx.stats
            .bytes
            .fetch_add(payload_len as u64, Ordering::Relaxed);
        frame_id = frame_id.wrapping_add(1);
        let prepared = &mut offered.frame;
        if let Some(end) = end.filter(|&end| end < prepared.tiles.len()) {
            // Only advance the baseline over bytes already submitted. If a new
            // capture supersedes the remainder, its next comparison sees every
            // pixel that the controller is still missing.
            let (_, baseline) = previous.as_mut().expect("desktop delta requires a baseline");
            let tile = &prepared.tiles[end - 1];
            last_partial_tile = Some((
                usize::from(tile.y) / codec::TILE * codec::TILE,
                usize::from(tile.x) / codec::TILE * codec::TILE,
            ));
            prepared.apply_delta_slice(end, Arc::make_mut(baseline).as_mut_slice());
            pending = Some(offered);
        } else {
            last_partial_tile = None;
            let PreparedFrame { picture, data, .. } = offered.frame;
            if let Some((_, old)) = previous.replace((picture, data)) {
                recycle(&mut cap, old);
            }
        }
    }
    if window.capture.count() != 0
        || window.rate_waits != 0
        || window.rate_debt_ticks != 0
        || window.network_waits != 0
    {
        window.report(&ctx, last_report.elapsed(), cap.backend_name(), last_fps, display_refresh, &video);
    }
    Ok(())
}

fn recycle(cap: &mut Capturer, pixels: Arc<Vec<u8>>) {
    if let Ok(pixels) = Arc::try_unwrap(pixels) {
        cap.recycle(pixels);
    }
}

fn load_policy(override_policy: Option<&Policy>) -> Policy {
    if let Some(policy) = override_policy.filter(|policy| policy.validate().is_ok()) {
        return policy.clone();
    }
    let path = crate::paths::data_root().join("media-policy.json");
    match std::fs::read(&path) {
        Ok(bytes) => match serde_json::from_slice::<Policy>(&bytes) {
            Ok(policy) => match policy.validate() {
                Ok(()) => return policy,
                Err(error) => rcremote::warn2!("无效的画质策略 {} / {error}", path.display()),
            },
            Err(error) => rcremote::warn2!("无法解析画质策略 {} / {error}", path.display()),
        },
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            rcremote::warn2!("无法读取画质策略 {} / {error}", path.display());
        }
        Err(_) => {}
    }
    Policy::default()
}

#[allow(clippy::too_many_arguments)]
fn prepare_frame(
    picture: Picture,
    data: Arc<Vec<u8>>,
    previous: Option<Baseline<'_>>,
    stage: Stage,
    quality: u32,
    policy: &Policy,
    workers: usize,
    frame_id: u32,
    monitor: u8,
    chunk_size: usize,
    max_payload_bytes: usize,
    desktop_codec: u8,
) -> Option<PreparedFrame> {
    let Picture {
        width,
        height,
        format,
    } = picture;
    let stride = picture.stride();
    let raw = desktop_codec == VIDEO_CODEC_RAW;
    let lossless = desktop_codec == VIDEO_CODEC_LOSSLESS;
    let dirty = previous.as_ref().map(|baseline| match baseline.damage {
        Some(regions) => codec::detect_dirty_tiles_in_regions(
            baseline.pixels, &data, stride, width, height, codec::TILE, regions,
        ),
        None => codec::detect_dirty_tiles(baseline.pixels, &data, stride, width, height, codec::TILE),
    });
    if dirty.as_ref().is_some_and(Vec::is_empty) {
        return None;
    }
    let tile_count = width.div_ceil(codec::TILE) * height.div_ceil(codec::TILE);
    let delta = dirty
        .filter(|dirty| dirty.len() * 100 <= tile_count * policy.dense_tiles_percent as usize)
        .zip(previous.as_ref())
        .and_then(|(mut coarse, baseline)| {
            if let Some(last_tile) = baseline.last_partial_tile {
                let next = coarse.partition_point(|&(x, y, _, _)| (y, x) <= last_tile);
                coarse.rotate_left(next);
            }
            let encode = |dirty: &[codec::TileBounds]| {
                if raw {
                    return encode_raw_tiles(&data, stride, dirty, max_payload_bytes);
                }
                encode_tiles(
                    &data,
                    stride,
                    dirty,
                    workers,
                    format,
                    if lossless { stage.tile_zlib_level.max(1) } else { stage.tile_zlib_level },
                    max_payload_bytes,
                )
            };
            let (tiles, payload) = encode(&coarse)?;
            if coarse.len() <= 8 {
                // Only encode a second candidate when it covers fewer pixels.
                // At 32×32 this adds at most 32 KiB of BGRA input to encode.
                let fine = usize::from(policy.sparse_tile_size);
                let refined = codec::refine_dirty_tiles(baseline.pixels, &data, stride, &coarse, fine);
                if let Some((fine_tiles, fine_payload)) = refined.as_deref().and_then(encode) {
                    let fine_bytes = wire_bytes(fine_tiles.len(), fine_payload.len());
                    if fine_bytes <= wire_bytes(tiles.len(), payload.len()) {
                        return Some((policy.sparse_tile_size, fine_tiles, fine_payload));
                    }
                }
            }
            Some((codec::TILE as u16, tiles, payload))
        })
        .filter(|(_, tiles, payload)| {
            !raw || data.len() > max_payload_bytes
                || wire_bytes(tiles.len(), payload.len()) < wire_bytes(0, data.len())
        });
    let (sent_picture, mode, tile_size, tiles, payload) = if let Some((tile_size, tiles, payload)) = delta {
        (picture, FrameMode::Tiles, tile_size, tiles, payload)
    } else {
        let level = if stage.full_zlib_level > 0 {
            stage.full_zlib_level
        } else {
            let baseline = if previous.is_some() {
                2
            } else {
                (quality * 8 / 100 + 1).min(3)
            };
            codec::adaptive_level(baseline, width * height)
        };
        let (sent_picture, payload) = if raw {
            if data.len() > max_payload_bytes {
                return None;
            }
            (picture, data.as_ref().clone())
        } else if lossless {
            (picture, picture.encode_lossless(&data, level, max_payload_bytes)?)
        } else {
            picture.encode_full(&data, level, max_payload_bytes)?
        };
        (sent_picture, FrameMode::Full, codec::TILE as u16, Vec::new(), payload)
    };
    let begin = FrameBegin {
        frame_id,
        width: width as u16,
        height: height as u16,
        stride: stride as u32,
        fmt: sent_picture.format,
        chunks: payload.len().div_ceil(chunk_size) as u16,
        comp: u8::from(!raw),
        crc: util::crc32(&payload),
        monitor,
        ts_ms: util::now_ms(),
        mode: mode as u8,
        tile: tile_size,
        tile_count: tiles.len() as u16,
    };
    Some(PreparedFrame {
        begin,
        tiles,
        payload,
        data,
        picture: sent_picture,
        next_tile: 0,
    })
}

fn send_desktop_available(writer: &Mutex<ConnWriter>, available: bool) -> Result<(), String> {
    writer.lock().unwrap().send(&Frame::new(MsgType::DesktopAvailable, 0, vec![u8::from(available)]))
        .map_err(|error| error.to_string())
}

fn send_error(writer: &Mutex<ConnWriter>, error: &str) -> Result<(), String> {
    let mut message = Writer::new();
    message.str(error);
    writer
        .lock()
        .unwrap()
        .send(&Frame::new(MsgType::Error, 0, message.finish()))
        .map_err(|error| error.to_string())
}

fn encode_tiles(
    data: &[u8],
    stride: usize,
    dirty: &[(usize, usize, usize, usize)],
    workers: usize,
    format: u8,
    zlib_level: u32,
    max_payload_bytes: usize,
) -> Option<(Vec<TileDesc>, Vec<u8>)> {
    let bodies = codec::compress_desktop_tiles(data, stride, dirty, format, workers, zlib_level);
    let payload_bytes = bodies.iter().map(Vec::len).sum();
    if payload_bytes > max_payload_bytes {
        return None;
    }
    let mut tiles = Vec::with_capacity(dirty.len());
    let mut payload = Vec::with_capacity(payload_bytes);
    for (body, &(x, y, w, h)) in bodies.into_iter().zip(dirty) {
        tiles.push(TileDesc {
            x: x as u16,
            y: y as u16,
            w: w as u16,
            h: h as u16,
            off: payload.len() as u32,
            len: body.len() as u32,
        });
        payload.extend_from_slice(&body);
    }
    Some((tiles, payload))
}

fn encode_raw_tiles(
    data: &[u8],
    stride: usize,
    dirty: &[codec::TileBounds],
    max_payload_bytes: usize,
) -> Option<(Vec<TileDesc>, Vec<u8>)> {
    let payload_bytes: usize = dirty.iter().map(|&(_, _, w, h)| w * h * 4).sum();
    if payload_bytes > max_payload_bytes {
        return None;
    }
    let mut tiles = Vec::with_capacity(dirty.len());
    let mut payload = Vec::with_capacity(payload_bytes);
    for &(x, y, w, h) in dirty {
        let row_bytes = w * 4;
        tiles.push(TileDesc {
            x: x as u16,
            y: y as u16,
            w: w as u16,
            h: h as u16,
            off: payload.len() as u32,
            len: (row_bytes * h) as u32,
        });
        for row in y..y + h {
            let start = row * stride + x * 4;
            payload.extend_from_slice(&data[start..start + row_bytes]);
        }
    }
    Some((tiles, payload))
}

fn next_screen_epoch(epoch: u32) -> u32 {
    if epoch >= crate::window_workspace::EXTRA_EPOCH_START - 1 { 1 } else { epoch + 1 }
}

fn send_screen_info(
    writer: &Mutex<ConnWriter>,
    cap: &Capturer,
    epoch: u32,
    video_codec: u8,
    codec_request: u32,
    window_request: u32,
) -> Result<(), String> {
    let mut w = Writer::new();
    let monitors = crate::capture::enumerate_monitor_infos();
    w.u16(cap.width as u16)
        .u16(cap.height as u16)
        .u8(codec::FMT_RGB565)
        .u16(cap.monitor_index as u16)
        .u8(monitors.len() as u8);
    for m in &monitors {
        w.str(&m.name)
            .i32(m.x)
            .i32(m.y)
            .i32(m.width)
            .i32(m.height)
            .u8(u8::from(m.primary));
    }
    w.i32(cap.origin.0).i32(cap.origin.1);
    let modes = DisplayModes::enumerate(cap.monitor_index as u8, &monitors);
    let mut tx = writer.lock().unwrap();
    if window_request != 0 {
        let title = cap.window_surface.map(|window| window.title()).map(|title| {
            if title.is_empty() { crate::tr!("远端窗口", "Remote window").to_owned() } else { title }
        }).unwrap_or_default();
        let mut payload = Writer::new();
        payload.u32(window_request).str(&title);
        tx.send(&Frame::new(MsgType::WindowSurface, epoch, payload.finish()))
            .map_err(|error| error.to_string())?;
    }
    if codec_request != 0 {
        let mut payload = vec![VIDEO_CODEC_EPOCH, video_codec];
        payload.extend_from_slice(&epoch.to_le_bytes());
        tx.send(&Frame::new(MsgType::VideoCodec, codec_request, payload))
            .map_err(|error| error.to_string())?;
    }
    tx.send(&Frame::new(MsgType::ScreenInfo, epoch, w.finish()))
        .and_then(|_| tx.send(&Frame::new(MsgType::DisplayModes, 0, modes.encode())))
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires an active Windows desktop below 59 Hz and hardware HEVC"]
    fn hardware_loopback_paces_to_the_display_refresh() {
        use crate::client::{self, NetEvent, VideoMode};
        use crate::server::ServerConfig;
        use rcremote::rate::adaptive::Profile;

        let refresh = crate::display::refresh_hz(0).filter(|hz| *hz < 59).unwrap();
        let listener = rcremote::quic::Listener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let token = rcremote::crypto::gen_token();
        let config = ServerConfig {
            token: Arc::new(Mutex::new(token.clone())),
            fps: 60,
            ..ServerConfig::default()
        };
        std::thread::spawn(move || crate::server::run_listener(Arc::new(config), listener).unwrap());
        let transport = rcremote::quic::QuicTransport::connect(
            &address.to_string(), Duration::from_secs(5), &Default::default(),
        ).unwrap();
        let mut connection = rcremote::net::Conn::new(Box::new(transport)).unwrap();
        let version = rcremote::session::authenticate_client(&mut connection, "cadence fixture", &token, true).unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let handle = client::start_authenticated_for_test(connection, version, send);
        handle.set_gpu_decode_enabled(true);
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut frames = 0;
        let mut reports = 0;
        let mut announcements = Vec::new();
        while let Ok(event) = receive.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            match event {
                NetEvent::Frame(slot) => {
                    if let Some(frame) = slot.lock().unwrap().take().filter(|f| f.codec_label == "hevc") {
                        assert!(frame.hardware_video);
                        frames += 1;
                    }
                }
                NetEvent::ServerStat { fps, timings, .. } if frames > 0 && fps > 0 => {
                    assert_eq!(timings.display_hz, Some(u64::from(refresh)));
                    let capture = timings.capture_fps_tenths.unwrap() as f64 / 10.0;
                    println!("Loopback display={refresh} Hz, capture={capture:.1} FPS, sent={fps} FPS");
                    assert!(fps <= refresh + 1);
                    reports += 1;
                    if reports == 1 { INSTALLING.store(true, Ordering::Release); }
                    if reports == 3 { break; }
                }
                NetEvent::HostUpdating(active) => {
                    announcements.push(active);
                    if active { INSTALLING.store(false, Ordering::Release); }
                }
                NetEvent::ConnectionFailed(error) | NetEvent::Disconnected(error) => panic!("{error}"),
                _ => {}
            }
            if handle.video_mode() != VideoMode::Hevc && handle.supports_mode(VideoMode::Hevc) {
                handle.set_video_mode(VideoMode::Hevc);
                handle.set_quality(78, 60, 20_000, true, false, Profile::Balanced);
            }
            assert!(Instant::now() < deadline, "timed out waiting for hardware capture");
        }
        handle.disconnect();
        assert_eq!(announcements, [true, false]);
        assert_eq!(reports, 3, "expected repeated HEVC reports at the detected refresh rate");
    }

    #[test]
    #[ignore = "requires an active Windows desktop with changing pixels"]
    fn dxgi_damage_matches_full_scan_on_the_live_desktop() {
        let mut capture = crate::dxgi::DxgiCapturer::new(0).unwrap();
        let (width, height) = (capture.width as usize, capture.height as usize);
        let stride = capture.stride;
        let mut previous = None::<Vec<u8>>;
        let mut checked = 0;
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(8) && checked < 12 {
            if !capture.grab_with_damage(true).unwrap() {
                continue;
            }
            let current = capture.take_frame();
            if let (Some(base), Some(regions)) = (&previous, capture.damage()) {
                let full = codec::detect_dirty_tiles(base, &current, stride, width, height, codec::TILE);
                let bounded = codec::detect_dirty_tiles_in_regions(
                    base, &current, stride, width, height, codec::TILE, regions,
                );
                assert_eq!(bounded, full);
                checked += 1;
            }
            if let Some(old) = previous.replace(current) {
                capture.recycle(old);
            }
        }
        assert!(checked > 0, "no desktop changes to compare");
        println!("Compared {checked} DXGI frames at {width}x{height}");
    }

    #[test]
    fn scaled_keyframe_and_fresh_delta_use_the_last_delivered_baseline() {
        let stage = Stage {
            max_edge: 320,
            standard_color: true,
            tile_zlib_level: 1,
            ..Stage::default()
        };
        let (width, height) = (640, 360);
        let picture = Picture::new(width, height, true, stage);
        let original = Arc::new([0, 0, 0, 255].repeat(width * height));
        let initial = picture.pixels(&original, width, height, width * 4);
        let first = prepare_frame(
            picture,
            initial.clone(),
            None,
            stage,
            78,
            &Policy::default(),
            1,
            1,
            0,
            96 * 1024,
            MAX_FRAME_BYTES,
            VIDEO_CODEC_DESKTOP,
        )
        .unwrap();
        let mut discarded = original.as_ref().clone();
        discarded[..8].copy_from_slice(&[0, 0, 255, 255, 0, 0, 255, 255]);
        let old = picture.pixels(&Arc::new(discarded), width, height, width * 4);
        assert!(prepare_frame(
            picture,
            old,
            Some(Baseline { pixels: &initial, damage: None, last_partial_tile: None }),
            stage,
            78,
            &Policy::default(),
            1,
            2,
            0,
            96 * 1024,
            MAX_FRAME_BYTES,
            VIDEO_CODEC_DESKTOP,
        )
        .is_some());
        let mut current = original.as_ref().clone();
        let offset = (width * 2 + 320) * 4;
        current[offset..offset + 8].copy_from_slice(&[255, 0, 0, 255, 255, 0, 0, 255]);
        let newest = picture.pixels(&Arc::new(current), width, height, width * 4);
        let update = prepare_frame(
            picture,
            newest,
            Some(Baseline { pixels: &initial, damage: None, last_partial_tile: None }),
            stage,
            78,
            &Policy::default(),
            1,
            2,
            0,
            96 * 1024,
            MAX_FRAME_BYTES,
            VIDEO_CODEC_DESKTOP,
        )
        .unwrap();
        assert_eq!(update.begin.tile, Policy::default().sparse_tile_size);
        let mut assembler = rcremote::assembler::FrameAssembler::new();
        assembler
            .assemble(&first.begin, &first.tiles, &first.payload)
            .unwrap()
            .unwrap();
        let result = assembler
            .assemble(&update.begin, &update.tiles, &update.payload)
            .unwrap()
            .unwrap();
        assert_eq!(&result[..4], &[0, 0, 0, 255]);
        assert!(result[(picture.width + 160) * 4] > 0);
        assert_eq!((assembler.width, assembler.height), (320, 180));
    }

    #[test]
    fn desktop_tile_refinement_keeps_the_smaller_wire_frame_at_a_clipped_edge() {
        let (width, height) = (97, 96);
        let picture = Picture::new(width, height, true, Stage::default());
        let mut pixels = [0, 255, 0, 255].repeat(width * height);
        for y in 64..height {
            for x in 95..width {
                let offset = (y * width + x) * 4;
                pixels[offset..offset + 4].copy_from_slice(&[1, 255, 1, 255]);
            }
        }
        let mut previous = pixels.clone();
        previous[(64 * width + 64) * 4] = 2;

        // Including the last column turns each trailing pair of literals into a run.
        let (_, fine_payload) = encode_tiles(
            &pixels,
            picture.stride(),
            &[(64, 64, 32, 32)],
            1,
            picture.format,
            0,
            MAX_FRAME_BYTES,
        )
        .unwrap();
        assert_eq!(fine_payload.len(), 197);

        let update = prepare_frame(
            picture,
            Arc::new(pixels),
            Some(Baseline {
                pixels: &previous,
                damage: None,
                last_partial_tile: None,
            }),
            Stage::default(),
            78,
            &Policy::default(),
            1,
            2,
            0,
            96 * 1024,
            MAX_FRAME_BYTES,
            VIDEO_CODEC_DESKTOP,
        )
        .unwrap();
        assert_eq!(update.begin.mode, FrameMode::Tiles as u8);
        assert_eq!(update.begin.tile, codec::TILE as u16);
        assert_eq!(update.payload.len(), 167);
        let [tile] = update.tiles.as_slice() else {
            panic!("expected one edge tile");
        };
        assert_eq!((tile.x, tile.y, tile.w, tile.h), (64, 64, 33, 32));
    }

    #[test]
    fn desktop_tile_payload_over_the_limit_falls_back_to_a_full_frame() {
        let stage = Stage::default();
        let picture = Picture::new(32, 32, true, stage);
        let pixels = Arc::new([12, 23, 34, 255].repeat(picture.width * picture.height));
        let previous = vec![0; pixels.len()];
        let policy = Policy {
            dense_tiles_percent: 100,
            ..Policy::default()
        };
        // Both RLE planes alternate bytes, so the tile needs a raw marker.
        let prepare = |max_payload_bytes| {
            prepare_frame(
                picture,
                pixels.clone(),
                Some(Baseline {
                    pixels: &previous,
                    damage: None,
                    last_partial_tile: None,
                }),
                stage,
                78,
                &policy,
                1,
                2,
                0,
                96 * 1024,
                max_payload_bytes,
                VIDEO_CODEC_DESKTOP,
            )
            .unwrap()
        };
        let at_limit = prepare(pixels.len() + 1);
        assert_eq!(at_limit.begin.mode, FrameMode::Tiles as u8);
        assert_eq!(at_limit.payload.len(), pixels.len() + 1);

        let fallback = prepare(pixels.len());
        assert_eq!(fallback.begin.mode, FrameMode::Full as u8);
        assert_eq!(fallback.begin.tile_count, 0);
        assert!(fallback.tiles.is_empty());
        assert!(fallback.payload.len() <= pixels.len());
        let mut assembler = rcremote::assembler::FrameAssembler::new();
        let assembled = assembler
            .assemble(&fallback.begin, &fallback.tiles, &fallback.payload)
            .unwrap()
            .unwrap();
        assert_eq!(assembled.as_slice(), pixels.as_slice());
    }

    #[test]
    fn true_color_preserves_pixels_and_switching_requires_a_keyframe() {
        let mut assembler = rcremote::assembler::FrameAssembler::new();
        let original = [12, 23, 34, 255, 45, 56, 67, 255];
        let updated = [12, 23, 34, 255, 96, 87, 78, 255];
        let mut begin = FrameBegin {
            frame_id: 1,
            width: 2,
            height: 1,
            stride: 8,
            fmt: codec::FMT_BGRA,
            chunks: 1,
            comp: 1,
            crc: 0,
            monitor: 0,
            ts_ms: 0,
            mode: FrameMode::Full as u8,
            tile: codec::TILE as u16,
            tile_count: 0,
        };
        let first = assembler.assemble(&begin, &[], &original).unwrap().unwrap();
        assert_eq!(first.as_slice(), original);
        let (tiles, payload) = encode_tiles(
            &updated,
            8,
            &[(1, 0, 1, 1)],
            1,
            codec::FMT_BGRA,
            0,
            MAX_FRAME_BYTES,
        )
        .unwrap();
        begin.frame_id += 1;
        begin.mode = FrameMode::Tiles as u8;
        begin.tile_count = 1;
        assert_eq!(
            assembler
                .assemble(&begin, &tiles, &payload)
                .unwrap()
                .unwrap()
                .as_slice(),
            updated
        );
        assert_eq!(first.as_slice(), original);
        begin.fmt = codec::FMT_RGB565;
        begin.frame_id += 1;
        assert!(assembler
            .assemble(&begin, &tiles, &payload)
            .unwrap()
            .is_none());
        begin.mode = FrameMode::Full as u8;
        begin.tile_count = 0;
        assert!(assembler.assemble(&begin, &[], &[0; 4]).unwrap().is_some());
    }

    #[test]
    fn negotiated_bgra_encodes_exact_full_frames_and_tiles_under_pressure() {
        let picture = Picture {
            width: codec::TILE * 2 + 1,
            height: codec::TILE,
            format: codec::FMT_BGRA,
        };
        let initial = Arc::new([12, 23, 34, 45].repeat(picture.width * picture.height));
        let mut changed = initial.as_ref().clone();
        for row in changed.chunks_exact_mut(picture.stride()) {
            row[picture.stride() - 4..].copy_from_slice(&[65, 76, 87, 98]);
        }
        let changed = Arc::new(changed);
        let stage = Stage { standard_color: true, ..Stage::default() };
        let policy = Policy::default();

        for mode in [VIDEO_CODEC_RAW, VIDEO_CODEC_LOSSLESS] {
            let prepare = |data, previous, id, limit| {
                prepare_frame(picture, data, previous, stage, 80, &policy, 1, id, 0,
                    96 * 1024, limit, mode)
            };
            let key = prepare(initial.clone(), None, 1, MAX_FRAME_BYTES).unwrap();
            let delta = prepare(changed.clone(), Some(Baseline {
                pixels: &initial, damage: None, last_partial_tile: None,
            }), 2, MAX_FRAME_BYTES).unwrap();
            assert!(key.begin.is_keyframe());
            assert_eq!(delta.begin.mode, FrameMode::Tiles as u8);
            assert_eq!(key.begin.comp, u8::from(mode == VIDEO_CODEC_LOSSLESS));
            if mode == VIDEO_CODEC_LOSSLESS {
                assert!(key.payload.len() < initial.len());
                assert!(delta.payload.len() < picture.height * 4);
            } else {
                assert_eq!(key.payload, *initial);
                assert_eq!(delta.payload.len(), picture.height * 4);
            }
            assert!(prepare(initial.clone(), None, 3, 1).is_none());
            let mut assembler = rcremote::assembler::FrameAssembler::new();
            for (frame, expected) in [(key, &initial), (delta, &changed)] {
                assert_eq!(frame.begin.fmt, codec::FMT_BGRA);
                assert!(assembler.assemble(&frame.begin, &frame.tiles, &frame.payload).unwrap().is_some());
                assert_eq!(assembler.canvas(), expected.as_slice());
            }
        }
    }

    #[test]
    fn complete_delta_contains_every_changed_row() {
        let width = codec::TILE * 2;
        let height = codec::TILE * 2;
        let stride = width * 4;
        let mut before = vec![0; stride * height];
        for pixel in before.chunks_exact_mut(4) {
            pixel[3] = 255;
        }
        let after = vec![255; stride * height];
        let dirty = codec::detect_dirty_tiles(&before, &after, stride, width, height, codec::TILE);
        let (tiles, payload) =
            encode_tiles(&after, stride, &dirty, 1, codec::FMT_BGRA, 0, MAX_FRAME_BYTES).unwrap();
        assert_eq!(tiles.len(), 4);
        let mut assembler = rcremote::assembler::FrameAssembler::new();
        let mut begin = FrameBegin {
            frame_id: 1,
            width: width as u16,
            height: height as u16,
            stride: stride as u32,
            fmt: codec::FMT_BGRA,
            chunks: 1,
            comp: 1,
            crc: 0,
            monitor: 0,
            ts_ms: 0,
            mode: FrameMode::Full as u8,
            tile: codec::TILE as u16,
            tile_count: 0,
        };
        assembler.assemble(&begin, &[], &before).unwrap().unwrap();
        begin.frame_id = 2;
        begin.mode = FrameMode::Tiles as u8;
        begin.tile_count = tiles.len() as u16;
        let assembled = assembler
            .assemble(&begin, &tiles, &payload)
            .unwrap()
            .unwrap();
        assert_eq!(assembled.as_slice(), after);
    }
}
