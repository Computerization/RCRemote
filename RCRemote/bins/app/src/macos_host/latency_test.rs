use super::*;
use rcremote::codec::FrameMode;
use rcremote::proto::{Reader, VIDEO_CODEC_EPOCH, VIDEO_CODEC_H264, VIDEO_CODEC_HEVC};
use rcremote::rate::adaptive::Profile;
use std::collections::VecDeque;
use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::mpsc;
use std::time::Instant;

mod synthetic;
mod text_scene;

#[derive(Default)]
pub(super) struct EncoderTimeoutInjection {
    pub(super) remaining: AtomicU8,
    pub(super) started: AtomicBool,
    pub(super) deadline_ms: AtomicU32,
}

#[derive(Default)]
pub(super) struct PreparedRecoveryProbe(AtomicU8);

impl PreparedRecoveryProbe {
    const ARMED: u8 = 1;
    const PREPARED: u8 = 2;

    pub(super) fn enter(&self) -> bool {
        self.0.compare_exchange(Self::ARMED, Self::PREPARED, Ordering::AcqRel, Ordering::Acquire).is_ok()
    }

    fn wait_for_preparation(&self) {
        assert_ne!(self.0.swap(Self::ARMED, Ordering::AcqRel), Self::ARMED);
        let deadline = Instant::now() + Duration::from_secs(2);
        while self.0.load(Ordering::Acquire) != Self::PREPARED {
            assert!(Instant::now() < deadline, "encoder did not reach the prepared surface");
            thread::sleep(Duration::from_micros(250));
        }
    }
}

extern "C" {
    pub(super) fn mach_absolute_time() -> u64;
    fn clock_gettime_nsec_np(clock_id: u32) -> u64;
}

pub(super) struct Sample {
    pub(super) at: Instant,
    pub(super) timing: native::CaptureTiming,
    pub(super) fps: u32,
    pub(super) encode_time: Duration,
    pub(super) capture_to_encode_us: Option<u64>,
    pub(super) frame_check_wait: Duration,
    pub(super) input_advance: bool,
    pub(super) keyframe: bool,
    pub(super) sent: Option<SendTiming>,
}

pub(super) struct SendTiming {
    pub(super) epoch: u32,
    pub(super) id: u32,
    pub(super) queued_at: Instant,
    pub(super) recovery_received_at: Option<Instant>,
    pub(super) promoted_recovery: bool,
    pub(super) recovery_ack_deferred: bool,
    pub(super) recovery_gate_wait: Duration,
    pub(super) display_to_queue_us: Option<u64>,
    pub(super) capture_to_queue_us: Option<u64>,
    pub(super) rtt: Duration,
    pub(super) delivered: bool,
    pub(super) wire_bytes: usize,
    pub(super) fixture: Option<(usize, bool)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum InputProbe {
    Pointer(bool),
    Keyboard(bool),
}

impl InputProbe {
    pub(super) fn from_input(command: &Input) -> Option<Self> {
        match command {
            Input::Move(480 | 956, 620) => Some(Self::Pointer(false)),
            Input::Move(1440 | 964, 620) => Some(Self::Pointer(true)),
            Input::Key(0x25, true) => Some(Self::Keyboard(false)),
            Input::Key(0x27, true) => Some(Self::Keyboard(true)),
            _ => None,
        }
    }
}

pub(super) struct InputSample {
    pub(super) probe: InputProbe,
    pub(super) received_at: Instant,
    pub(super) posted_at: Instant,
    pub(super) posted_ticks: u64,
    pub(super) prioritized: bool,
}

fn percentile(values: &mut [u64], percent: usize) -> f64 {
    values.sort_unstable();
    values[(values.len() * percent).div_ceil(100) - 1] as f64 / 1_000.0
}

#[test]
#[ignore = "requires the native mouse-response fixture, an unlocked desktop, screen recording and accessibility"]
fn direct_mouse_movement_to_decoded_pixels() {
    input_to_decoded_pixels(false);
}

// The child signals readiness only once its view is first responder, and
// exits on focus loss. Never post keys to an unattended desktop on startup.
struct KeyFixture(Child, Option<(usize, usize)>);

impl KeyFixture {
    fn start() -> Self {
        use std::io::Read;
        let path = std::env::var_os("RCR_LATENCY_INPUT_FIXTURE")
            .expect("compile native/tests/macos_latency_input.swift and set RCR_LATENCY_INPUT_FIXTURE");
        let mut fixture = Self(Command::new(path).arg("--keyboard").stdout(Stdio::piped()).spawn().unwrap(), None);
        let mut pipe = fixture.0.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut reply = [0; 6];
            let _ = tx.send(pipe.read_exact(&mut reply).is_ok() && &reply == b"ready\n");
        });
        assert!(rx.recv_timeout(Duration::from_secs(5)).unwrap_or(false), "keyboard fixture did not acquire focus");
        fixture
    }
}

impl Drop for KeyFixture {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
#[ignore = "requires a compiled AppKit input fixture, an unlocked desktop, screen recording and accessibility"]
fn direct_keyboard_to_decoded_pixels() {
    input_to_decoded_pixels(true);
}

fn input_to_decoded_pixels(keyboard: bool) {
    let fixture = keyboard.then(KeyFixture::start);
    input_trials(keyboard, fixture, "real-screen", native_authorized, None, None, |samples, input_samples| {
        let mut capture = native::Capture::start(CaptureSize::Compact)?;
        capture.measurements = Some(samples);
        capture.input_measurements = Some(input_samples);
        Ok(capture)
    });
}

#[derive(Clone)]
pub(super) struct QuietInput(Arc<Mutex<std::process::ChildStdin>>);

impl QuietInput {
    pub(super) fn send(&self, input: &Input) -> bool {
        use std::io::Write;
        let Some(right) = (match input {
            Input::Move(x, _) => Some(*x >= 960),
            Input::Key(0x25, true) => Some(false),
            Input::Key(0x27, true) => Some(true),
            _ => None,
        }) else { return true };
        self.0.lock().unwrap().write_all(if right { b"right\n" } else { b"left\n" }).is_ok()
    }
}

fn start_quiet_fixture() -> (KeyFixture, QuietInput, u32, i32) {
    use std::io::{BufRead, BufReader};
    let path = std::env::var_os("RCR_LATENCY_QUIET_FIXTURE").expect("compile QuietFixture.swift");
    let mut fixture = KeyFixture(Command::new(path)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap(), None);
    let pipe = fixture.0.stdin.take().expect("fixture stdin");
    let output = fixture.0.stdout.take().expect("fixture stdout");
    let (tx, rx) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let mut lines = BufReader::new(output).lines();
        if let Some(Ok(ready)) = lines.next() {
            let _ = tx.send(ready);
        }
        for message in lines.map_while(Result::ok) {
            eprintln!("QuietFixture {message}");
        }
    });
    let ready = rx.recv_timeout(Duration::from_secs(5)).expect("fixture did not report its window");
    let mut parts = ready.split_ascii_whitespace();
    assert_eq!(parts.next(), Some("ready"), "{ready}");
    let window: u32 = parts.next().unwrap().parse().unwrap();
    let x: usize = parts.next().unwrap().parse().unwrap();
    let y: usize = parts.next().unwrap().parse().unwrap();
    assert!(window != 0 && x < 1920 && y < 1246);
    fixture.1 = Some((x, y));
    let owner = i32::try_from(fixture.0.id()).unwrap();
    (fixture, QuietInput(Arc::new(Mutex::new(pipe))), window, owner)
}

#[test]
#[ignore = "uses an authorized Mac display filtered to a nonactivating test window, with no system input"]
fn quiet_screen_hardware_video_and_input() {
    let keyboard = std::env::var("RCR_LATENCY_INPUT").as_deref() != Ok("pointer");
    let (fixture, input, window, owner) = start_quiet_fixture();
    input_trials(keyboard, Some(fixture), "quiet-screen", native_authorized, None, None,
        move |samples, input_samples| {
            let mut capture = native::Capture::start_fixture(CaptureSize::Compact, window, owner)?;
            capture.measurements = Some(samples);
            capture.input_measurements = Some(input_samples);
            capture.quiet_input = Some(input.clone());
            Ok(capture)
        });
}

#[test]
#[ignore = "uses VideoToolbox and loopback QUIC, with no screen capture or system input"]
fn offscreen_hardware_video_and_input() {
    let keyboard = std::env::var("RCR_LATENCY_INPUT").as_deref() != Ok("pointer");
    let count = std::env::var("RCR_LATENCY_VT_TIMEOUTS")
        .ok().and_then(|value| value.parse::<u8>().ok()).unwrap_or(0);
    let faults = (count != 0).then(|| Arc::new(EncoderTimeoutInjection::default()));
    let host_faults = faults.clone();
    let prepared = std::env::var_os("RCR_LATENCY_PREPARED_RECOVERY").map(|_| Arc::new(PreparedRecoveryProbe::default()));
    let host_prepared = prepared.clone();
    input_trials(
        keyboard, None, "offscreen", || true, faults.as_deref().map(|faults| (faults, count)), prepared.as_deref(),
        move |samples, input_samples| synthetic::Desktop::start(
            samples, input_samples, host_faults.clone(), host_prepared.clone(),
        ),
    );
}

fn input_trials<D: Desktop>(
    keyboard: bool,
    mut fixture: Option<KeyFixture>,
    source: &str,
    authorized: fn() -> bool,
    encoder_faults: Option<(&EncoderTimeoutInjection, u8)>,
    prepared_recovery: Option<&PreparedRecoveryProbe>,
    open: impl Fn(mpsc::Sender<Sample>, mpsc::Sender<InputSample>) -> Result<D, String> + Send + 'static,
) {
    use crate::client::{self, NetEvent, VideoMode};

    let kind = if keyboard { "keyboard" } else { "pointer" };
    let count = std::env::var("RCR_LATENCY_SAMPLES")
        .map_or(20, |v| v.parse::<usize>().expect("sample count"));
    assert!((1..=1000).contains(&count));
    let (mode, codec) = match std::env::var("RCR_LATENCY_CODEC").as_deref() {
        Ok("h264") => (VideoMode::H264, "h264"),
        _ => (VideoMode::Hevc, "hevc"),
    };
    let (samples, measurements) = mpsc::channel();
    let (input_samples, input_measurements) = mpsc::channel();
    let open_capture = move || open(samples.clone(), input_samples.clone());
    let (events, received) = mpsc::channel();
    let timeout = Duration::from_secs(8);
    let cap = test_kbps();
    let (controller, direct, relay, route) = if std::env::var("RCR_LATENCY_ROUTE").as_deref() == Ok("relay") {
        let (relay, conn) = LocalRelay::start(one_way_delay(), move |conn, attempt| {
            stream(conn, open_capture, attempt, authorized, &test_quality())
        });
        (client::start_authenticated_for_test(conn, env!("CARGO_PKG_VERSION").into(), events), None, Some(relay), "relay")
    } else {
        let host = Host::listen(Listener::bind(("127.0.0.1", 0)).unwrap(), open_capture, authorized).unwrap();
        let (address, token) = client::parse_target(&host.status().code.unwrap()).unwrap();
        (client::start(address, token, true, events), Some(host), None, "direct")
    };
    let (writes, input_writes) = mpsc::channel();
    controller.capture_input_writes(writes);
    let deadline = Instant::now() + timeout;
    while !controller.supports_mode(mode) {
        match received.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap() {
            NetEvent::ConnectionFailed(error) | NetEvent::Disconnected(error) => panic!("{error}"),
            _ => {}
        }
    }
    controller.set_quality(80, 60, cap, true, false, test_profile());
    controller.set_video_mode(mode);
    let text_quality = (source == "offscreen" && std::env::var_os("RCR_LATENCY_TEXT_SCENE").is_some())
        .then(|| std::cell::RefCell::new(text_scene::TextQuality::new()));
    let observe_text = |frame: &client::FrameInfo| {
        if let Some(quality) = &text_quality {
            if frame.codec_label == codec {
                quality.borrow_mut().observe(&frame.data, frame.stride, (frame.epoch, frame.frame_id));
            }
        }
    };
    let quiet_screen = source == "quiet-screen";
    let local_motion = source == "offscreen" && synthetic::local_motion();
    let fine_pointer = source == "offscreen" && !keyboard && std::env::var_os("RCR_LATENCY_FINE_POINTER").is_some();
    let (left_x, right_x) = if fine_pointer { (956, 964) } else { (480, 1440) };
    let pointer_x = |right| if right { right_x } else { left_x };
    let interleaved_load = source == "offscreen" && !fine_pointer
        && std::env::var_os("RCR_LATENCY_INTERLEAVED_FEEDBACK").is_some();
    if fine_pointer {
        eprintln!("Mac fine pointer dx={} interleaved_wheel={interleaved_load}", right_x - left_x);
    }
    let probe_pixel = fixture.as_ref().and_then(|fixture| fixture.1).unwrap_or((960, 623));
    let find_feedback = |right: bool, after: Instant, wheel_load: bool| {
        let deadline = Instant::now() + timeout;
        // The fixture ignores wheel input when painting its feedback marker.
        // This supplies later input generations without spoofing either the
        // keyboard or the pointer operation whose latency is being measured.
        let mut next_wheel = after + Duration::from_millis(3);
        let wheel_end = after + Duration::from_millis(48);
        loop {
            let now = Instant::now();
            let wake = if wheel_load && now < wheel_end {
                if now >= next_wheel {
                    controller.send_wheel(1, false);
                    next_wheel = now + Duration::from_millis(4);
                }
                deadline.min(next_wheel)
            } else {
                deadline
            };
            let event = match received.recv_timeout(wake.saturating_duration_since(Instant::now())) {
                Err(mpsc::RecvTimeoutError::Timeout) if wake < deadline => continue,
                event => event.unwrap(),
            };
            match event {
                NetEvent::Frame(slot) => {
                    let Some(frame) = slot.lock().unwrap().take() else { continue };
                    if frame.codec_label != codec || frame.ready_at < after { continue; }
                    assert_eq!((frame.width, frame.height), (1920, 1246));
                    observe_text(&frame);
                    let offset = probe_pixel.1 * frame.stride + probe_pixel.0 * 4;
                    let pixel = &frame.data[offset..offset + 4];
                    let (green, red) = (i32::from(pixel[1]), i32::from(pixel[2]));
                    let matches_input = if local_motion {
                        (green - red).abs() < 12 && if right { green > 150 } else { green < 100 }
                    } else {
                        (right && green - red > 80) || (!right && red - green > 80)
                    };
                    if matches_input {
                        return (frame.epoch, frame.frame_id, frame.ready_at);
                    }
                }
                NetEvent::ConnectionFailed(error) | NetEvent::Disconnected(error) => panic!("{error}"),
                _ => {}
            }
        }
    };
    let find_color = |right, after| find_feedback(right, after, false);
    let sent = Instant::now();
    controller.send_mouse_move(pointer_x(false), 620);
    let (initial_epoch, _, _) = find_color(false, sent);
    if let Some((injection, faults)) = encoder_faults {
        let requested = Instant::now();
        injection.remaining.store(faults, Ordering::Release);
        controller.request_keyframe();
        while !injection.started.load(Ordering::Acquire) {
            assert!(requested.elapsed() < timeout, "the host did not start the injected encoder timeout");
            thread::sleep(Duration::from_millis(1));
        }
        let sent = Instant::now();
        if keyboard {
            controller.send_key(0x27, true);
            controller.send_key(0x27, false);
        } else {
            controller.send_mouse_move(pointer_x(true), 620);
        }
        let (epoch, frame_id, ready) = find_color(true, sent);
        let baseline = std::env::var_os("RCR_LATENCY_VT_TIMEOUT_BASELINE").is_some();
        let elapsed = ready.duration_since(requested);
        assert_eq!(injection.remaining.load(Ordering::Acquire), 0, "an injected timeout was not observed");
        let deadline_ms = injection.deadline_ms.load(Ordering::Acquire);
        assert!(matches!((faults, deadline_ms), (1, 80 | 500) | (2, 580 | 1000)));
        if std::env::var_os("RCR_LATENCY_EXPECT_SHORT_DEADLINE").is_some() {
            assert_eq!(deadline_ms, if faults == 1 { 80 } else { 580 });
        }
        assert!(elapsed >= Duration::from_millis(u64::from(deadline_ms)));
        assert_eq!(epoch == initial_epoch, !baseline && faults == 1);
        eprintln!(
            "Mac offscreen-encoder-timeout route={route} input={kind} faults={faults} deadline_ms={deadline_ms} baseline={baseline} initial_epoch={initial_epoch} recovered_epoch={epoch} id={frame_id} request_to_decoded_ms={:.3} input_to_decoded_ms={:.3}",
            elapsed.as_secs_f64() * 1000.0, ready.duration_since(sent).as_secs_f64() * 1000.0,
        );
        let sent = Instant::now();
        controller.send_mouse_move(pointer_x(false), 620);
        find_color(false, sent);
    }
    let mut moving = None;
    let sample_whole_frame = text_quality.is_some() && std::env::var_os("RCR_LATENCY_WHOLE_FRAME").is_some();
    let mut whole_frames = Vec::new();
    let track_motion_content = std::env::var_os("RCR_LATENCY_TRACK_MOTION_CONTENT").is_some();
    let mut motion_ids = Vec::new();
    if (source == "offscreen" || quiet_screen) && std::env::var_os("RCR_LATENCY_OFFSCREEN_MOTION").is_some() {
        const CLOCK_PROCESS_CPUTIME_ID: u32 = 12;
        let motion_seconds = std::env::var("RCR_LATENCY_MOTION_SECONDS")
            .map_or(5, |value| value.parse::<u64>().expect("motion duration"));
        assert!((2..=15).contains(&motion_seconds));
        let pointer_load = std::env::var_os("RCR_LATENCY_MOTION_POINTER_LOAD").is_some();
        let cpu_before = unsafe { clock_gettime_nsec_np(CLOCK_PROCESS_CPUTIME_ID) };
        let start = Instant::now();
        let mut decoded = 0_u32;
        let mut missing = 0u32;
        let mut unique = None;
        let mut last_ready_at = None;
        let mut frame_intervals = Vec::new();
        let mut next_move = start;
        let mut pointer_moves = 0u32;
        let mut right = false;
        while start.elapsed() < Duration::from_secs(motion_seconds) {
            let now = Instant::now();
            let mut wait = Duration::from_millis(100);
            if pointer_load {
                if now >= next_move {
                    right = !right;
                    controller.send_mouse_move(pointer_x(right), 620);
                    pointer_moves += 1;
                    next_move = (next_move + Duration::from_millis(10)).max(now + Duration::from_millis(1));
                }
                wait = wait.min(next_move.duration_since(now));
            }
            if let Ok(NetEvent::Frame(slot)) = received.recv_timeout(wait) {
                if let Some(frame) = slot.lock().unwrap().take().filter(|f| f.codec_label == codec) {
                    let stamp = (frame.epoch, frame.frame_id);
                    if unique != Some(stamp) {
                        if let Some((epoch, id)) = unique {
                            let distance = stamp.1.wrapping_sub(id);
                            if stamp.0 == epoch && (2..=0x7fff_ffff).contains(&distance) {
                                missing += distance - 1;
                            }
                        }
                        if let Some(previous) = last_ready_at.replace(frame.ready_at) {
                            frame_intervals.push(frame.ready_at.duration_since(previous).as_micros() as u64);
                        }
                        observe_text(&frame);
                        if sample_whole_frame && decoded % 180 == 59 && whole_frames.len() < 4 {
                            whole_frames.push(frame);
                        }
                        if track_motion_content {
                            motion_ids.push(stamp);
                        }
                        decoded += 1;
                        unique = Some(stamp);
                    }
                }
            }
        }
        let end = Instant::now();
        let elapsed_cpu = unsafe { clock_gettime_nsec_np(CLOCK_PROCESS_CPUTIME_ID) }.saturating_sub(cpu_before);
        moving = Some((start, end, decoded, missing, elapsed_cpu, frame_intervals, pointer_moves));
        if pointer_load {
            let sent = Instant::now();
            controller.send_mouse_move(pointer_x(false), 620);
            find_color(false, sent);
        }
    }
    let mut right = false;
    let mut observations = Vec::new();
    let mut input_windows = Vec::new();
    let spread_phase = (source == "offscreen" || quiet_screen) && std::env::var_os("RCR_LATENCY_INPUT_JITTER").is_some();
    for under_load in [false, true] {
        let mut times = Vec::new();
        let started = Instant::now();
        for index in 0..count {
            // Spread repeated operations across the 60 Hz capture cycle and the
            // slower paced video cycle without introducing run-to-run randomness.
            let pause_ms = if spread_phase { 60 + (index * 17 % 31) as u64 } else { 75 };
            thread::sleep(Duration::from_millis(pause_ms));
            if under_load {
                let current_x = pointer_x(right);
                let direction = if fine_pointer && !right { -1 } else { 1 };
                let start = Instant::now();
                let moves = if source == "offscreen" || quiet_screen { 15 } else { 40 };
                for sample in 0..moves {
                    let at = start + Duration::from_millis(sample * 10);
                    thread::sleep(at.saturating_duration_since(Instant::now()));
                    controller.send_mouse_move(current_x + direction * (sample as i32 % 17), 620);
                }
            }
            right = !right;
            if let Some(fixture) = &mut fixture {
                assert!(fixture.0.try_wait().unwrap().is_none(), "the input fixture stopped");
            }
            let ticks = unsafe { mach_absolute_time() };
            let sent = Instant::now();
            if keyboard {
                let key = if right { 0x27 } else { 0x25 }; // VK_RIGHT / VK_LEFT
                controller.send_key(key, true);
                controller.send_key(key, false);
            } else {
                controller.send_mouse_move(pointer_x(right), 620);
            }
            let (epoch, id, decoded) = find_feedback(right, sent, under_load && interleaved_load);
            times.push(decoded.duration_since(sent).as_micros() as u64);
            observations.push((under_load, index, right, ticks, sent, epoch, id, decoded));
        }
        eprintln!(
            "Mac {kind}-to-decoded loopback source={source} codec={codec} route={route} 1920x1246 target_fps=60 cap_kbps={cap} load={under_load} samples={} p50_ms={:.3} p95_ms={:.3}",
            times.len(), percentile(&mut times, 50), percentile(&mut times, 95),
        );
        input_windows.push((under_load, started, Instant::now()));
    }
    let mut recovery_observations = Vec::new();
    let duplicate_recovery = std::env::var_os("RCR_LATENCY_DUPLICATE_RECOVERY").is_some();
    let recovery_trace = std::env::var_os("RCR_LATENCY_RECOVERY_TRACE").is_some();
    let recovery_count = std::env::var("RCR_LATENCY_RECOVERY_SAMPLES")
        .map_or(8, |value| value.parse::<usize>().expect("recovery sample count"));
    assert!((1..=40).contains(&recovery_count));
    let recovery_window = Duration::from_millis(std::env::var("RCR_LATENCY_RECOVERY_WINDOW_MS")
        .map_or(175, |value| value.parse().expect("recovery observation window")));
    assert!(prepared_recovery.is_none() || (recovery_trace && !duplicate_recovery && codec == "hevc"));
    if source == "offscreen" || quiet_screen {
        for index in 0..recovery_count {
            if recovery_trace {
                // Sample different phases of the 60 Hz capture and send cycles.
                thread::sleep(Duration::from_millis(1 + (index * 7 % 17) as u64));
            }
            if let Some(probe) = prepared_recovery {
                probe.wait_for_preparation();
            }
            let requested = Instant::now();
            controller.request_keyframe();
            if duplicate_recovery {
                thread::sleep(Duration::from_millis(22));
                controller.request_keyframe();
            }
            let until = requested + recovery_window;
            let mut decoded = Vec::new();
            while let Ok(event) = received.recv_timeout(until.saturating_duration_since(Instant::now())) {
                if let NetEvent::Frame(slot) = event {
                    if let Some(frame) = slot.lock().unwrap().take().filter(|frame| frame.ready_at >= requested) {
                        observe_text(&frame);
                        decoded.push((frame.epoch, frame.frame_id, frame.ready_at));
                    }
                }
                if Instant::now() >= until {
                    break;
                }
            }
            recovery_observations.push((requested, decoded));
        }
    }
    let mut inputs_during_recovery = Vec::new();
    if source == "offscreen" && std::env::var_os("RCR_LATENCY_RECOVERY_INPUT").is_some() {
        let min_offset = std::env::var("RCR_LATENCY_RECOVERY_INPUT_OFFSET_MS")
            .map_or(7, |value| value.parse::<u64>().expect("recovery input offset"));
        eprintln!("Mac recovery input offset base_ms={min_offset}");
        for index in 0..count {
            thread::sleep(Duration::from_millis(85));
            let requested = Instant::now();
            controller.request_keyframe();
            // Let the request and the input arrive at different points in the
            // capture cycle while the recovery keyframe is still in flight.
            thread::sleep(Duration::from_millis(min_offset + (index * 5 % 12) as u64));
            right = !right;
            let sent = Instant::now();
            if keyboard {
                let key = if right { 0x27 } else { 0x25 };
                controller.send_key(key, true);
                controller.send_key(key, false);
            } else {
                controller.send_mouse_move(pointer_x(right), 620);
            }
            let (epoch, id, ready) = find_color(right, sent);
            inputs_during_recovery.push((requested, sent, epoch, id, ready));
        }
    }
    drop(controller);
    drop(direct);
    drop(relay);
    // Join after the timed loop. The latest-frame slot may skip frames, and
    // a keyframe's delivery report can arrive after its decoder callback.
    let samples: Vec<_> = measurements.try_iter().collect();
    if sample_whole_frame {
        report_whole_frames(&whole_frames, &samples, route, codec);
    }
    if track_motion_content && !motion_ids.is_empty() {
        let content: std::collections::HashMap<_, _> = samples.iter()
            .filter_map(|sample| sample.sent.as_ref())
            .filter_map(|sent| sent.fixture.map(|fixture| ((sent.epoch, sent.id), fixture)))
            .collect();
        let mut previous = None;
        let mut changed = 0;
        let mut unmatched = 0;
        for id in &motion_ids {
            let Some(&frame) = content.get(id) else {
                unmatched += 1;
                continue;
            };
            if previous.replace(frame) != Some(frame) {
                changed += 1;
            }
        }
        eprintln!("Mac motion content route={route} decoded={} changes={changed} unmatched={unmatched}",
                  motion_ids.len());
    }
    if let Some(quality) = &text_quality {
        let sent = samples.iter().filter_map(|sample| {
            sample.sent.as_ref().map(|sent| ((sent.epoch, sent.id), (sample.keyframe, sample.timing.captured)))
        }).collect();
        let quality = quality.borrow();
        quality.report(route, codec);
        quality.report_frame_types(route, &sent);
    }
    let input_samples: Vec<_> = input_measurements.try_iter().collect();
    let input_writes: Vec<_> = input_writes.try_iter().collect();
    if !recovery_observations.is_empty() {
        let mut recovery = Vec::new();
        let mut epoch = None;
        let mut recovery_keyframes = 0;
        let mut recovery_key_bytes = 0;
        let mut promoted = 0;
        let mut deferred = 0;
        let mut predicted_after = 0;
        for (index, (requested, decoded)) in recovery_observations.into_iter().enumerate() {
            if duplicate_recovery {
                let until = requested + Duration::from_millis(175);
                let keys = samples.iter().filter(|sample| sample.keyframe)
                    .filter_map(|sample| sample.sent.as_ref())
                    .filter(|tx| tx.delivered && tx.queued_at >= requested && tx.queued_at < until);
                for key in keys {
                    recovery_keyframes += 1;
                    recovery_key_bytes += key.wire_bytes;
                }
            }
            let first = decoded.iter().find_map(|&(e, id, ready)| {
                samples.iter().find_map(|sample| {
                    let tx = sample.sent.as_ref()?;
                    if !sample.keyframe || (sample.at < requested && !tx.promoted_recovery) {
                        return None;
                    }
                    if (tx.epoch, tx.id) != (e, id) || (recovery_trace &&
                        !tx.recovery_received_at.is_some_and(|at| (requested..=tx.queued_at).contains(&at))) {
                        return None;
                    }
                    Some((sample, tx, ready))
                })
            });
            if let Some((sample, tx, ready)) = first {
                assert!(epoch.replace(tx.epoch).is_none_or(|previous| previous == tx.epoch), "ordinary recovery changed the video epoch");
                let total = ready.duration_since(requested);
                promoted += usize::from(tx.promoted_recovery);
                deferred += usize::from(tx.recovery_ack_deferred);
                let following_prediction = decoded.iter().any(|&(epoch, id, next)| {
                    epoch == tx.epoch && id > tx.id && next >= ready && samples.iter().any(|sample| {
                        !sample.keyframe && sample.sent.as_ref().is_some_and(|s| (s.epoch, s.id) == (epoch, id))
                    })
                });
                predicted_after += usize::from(following_prediction);
                if recovery_trace {
                    let received = tx.recovery_received_at.unwrap();
                    let receive_to_encode = sample.at.saturating_duration_since(received);
                    let pre_request = received.saturating_duration_since(sample.at);
                    let encode_to_enqueue = tx.queued_at.duration_since(sample.at.max(received));
                    let capture_to_encode_us = sample.capture_to_encode_us.unwrap_or(0);
                    let capture_after_request_us = receive_to_encode.as_micros() as i128
                        - pre_request.as_micros() as i128 - i128::from(capture_to_encode_us);
                    eprintln!(
                        "recovery-phase route={route} codec={codec} index={index} epoch={} id={} request_to_host_us={} receive_to_encode_us={} capture_after_request_us={capture_after_request_us} capture_to_encode_us={capture_to_encode_us} encode_us={} encode_to_enqueue_us={} enqueue_to_decode_us={} total_us={} bytes={} promoted={} predicted_after={following_prediction} pre_request_encode_us={}",
                        tx.epoch, tx.id, received.duration_since(requested).as_micros(),
                        receive_to_encode.as_micros(), sample.encode_time.as_micros(),
                        encode_to_enqueue.as_micros(), ready.duration_since(tx.queued_at).as_micros(),
                        total.as_micros(), tx.wire_bytes, tx.promoted_recovery, pre_request.as_micros(),
                    );
                }
                recovery.push(total.as_micros() as u64);
            }
        }
        assert_eq!(recovery.len(), recovery_count, "expected a decoded recovery frame for each request");
        if prepared_recovery.is_some() {
            let baseline = std::env::var_os("RCR_LATENCY_KEY_PROMOTION_BASELINE").is_some();
            assert_eq!(promoted, if baseline { 0 } else { recovery_count });
            assert_eq!(predicted_after, recovery_count, "expected a decodable prediction after each recovery");
        }
        if recovery_trace {
            eprintln!("Mac promotion route={route} codec={codec} episodes={} promoted={promoted} with_prediction={predicted_after} deferred_ack={deferred}",
                recovery.len());
        }
        if duplicate_recovery {
            let baseline = std::env::var_os("RCR_LATENCY_DUPLICATE_RECOVERY_BASELINE").is_some();
            eprintln!("Mac duplicate-recovery route={route} baseline={baseline} episodes={} keyframes={recovery_keyframes} key_bytes={recovery_key_bytes}",
                recovery.len());
        }
        eprintln!("Mac offscreen-recovery codec={codec} route={route} samples={} keyframe_to_decoded_p50_ms={:.3} p95_ms={:.3}",
            recovery.len(), percentile(&mut recovery, 50), percentile(&mut recovery, 95));
    }
    if !inputs_during_recovery.is_empty() {
        let mut feedback = Vec::new();
        let mut predicted = Vec::new();
        let mut after_request = Vec::new();
        let mut gate_waits = Vec::new();
        for (requested, sent, epoch, id, ready) in inputs_during_recovery {
            let sample = samples.iter().find(|s| s.sent.as_ref().is_some_and(|t| (t.epoch, t.id) == (epoch, id)))
                .expect("missing the recovered input's video sample");
            let elapsed = ready.duration_since(sent).as_micros() as u64;
            feedback.push(elapsed);
            after_request.push(ready.duration_since(requested).as_micros() as u64);
            if !sample.keyframe {
                predicted.push(elapsed);
            }
            if let Some(tx) = &sample.sent {
                if !tx.recovery_gate_wait.is_zero() {
                    gate_waits.push(tx.recovery_gate_wait.as_micros() as u64);
                }
            }
        }
        let predicted_p95 = if predicted.is_empty() { f64::NAN } else { percentile(&mut predicted, 95) };
        let gate_wait_p95 = if gate_waits.is_empty() { 0.0 } else { percentile(&mut gate_waits, 95) };
        eprintln!("Mac input-during-recovery kind={kind} codec={codec} route={route} samples={} p50_ms={:.3} p95_ms={:.3} predictive_samples={} predictive_p95_ms={:.3} request_to_feedback_p95_ms={:.3} confirmation_gates={} gate_wait_p95_ms={gate_wait_p95:.3}",
            feedback.len(), percentile(&mut feedback, 50), percentile(&mut feedback, 95), predicted.len(), predicted_p95,
            percentile(&mut after_request, 95), gate_waits.len());
    }
    if let Some((start, end, decoded, missing, cpu_ns, mut frame_intervals, pointer_moves)) = moving {
        let encoded: Vec<_> = samples.iter().filter(|sample| (start..end).contains(&sample.at)).collect();
        let sent: Vec<_> = encoded.iter().filter_map(|s| s.sent.as_ref()).filter(|t| t.delivered).collect();
        let mut capture = sent.iter().filter_map(|t| t.capture_to_queue_us).collect::<Vec<_>>();
        let mut compression = encoded.iter().filter(|s| s.sent.is_some()).map(|s| s.encode_time.as_micros() as u64).collect::<Vec<_>>();
        let mut rtts = sent.iter().map(|t| t.rtt.as_micros() as u64).collect::<Vec<_>>();
        let bytes = sent.iter().map(|t| t.wire_bytes).sum::<usize>();
        let seconds = end.duration_since(start).as_secs_f64();
        assert!(decoded > 0 && !capture.is_empty() && !compression.is_empty());
        let (source_fps, overwritten) = encoded.first().zip(encoded.last()).map_or((0.0, 0), |(first, last)| {
            let span = last.at.duration_since(first.at).as_secs_f64();
            let captured = last.timing.captured.saturating_sub(first.timing.captured);
            let overwritten = last.timing.overwritten.saturating_sub(first.timing.overwritten);
            (captured as f64 / span.max(f64::EPSILON), overwritten)
        });
        eprintln!(
            "Mac offscreen-motion codec={codec} route={route} cap_kbps={cap} sent_fps={:.2} decoded_fps={:.2} video_kbps={:.2} vt_skips={} missing_frame_ids={missing} capture_to_queue_p50_ms={:.3} capture_to_queue_p95_ms={:.3} encode_p95_ms={:.3} quic_rtt_p50_ms={:.3} loopback_cpu_pct_one_core={:.1} source_fps={source_fps:.2} source_overwrites={overwritten}",
            sent.len() as f64 / seconds, f64::from(decoded) / seconds, bytes as f64 * 8.0 / seconds / 1000.0,
            encoded.iter().filter(|s| s.sent.is_none()).count(), percentile(&mut capture, 50),
            percentile(&mut capture, 95), percentile(&mut compression, 95), percentile(&mut rtts, 50), cpu_ns as f64 / seconds / 10_000_000.0,
        );
        assert_eq!(frame_intervals.len() + 1, decoded as usize);
        assert!(!frame_intervals.is_empty(), "expected multiple decoded video frames");
        let count = frame_intervals.len();
        let over_25ms = frame_intervals.iter().filter(|gap| **gap > 25_000).count();
        let over_two_periods = frame_intervals.iter().filter(|gap| **gap >= 33_334).count();
        eprintln!(
            "Mac decoded-cadence codec={codec} route={route} duration_s={seconds:.3} pointer_moves={pointer_moves} intervals={count} p50_ms={:.3} p95_ms={:.3} p99_ms={:.3} longest_ms={:.3} over_25ms={over_25ms} over_two_periods={over_two_periods}",
            percentile(&mut frame_intervals, 50), percentile(&mut frame_intervals, 95),
            percentile(&mut frame_intervals, 99), percentile(&mut frame_intervals, 100),
        );
    }
    if source == "offscreen" {
        for (load, start, end) in input_windows {
            let (frames, bytes) = samples.iter().filter(|sample| (start..end).contains(&sample.at))
                .filter_map(|s| s.sent.as_ref()).filter(|t| t.delivered)
                .fold((0u64, 0usize), |(frames, bytes), tx| (frames + 1, bytes + tx.wire_bytes));
            let seconds = end.duration_since(start).as_secs_f64();
            eprintln!("Mac offscreen-interaction-video codec={codec} route={route} load={load} sent_fps={:.2} video_kbps={:.2}",
                frames as f64 / seconds, bytes as f64 * 8.0 / seconds / 1000.0);
        }
    }
    let mut frames = samples.into_iter();
    for (load, index, right, ticks, sent, epoch, id, decoded) in observations {
        let sample = frames.find(|s| s.sent.as_ref().is_some_and(|t| (t.epoch, t.id) == (epoch, id)))
            .expect("no matching host sample for decoded frame");
        let tx = sample.sent.unwrap();
        let probe = if keyboard { InputProbe::Keyboard(right) } else { InputProbe::Pointer(right) };
        let input = input_samples.iter().find(|input| {
            input.probe == probe && input.received_at >= sent && input.posted_at <= decoded
        }).expect("missing host timestamps for the input leading to these decoded pixels");
        let mut writes = input_writes.iter().filter(|write| {
            write.queued >= sent && write.started <= input.received_at
                && control::decode_input(write.kind, Reader::new(&write.payload))
                    .ok().flatten().as_ref().and_then(InputProbe::from_input) == Some(probe)
        });
        let write = writes.next().expect("missing client timestamps for the input leading to these decoded pixels");
        assert!(writes.next().is_none(), "ambiguous client timestamp for the measured input");
        let submit_to_enqueue_us = write.queued.duration_since(sent).as_micros();
        let client_queue_us = write.started.duration_since(write.queued).as_micros();
        let client_write_us = write.finished.duration_since(write.started).as_micros();
        let write_start_to_host_us = input.received_at.duration_since(write.started).as_micros();
        let send_to_host_us = input.received_at.duration_since(sent).as_micros();
        let host_receive_to_post_us = input.posted_at.duration_since(input.received_at).as_micros();
        let post_to_capture_us = sample.capture_to_encode_us.map_or(i128::MIN, |capture_to_encode| {
            let send_to_post = input.posted_at.duration_since(sent).as_micros() as i128;
            sample.at.duration_since(sent).as_micros() as i128 - send_to_post - i128::from(capture_to_encode)
        });
        let posted_ticks = input.posted_ticks;
        let line = format!(
            "interaction kind={kind} codec={codec} route={route} load={load} index={index} right={right} epoch={epoch} id={id} key={} input_advance={} prioritized={} send_ticks={ticks} posted_ticks={posted_ticks} display_ticks={} capture_ticks={} submit_to_enqueue_us={submit_to_enqueue_us} client_queue_us={client_queue_us} client_write_us={client_write_us} write_start_to_host_us={write_start_to_host_us} send_to_host_us={send_to_host_us} host_receive_to_post_us={host_receive_to_post_us} post_to_capture_us={post_to_capture_us} input_to_encode_us={} encode_us={} input_to_queue_us={} display_to_queue_us={} capture_to_queue_us={} queue_to_decoded_us={} total_us={} capture_to_encode_us={} frame_check_wait_us={}",
            sample.keyframe, sample.input_advance, input.prioritized, sample.timing.display_time, sample.timing.received_at,
            sample.at.duration_since(sent).as_micros(), sample.encode_time.as_micros(),
            tx.queued_at.duration_since(sent).as_micros(),
            tx.display_to_queue_us.map_or(-1, i128::from),
            tx.capture_to_queue_us.map_or(-1, i128::from),
            decoded.duration_since(tx.queued_at).as_micros(), decoded.duration_since(sent).as_micros(),
            sample.capture_to_encode_us.map_or(-1, i128::from), sample.frame_check_wait.as_micros(),
        );
        eprintln!("{line}");
    }
}

fn report_whole_frames(
    frames: &[std::sync::Arc<crate::client::FrameInfo>],
    samples: &[Sample],
    route: &str,
    codec: &str,
) {
    assert!(!frames.is_empty(), "expected decoded whole-frame samples");
    let chart = text_scene::TextScene::new();
    let dump = std::env::var_os("RCR_LATENCY_COLOR_DUMPS").map(std::path::PathBuf::from);
    if let Some(directory) = &dump {
        std::fs::create_dir_all(directory).expect("create the offscreen frame output directory");
    }
    let mut reference = Vec::new();
    let mut rgb_total = 0u64;
    let mut chroma_total = 0u64;
    let mut pixel_count = 0u64;
    let mut worst_rgb = 0.0_f64;
    for decoded in frames {
        let (index, right) = samples.iter().filter_map(|sample| sample.sent.as_ref())
            .find(|sent| (sent.epoch, sent.id) == (decoded.epoch, decoded.frame_id))
            .and_then(|sent| sent.fixture)
            .expect("decoded whole-frame sample has no matching fixture capture");
        let (width, height) = (decoded.width as usize, decoded.height as usize);
        assert_eq!((width, height), (1920, 1246));
        let stride = width * 4;
        assert!(decoded.stride >= stride && decoded.data.len() >= decoded.stride * height);
        reference.resize(stride * height, 0);
        synthetic::paint_bgra(&mut reference, stride, index, right, Some(&chart));
        if let Some(directory) = &dump {
            let stem = format!("{route}-{codec}-{}-{}", decoded.epoch, decoded.frame_id);
            for (kind, pixels, pitch) in [
                ("source", reference.as_slice(), stride),
                ("decoded", decoded.data.as_slice(), decoded.stride),
            ] {
                let rgb = image::RgbImage::from_fn(width as u32, height as u32, |x, y| {
                    let offset = y as usize * pitch + x as usize * 4;
                    image::Rgb([pixels[offset + 2], pixels[offset + 1], pixels[offset]])
                });
                rgb.save(directory.join(format!("{stem}-{kind}.png")))
                    .expect("write the matched offscreen PNG");
            }
        }
        let mut frame_rgb = 0u64;
        for (original, result) in reference.chunks_exact(stride)
            .zip(decoded.data.chunks_exact(decoded.stride))
        {
            for (raw, actual) in original.chunks_exact(4).zip(result.chunks_exact(4)) {
                let blue = i16::from(actual[0]) - i16::from(raw[0]);
                let green = i16::from(actual[1]) - i16::from(raw[1]);
                let red = i16::from(actual[2]) - i16::from(raw[2]);
                frame_rgb += u64::from(blue.unsigned_abs() + green.unsigned_abs() + red.unsigned_abs());
                chroma_total += u64::from((blue - green).unsigned_abs() + (red - green).unsigned_abs());
            }
        }
        rgb_total += frame_rgb;
        pixel_count += (width * height) as u64;
        worst_rgb = worst_rgb.max(frame_rgb as f64 / (width * height * 3) as f64);
    }
    eprintln!(
        "Mac decoded-whole-frame route={route} codec={codec} samples={} rgb_mae={:.3} rgb_worst={worst_rgb:.3} chroma_mae={:.3}",
        frames.len(), rgb_total as f64 / (pixel_count * 3) as f64,
        chroma_total as f64 / (pixel_count * 2) as f64,
    );
}

fn test_kbps() -> u32 {
    std::env::var("RCR_LATENCY_KBPS").map_or(0, |v| v.parse().expect("test bitrate cap"))
}

fn test_profile() -> Profile {
    match std::env::var("RCR_LATENCY_PROFILE").as_deref() {
        Ok("data-saver") => Profile::DataSaver,
        Ok("sharp") => Profile::Sharp,
        _ => Profile::Balanced,
    }
}

fn test_quality() -> SessionQuality {
    let cap = test_kbps();
    SessionQuality {
        initial_kbps: cap,
        max_kbps: (cap > 0).then_some(cap),
        ..SessionQuality::default()
    }
}

fn one_way_delay() -> Duration {
    Duration::from_millis(std::env::var("RCR_LATENCY_ONE_WAY_MS").map_or(0, |v| v.parse().expect("test one-way delay")))
}

struct LocalRelay {
    attempt: Arc<ConnectAttempt>,
    worker: Option<thread::JoinHandle<Result<(), String>>>,
    _forwarder: Option<LinkForwarder>,
    _service: quic::relay::Service,
}

impl LocalRelay {
    fn start(
        delay: Duration,
        host: impl FnOnce(Conn, &ConnectAttempt) -> Result<(), String> + Send + 'static,
    ) -> (Self, Conn) {
        let timeout = Duration::from_secs(8);
        let root = rcremote::relay::random_secret();
        let service = quic::relay::Service::loopback(root.clone()).unwrap();
        // Keep the transport ceiling high to measure the encoder cap separately.
        let (room, registration) = rcremote::relay::reserve_room(&root, 32_000);
        let local: SocketAddr = ([127, 0, 0, 1], service.port()).into();
        let kbps = std::env::var("RCR_LATENCY_RELAY_DOWNLINK_KBPS")
            .map_or(0, |value| value.parse::<u32>().expect("relay downlink rate"));
        let link = (!delay.is_zero() || kbps != 0).then(|| delayed_link(local, delay, kbps));
        let join = link.as_ref().map_or(local, |(addr, _)| *addr).to_string();
        let host_room = room.clone();
        let (ready, registered) = mpsc::sync_channel(1);
        let attempt = Arc::new(ConnectAttempt::default());
        let host_attempt = Arc::clone(&attempt);
        let worker = thread::spawn(move || {
            let transport = quic::relay::connect(
                &local.to_string(), &host_room, Some(&registration), true, &host_attempt, timeout,
                |_| { let _ = ready.send(()); },
            )?;
            host(Conn::new(Box::new(transport)).map_err(|err| err.to_string())?, &host_attempt)
        });
        let relay = Self { attempt, worker: Some(worker), _forwarder: link.map(|(_, stop)| stop), _service: service };
        registered.recv_timeout(timeout).expect("local relay host registration");
        let transport = quic::relay::connect(&join, &room, None, false, &ConnectAttempt::default(), timeout, |_| {}).unwrap();
        (relay, Conn::new(Box::new(transport)).unwrap())
    }
}

impl Drop for LocalRelay {
    fn drop(&mut self) {
        self.attempt.cancel();
        if let Some(worker) = self.worker.take() {
            let result = worker.join();
            if !thread::panicking() {
                result.unwrap().unwrap();
            }
        }
    }
}

struct LinkForwarder {
    stop: Option<mpsc::Sender<()>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Drop for LinkForwarder {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(worker) = self.worker.take() {
            let result = worker.join();
            if !thread::panicking() {
                result.unwrap();
            }
        }
    }
}

struct DownlinkSchedule {
    kbps: u32,
    free_at: Instant,
}

impl DownlinkSchedule {
    fn schedule(&mut self, now: Instant, udp_payload: usize) -> (Instant, Duration) {
        if self.kbps == 0 {
            return (now, Duration::ZERO);
        }
        // IPv4 and UDP headers on the loopback leg. QUIC bytes are already in the payload.
        let wire_bits = (udp_payload as u64 + 28) * 8;
        let serialize = Duration::from_nanos((wire_bits * 1_000_000).div_ceil(u64::from(self.kbps)));
        let start = self.free_at.max(now);
        self.free_at = start + serialize;
        (self.free_at, start - now)
    }
}

#[test]
fn relay_downlink_serializes_queued_packets_and_recovers_when_idle() {
    let now = Instant::now();
    let mut link = DownlinkSchedule { kbps: 5_000, free_at: now };
    let slot = Duration::from_millis(2);
    assert_eq!(link.schedule(now, 1_222), (now + slot, Duration::ZERO));
    assert_eq!(link.schedule(now, 1_222), (now + slot * 2, slot));
    assert_eq!(link.schedule(now + slot * 3, 1_222), (now + slot * 4, Duration::ZERO));
    link.kbps = 0;
    assert_eq!(link.schedule(now, 1_222), (now, Duration::ZERO));
}

// Propagation delay applies to both directions. Video serialization cannot
// hold up the independent upstream input and ACK queue.
fn delayed_link(host: SocketAddr, delay: Duration, kbps: u32) -> (SocketAddr, LinkForwarder) {
    let socket = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
    socket.set_nonblocking(true).unwrap();
    let address = socket.local_addr().unwrap();
    let (stop, running) = mpsc::channel();
    let worker = thread::spawn(move || {
        let mut client = None;
        let mut packet = [0; 65536];
        let mut upstream = VecDeque::<(Instant, SocketAddr, Vec<u8>)>::new();
        let mut downstream = VecDeque::<(Instant, SocketAddr, Vec<u8>)>::new();
        let mut schedule = DownlinkSchedule { kbps, free_at: Instant::now() };
        let mut downlink_packets = 0u64;
        let mut downlink_bytes = 0u64;
        let mut queue_max = Duration::ZERO;
        while matches!(running.try_recv(), Err(mpsc::TryRecvError::Empty)) {
            for _ in 0..64 {
                match socket.recv_from(&mut packet) {
                    Ok((length, source)) if source == host => {
                        if let Some(client) = client {
                            let (ready, queued) = schedule.schedule(Instant::now(), length);
                            queue_max = queue_max.max(queued);
                            downlink_packets += 1;
                            downlink_bytes += length as u64 + 28;
                            downstream.push_back((ready + delay, client, packet[..length].to_vec()));
                        }
                    }
                    Ok((length, source)) => {
                        client = Some(source);
                        upstream.push_back((Instant::now() + delay, host, packet[..length].to_vec()));
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                    Err(error) => panic!("loopback forwarder receive failed: {error}"),
                }
            }
            for pending in [&mut upstream, &mut downstream] {
                while pending.front().is_some_and(|(when, _, _)| *when <= Instant::now()) {
                    let (_, target, bytes) = pending.pop_front().unwrap();
                    socket.send_to(&bytes, target).unwrap();
                }
            }
            thread::sleep(Duration::from_micros(350));
        }
        eprintln!("Mac relay link kbps={kbps} downlink_packets={downlink_packets} downlink_bytes={downlink_bytes} max_queue_us={}", queue_max.as_micros());
    });
    (address, LinkForwarder { stop: Some(stop), worker: Some(worker) })
}

fn h264_sps(packet: &[u8]) -> (u8, u8, u32) {
    assert_eq!(&packet[..4], &[0, 0, 0, 1]);
    assert_eq!(packet[4] & 0x1f, 7);
    let profile = packet[5];
    let level = packet[7];
    // Baseline, Main and Extended profiles always use 4:2:0.
    if matches!(profile, 66 | 77 | 88) {
        return (profile, level, 1);
    }
    let mut bits = packet[8..].iter().flat_map(|byte| (0..8).rev().map(move |bit| (byte >> bit) & 1));
    let mut exp_golomb = || {
        let leading = bits.by_ref().take_while(|&bit| bit == 0).count();
        assert!(leading <= 16, "invalid SPS Exp-Golomb code");
        let remainder = bits.by_ref().take(leading).fold(0u32, |value, bit| (value << 1) | u32::from(bit));
        (1 << leading) - 1 + remainder
    };
    assert!(exp_golomb() <= 31, "invalid SPS identifier");
    (profile, level, exp_golomb())
}

#[test]
#[ignore = "requires hardware H.264 and an unlocked Apple Silicon Mac with capture/input permissions"]
fn refined_h264_accepts_macbook_capture_height_at_45_fps() {
    let mut capture = native::Capture::start(CaptureSize::Compact).unwrap();
    assert_eq!(capture.dimensions(), (1920, 1246));
    capture.configure_capture(45, CaptureFormat::SrgbBgra, false).unwrap();
    let mut encoder = vt::Encoder::new((1920, 1246), false, CaptureFormat::SrgbBgra, 34_000).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(Instant::now() < deadline, "no refined H.264 keyframe");
        capture.refresh();
        let CaptureRead::Frame(surface) = capture.read_surface(CAPTURE_IDLE_WAIT).unwrap() else {
            continue;
        };
        if let Some((packet, true)) = encoder.encode(surface.0, 45, 27_690, true).unwrap() {
            assert_eq!(h264_sps(&packet), (100, 51, 1));
            break;
        }
    }
}

#[test]
#[ignore = "requires an unlocked 1920x1246-capable Mac, capture/input permissions and a motion fixture"]
fn direct_latency_real_screen() {
    // Run native/tests/macos_latency_motion.swift with the same flag path.
    // The test creates the flag for motion and removes it for the idle trials.
    let motion = PathBuf::from(std::env::var_os("RCR_LATENCY_MOTION_FLAG").expect("motion fixture flag"));
    screen_video_loopback(Some(motion));
}

#[test]
#[ignore = "requires an unlocked 1920x1246-capable Mac with existing screen capture and accessibility authorization"]
fn passive_screen_video_loopback() {
    screen_video_loopback(None);
}

fn screen_video_loopback(motion: Option<PathBuf>) {
    struct MotionFlag(PathBuf);
    impl Drop for MotionFlag {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let motion = motion.map(|path| {
        std::fs::write(&path, []).unwrap();
        MotionFlag(path)
    });
    let passive = motion.is_none();
    let timeout = Duration::from_secs(8);
    let codec = match std::env::var("RCR_LATENCY_CODEC").as_deref() {
        Ok("h264") => VIDEO_CODEC_H264,
        _ => VIDEO_CODEC_HEVC,
    };
    let fps = std::env::var("RCR_LATENCY_FPS")
        .map_or(60, |value| value.parse::<u32>().expect("test FPS"));
    let profile = test_profile();
    let cap = test_kbps();
    let capture_fps = std::env::var("RCR_LATENCY_EXPECT_FPS")
        .map_or(fps, |value| value.parse::<u32>().expect("expected capture FPS"));
    let input_hz = motion.as_ref().map_or(0, |_| {
        std::env::var("RCR_LATENCY_INPUT_HZ").map_or(0, |value| value.parse::<u32>().expect("test mouse rate"))
    });
    let delay = one_way_delay();
    let one_way_ms = delay.as_millis();
    let keep_cursor = passive || std::env::var_os("RCR_LATENCY_KEEP_CURSOR").is_some();
    let input_interval = (input_hz != 0).then(|| Duration::from_secs(1) / input_hz);
    let (capture_size, dimensions) = match std::env::var("RCR_LATENCY_SIZE").as_deref() {
        Ok("balanced") => (CaptureSize::Balanced, (2560, 1662)),
        _ => (CaptureSize::Compact, (1920, 1246)),
    };
    let (samples, measurements) = mpsc::channel();
    let serve = move |conn, attempt: &ConnectAttempt| {
        stream(conn, || {
            let mut capture = native::Capture::start(capture_size)?;
            assert_eq!(capture.dimensions(), dimensions);
            capture.measurements = Some(samples);
            capture.keep_cursor_for_measurement = keep_cursor;
            Ok(capture)
        }, attempt, native_authorized, &test_quality())
    };
    let (conn, host, link, relay, route) = if std::env::var("RCR_LATENCY_ROUTE").as_deref() == Ok("relay") {
        let (relay, conn) = LocalRelay::start(delay, serve);
        (conn, None, None, Some(relay), "relay")
    } else {
        let listener = Listener::bind(("127.0.0.1", 0)).unwrap();
        let local = listener.local_addr().unwrap();
        let link = (!delay.is_zero()).then(|| delayed_link(local, delay, 0));
        let address = link.as_ref().map_or(local, |(address, _)| *address).to_string();
        let host = thread::spawn(move || {
            let (transport, _) = listener.accept(timeout).unwrap().establish(TransportKind::Direct).unwrap();
            serve(Conn::new(Box::new(transport)).unwrap(), &ConnectAttempt::default()).unwrap();
        });
        let conn = Conn::new(Box::new(QuicTransport::connect(&address, timeout, &ConnectAttempt::default()).unwrap())).unwrap();
        (conn, Some(host), link, None, "direct")
    };
    let (mut reader, mut writer) = conn.into_split();
    let mut video = reader.video_receiver().unwrap();
    assert!(if codec == VIDEO_CODEC_HEVC { vt::supports_hevc() } else { vt::supports_h264() });
    let wire_modes = if codec == VIDEO_CODEC_HEVC {
        [FrameMode::HevcKey as u8, FrameMode::HevcDelta as u8]
    } else {
        [FrameMode::H264Key as u8, FrameMode::H264Delta as u8]
    };
    let mut quality = Writer::new();
    quality.u32(80).u32(fps).u32(cap).u8(1).u8(0).u8(profile as u8);
    writer.send(&Frame::new(MsgType::SetQuality, 0, quality.finish())).unwrap();
    writer.send(&Frame::new(MsgType::VideoCodec, 1, vec![codec])).unwrap();
    let (mut epoch, mut id) = (0, 0);
    let mut gaps = 0;
    let mut missing = 0u32;
    let mut input_count = 0;
    let mut read_video = |for_time: Duration, with_input: bool| {
        let deadline = Instant::now() + for_time;
        let mut next_input = Instant::now();
        let mut received = 0;
        let mut bytes = 0usize;
        while Instant::now() < deadline {
            if let Some(step) = input_interval.filter(|_| with_input && Instant::now() >= next_input) {
                let mut mouse = Writer::new();
                mouse.i32(700 + (input_count * 17) % 440).i32(500 + (input_count * 13) % 210);
                writer.send(&Frame::new(MsgType::MouseMove, input_count as u32, mouse.finish())).unwrap();
                input_count += 1;
                next_input = (next_input + step).max(Instant::now());
            }
            while let Some(packet) = video.try_recv() {
                if packet.epoch >= epoch && wire_modes.contains(&packet.begin.mode) {
                    assert_eq!((packet.begin.width, packet.begin.height), dimensions);
                    assert!(epoch == 0 || packet.epoch == epoch, "unexpected epoch during fixed settings");
                    if codec == VIDEO_CODEC_H264 && packet.begin.is_keyframe() {
                        assert_eq!(h264_sps(packet.payload()).2, 1);
                    }
                    if packet.epoch == epoch {
                        missing += packet.begin.frame_id.saturating_sub(id).saturating_sub(1);
                    }
                    epoch = packet.epoch;
                    id = packet.begin.frame_id;
                    received += 1;
                    bytes += quic::video::wire_bytes(packet.tiles.len(), packet.payload().len());
                }
            }
            if video.take_recovery() {
                gaps += 1;
                writer.send(&Frame::new(MsgType::RequestKeyFrame, 0, vec![])).unwrap();
            }
            if let Some(frame) = video.with_control_wake(|| reader.recv_timeout(Duration::from_millis(5))).unwrap() {
                if frame.msg_type == MsgType::VideoCodec as u16 && frame.seq == 1 {
                    assert!(frame.payload.starts_with(&[VIDEO_CODEC_EPOCH, codec]), "codec fallback: {:?}", frame.payload);
                }
            }
        }
        (received, bytes)
    };
    assert!(read_video(Duration::from_secs(3), false).0 > 0, "no moving screen packets");
    let start = Instant::now();
    let (received, bytes) = read_video(Duration::from_secs(10), true);
    let end = Instant::now();
    drop(motion);
    read_video(Duration::from_millis(500), false);
    if one_way_ms == 0 {
        assert_eq!(gaps, 0, "loopback player detected a video gap");
    }
    let mut requests = Vec::new();
    for i in 0..20 {
        thread::sleep(Duration::from_millis(147 + (i * 17) % 101));
        while let Some(packet) = video.try_recv() {
            assert_eq!(packet.epoch, epoch);
            id = id.max(packet.begin.frame_id);
        }
        let start = Instant::now();
        writer.send(&Frame::new(MsgType::RequestKeyFrame, 0, vec![])).unwrap();
        loop {
            while let Some(packet) = video.try_recv() {
                assert_eq!(packet.epoch, epoch);
                if packet.begin.is_keyframe() && packet.begin.frame_id > id {
                    id = packet.begin.frame_id;
                    requests.push((id, start, Instant::now()));
                    break;
                }
            }
            if requests.len() > i as usize {
                break;
            }
            assert!(start.elapsed() < timeout, "idle keyframe request timed out");
            if let Some(frame) = video.with_control_wake(|| reader.recv_timeout(Duration::from_millis(5))).unwrap() {
                assert_ne!(frame.msg_type, MsgType::ScreenInfo as u16);
            }
        }
    }
    writer.send(&Frame::new(MsgType::Disconnect, 0, vec![])).unwrap();
    if let Some(host) = host {
        host.join().unwrap();
    }
    drop(relay);
    drop(link);
    let measured: Vec<_> = measurements.try_iter().collect();
    let mut recovery = Vec::new();
    let mut next_key = Vec::new();
    for (id, requested, received) in requests {
        let sample = measured.iter().find(|sample| sample.sent.as_ref().is_some_and(|tx| {
            // The receiver already assembled the keyframe. The test may
            // disconnect before its final QUIC acknowledgement returns.
            (tx.epoch, tx.id) == (epoch, id) && sample.keyframe
        })).expect("no host record for the received recovery frame");
        next_key.push(received.duration_since(requested).as_micros() as u64);
        if sample.at >= requested {
            recovery.push(*next_key.last().unwrap());
        }
    }
    if !passive {
        assert!(recovery.len() >= 18, "too many recovery frames were already encoding before the request");
    }
    let all: Vec<_> = measured.iter().filter(|sample| sample.at >= start && sample.at < end).collect();
    let mut times = Vec::new();
    let mut capture_times = Vec::new();
    let mut encodes = Vec::new();
    let mut rtts = Vec::new();
    let mut vt_dropped = 0;
    let mut send_failed = 0;
    let mut last_capture = 0;
    let mut reused = 0;
    let mut timestamp_missing = 0;
    for sample in &all {
        assert_eq!(sample.fps, capture_fps);
        if sample.timing.captured == last_capture {
            reused += 1;
        }
        last_capture = sample.timing.captured;
        if let Some(tx) = &sample.sent {
            send_failed += usize::from(!tx.delivered);
            if tx.delivered && !sample.keyframe {
                capture_times.extend(tx.capture_to_queue_us);
                rtts.push(tx.rtt.as_micros() as u64);
                if let Some(age) = tx.display_to_queue_us {
                    times.push(age);
                } else {
                    timestamp_missing += 1;
                }
                encodes.push(sample.encode_time.as_micros() as u64);
            }
        } else {
            vt_dropped += 1;
        }
    }
    let (first, last) = (all.first().unwrap().timing, all.last().unwrap().timing);
    if !passive {
        assert!(!times.is_empty(), "ScreenCaptureKit returned no usable display timestamps");
    }
    let quantile = |values: &mut [u64], percent| {
        if values.is_empty() { f64::NAN } else { percentile(values, percent) }
    };
    eprintln!(
        "Mac {route} loopback codec={codec} {}x{} profile={profile:?} fps_requested={fps} cap_kbps={cap} capture_fps={capture_fps} input_hz={input_hz} mouse_moves={input_count} one_way_ms={one_way_ms} cursor_visible={keep_cursor} seconds={:.3} received={received} fps={:.2} video_kbps={:.2} captured={} overwritten={} reused={reused} vt_dropped={vt_dropped} send_failed={send_failed} gaps={gaps} missing_ids={missing} samples={} timestamp_missing={timestamp_missing} display_to_quic_queue_p50_ms={:.3} p95_ms={:.3} encode_p95_ms={:.3} recovery_samples={} idle_request_p50_ms={:.3} idle_request_p95_ms={:.3}",
        dimensions.0, dimensions.1,
        (end - start).as_secs_f64(), received as f64 / (end - start).as_secs_f64(),
        bytes as f64 * 8.0 / (end - start).as_secs_f64() / 1_000.0,
        last.captured - first.captured + 1, last.overwritten - first.overwritten,
        times.len(), quantile(&mut times, 50), quantile(&mut times, 95),
        quantile(&mut encodes, 95), recovery.len(), quantile(&mut recovery, 50), quantile(&mut recovery, 95),
    );
    if passive {
        eprintln!("Mac passive recovery route={route} requests={} next_key_p95_ms={:.3} fresh_keyframes={} fresh_key_p95_ms={:.3} quic_rtt_p50_ms={:.3}",
            next_key.len(), quantile(&mut next_key, 95), recovery.len(), quantile(&mut recovery, 95),
            quantile(&mut rtts, 50));
    }
    if !capture_times.is_empty() {
        eprintln!("Mac capture_callback_to_queue route={route} codec={codec} p50_ms={:.3} p95_ms={:.3}",
            percentile(&mut capture_times, 50), percentile(&mut capture_times, 95));
    }
}
