use super::*;
use rcremote::codec::FrameMode;
use rcremote::proto::{VIDEO_CODEC_EPOCH, VIDEO_CODEC_H264, VIDEO_CODEC_HEVC};
use rcremote::rate::adaptive::Profile;
use std::collections::VecDeque;
use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Instant;

mod synthetic;

extern "C" {
    fn mach_absolute_time() -> u64;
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
    pub(super) display_to_queue_us: Option<u64>,
    pub(super) capture_to_queue_us: Option<u64>,
    pub(super) rtt: Duration,
    pub(super) delivered: bool,
    pub(super) wire_bytes: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum InputProbe {
    Pointer(bool),
    Keyboard(bool),
}

impl InputProbe {
    pub(super) fn from_input(command: &Input) -> Option<Self> {
        match command {
            Input::Move(480, 620) => Some(Self::Pointer(false)),
            Input::Move(1440, 620) => Some(Self::Pointer(true)),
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
struct KeyFixture(Child);

impl KeyFixture {
    fn start() -> Self {
        use std::io::Read;
        let path = std::env::var_os("RCR_LATENCY_INPUT_FIXTURE")
            .expect("compile native/tests/macos_latency_input.swift and set RCR_LATENCY_INPUT_FIXTURE");
        let mut fixture = Self(Command::new(path).arg("--keyboard").stdout(Stdio::piped()).spawn().unwrap());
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
    input_trials(keyboard, fixture, "real-screen", native_authorized, |samples, input_samples| {
        let mut capture = native::Capture::start(CaptureSize::Compact)?;
        capture.measurements = Some(samples);
        capture.input_measurements = Some(input_samples);
        Ok(capture)
    });
}

#[test]
#[ignore = "uses VideoToolbox and loopback QUIC, with no screen capture or system input"]
fn offscreen_hardware_video_and_input() {
    let keyboard = std::env::var("RCR_LATENCY_INPUT").as_deref() != Ok("pointer");
    input_trials(keyboard, None, "offscreen", || true, synthetic::Desktop::start);
}

fn input_trials<D: Desktop>(
    keyboard: bool,
    mut fixture: Option<KeyFixture>,
    source: &str,
    authorized: fn() -> bool,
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
    let deadline = Instant::now() + timeout;
    while !controller.supports_mode(mode) {
        match received.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap() {
            NetEvent::ConnectionFailed(error) | NetEvent::Disconnected(error) => panic!("{error}"),
            _ => {}
        }
    }
    controller.set_quality(80, 60, cap, true, false, Profile::Balanced);
    controller.set_video_mode(mode);
    let find_color = |right: bool, after: Instant| {
        let deadline = Instant::now() + timeout;
        loop {
            match received.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap() {
                NetEvent::Frame(slot) => {
                    let Some(frame) = slot.lock().unwrap().take() else { continue };
                    if frame.codec_label != codec || frame.ready_at < after { continue; }
                    assert_eq!((frame.width, frame.height), (1920, 1246));
                    let offset = (frame.height as usize / 2) * frame.stride + (frame.width as usize / 2) * 4;
                    let pixel = &frame.data[offset..offset + 4];
                    let (green, red) = (i32::from(pixel[1]), i32::from(pixel[2]));
                    if (right && green - red > 80) || (!right && red - green > 80) {
                        return (frame.epoch, frame.frame_id, frame.ready_at);
                    }
                }
                NetEvent::ConnectionFailed(error) | NetEvent::Disconnected(error) => panic!("{error}"),
                _ => {}
            }
        }
    };
    let sent = Instant::now();
    controller.send_mouse_move(480, 620);
    find_color(false, sent);
    let mut moving = None;
    if source == "offscreen" && std::env::var_os("RCR_LATENCY_OFFSCREEN_MOTION").is_some() {
        const CLOCK_PROCESS_CPUTIME_ID: u32 = 12;
        let cpu_before = unsafe { clock_gettime_nsec_np(CLOCK_PROCESS_CPUTIME_ID) };
        let start = Instant::now();
        let mut decoded = 0;
        let mut missing = 0u32;
        let mut unique = None;
        while start.elapsed() < Duration::from_secs(5) {
            if let Ok(NetEvent::Frame(slot)) = received.recv_timeout(Duration::from_millis(100)) {
                if let Some(frame) = slot.lock().unwrap().take().filter(|f| f.codec_label == codec) {
                    let stamp = (frame.epoch, frame.frame_id);
                    if unique != Some(stamp) {
                        if let Some((epoch, id)) = unique {
                            let distance = stamp.1.wrapping_sub(id);
                            if stamp.0 == epoch && (2..=0x7fff_ffff).contains(&distance) {
                                missing += distance - 1;
                            }
                        }
                        decoded += 1;
                        unique = Some(stamp);
                    }
                }
            }
        }
        let elapsed_cpu = unsafe { clock_gettime_nsec_np(CLOCK_PROCESS_CPUTIME_ID) }.saturating_sub(cpu_before);
        moving = Some((start, Instant::now(), decoded, missing, elapsed_cpu));
    }
    let mut right = false;
    let mut observations = Vec::new();
    let mut input_windows = Vec::new();
    let spread_phase = source == "offscreen" && std::env::var_os("RCR_LATENCY_INPUT_JITTER").is_some();
    for under_load in [false, true] {
        let mut times = Vec::new();
        let started = Instant::now();
        for index in 0..count {
            // Spread repeated operations across the 60 Hz capture cycle and the
            // slower paced video cycle without introducing run-to-run randomness.
            let pause_ms = if spread_phase { 60 + (index * 17 % 31) as u64 } else { 75 };
            thread::sleep(Duration::from_millis(pause_ms));
            if under_load {
                let current_x = if right { 1440 } else { 480 };
                let start = Instant::now();
                let moves = if source == "offscreen" { 15 } else { 40 };
                for sample in 0..moves {
                    let at = start + Duration::from_millis(sample * 10);
                    thread::sleep(at.saturating_duration_since(Instant::now()));
                    controller.send_mouse_move(current_x + (sample as i32 % 17), 620);
                }
            }
            right = !right;
            if let Some(fixture) = &mut fixture {
                assert!(fixture.0.try_wait().unwrap().is_none(), "keyboard fixture lost focus");
            }
            let ticks = unsafe { mach_absolute_time() };
            let sent = Instant::now();
            if keyboard {
                let key = if right { 0x27 } else { 0x25 }; // VK_RIGHT / VK_LEFT
                controller.send_key(key, true);
                controller.send_key(key, false);
            } else {
                controller.send_mouse_move(if right { 1440 } else { 480 }, 620);
            }
            let (epoch, id, decoded) = find_color(right, sent);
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
    if source == "offscreen" {
        for _ in 0..8 {
            let requested = Instant::now();
            controller.request_keyframe();
            let until = requested + Duration::from_millis(175);
            let mut decoded = Vec::new();
            while let Ok(event) = received.recv_timeout(until.saturating_duration_since(Instant::now())) {
                if let NetEvent::Frame(slot) = event {
                    if let Some(frame) = slot.lock().unwrap().take().filter(|frame| frame.ready_at >= requested) {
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
        for index in 0..count {
            thread::sleep(Duration::from_millis(85));
            let requested = Instant::now();
            controller.request_keyframe();
            // Let the request and the input arrive at different points in the
            // capture cycle while the recovery keyframe is still in flight.
            thread::sleep(Duration::from_millis(7 + (index * 5 % 12) as u64));
            right = !right;
            let sent = Instant::now();
            if keyboard {
                let key = if right { 0x27 } else { 0x25 };
                controller.send_key(key, true);
                controller.send_key(key, false);
            } else {
                controller.send_mouse_move(if right { 1440 } else { 480 }, 620);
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
    let input_samples: Vec<_> = input_measurements.try_iter().collect();
    if !recovery_observations.is_empty() {
        let mut recovery = Vec::new();
        let mut epoch = None;
        for (requested, decoded) in recovery_observations {
            let first = decoded.iter().find(|&&(e, id, _)| {
                samples.iter().any(|sample| sample.keyframe && sample.at >= requested &&
                    sample.sent.as_ref().is_some_and(|tx| (tx.epoch, tx.id) == (e, id)))
            });
            if let Some(&(e, _, ready)) = first {
                assert!(epoch.replace(e).is_none_or(|previous| previous == e), "ordinary recovery changed the video epoch");
                recovery.push(ready.duration_since(requested).as_micros() as u64);
            }
        }
        assert_eq!(recovery.len(), 8, "expected a decoded recovery frame for each request");
        eprintln!("Mac offscreen-recovery codec={codec} route={route} samples={} keyframe_to_decoded_p50_ms={:.3} p95_ms={:.3}",
            recovery.len(), percentile(&mut recovery, 50), percentile(&mut recovery, 95));
    }
    if !inputs_during_recovery.is_empty() {
        let mut feedback = Vec::new();
        let mut predicted = Vec::new();
        let mut after_request = Vec::new();
        for (requested, sent, epoch, id, ready) in inputs_during_recovery {
            let sample = samples.iter().find(|s| s.sent.as_ref().is_some_and(|t| (t.epoch, t.id) == (epoch, id)))
                .expect("missing the recovered input's video sample");
            let elapsed = ready.duration_since(sent).as_micros() as u64;
            feedback.push(elapsed);
            after_request.push(ready.duration_since(requested).as_micros() as u64);
            if !sample.keyframe {
                predicted.push(elapsed);
            }
        }
        let predicted_p95 = if predicted.is_empty() { f64::NAN } else { percentile(&mut predicted, 95) };
        eprintln!("Mac input-during-recovery kind={kind} codec={codec} route={route} samples={} p50_ms={:.3} p95_ms={:.3} predictive_samples={} predictive_p95_ms={:.3} request_to_feedback_p95_ms={:.3}",
            feedback.len(), percentile(&mut feedback, 50), percentile(&mut feedback, 95), predicted.len(), predicted_p95,
            percentile(&mut after_request, 95));
    }
    if let Some((start, end, decoded, missing, cpu_ns)) = moving {
        let encoded: Vec<_> = samples.iter().filter(|sample| (start..end).contains(&sample.at)).collect();
        let sent: Vec<_> = encoded.iter().filter_map(|s| s.sent.as_ref()).filter(|t| t.delivered).collect();
        let mut capture = sent.iter().filter_map(|t| t.capture_to_queue_us).collect::<Vec<_>>();
        let mut compression = encoded.iter().filter(|s| s.sent.is_some()).map(|s| s.encode_time.as_micros() as u64).collect::<Vec<_>>();
        let mut rtts = sent.iter().map(|t| t.rtt.as_micros() as u64).collect::<Vec<_>>();
        let bytes = sent.iter().map(|t| t.wire_bytes).sum::<usize>();
        let seconds = end.duration_since(start).as_secs_f64();
        assert!(decoded > 0 && !capture.is_empty() && !compression.is_empty());
        eprintln!(
            "Mac offscreen-motion codec={codec} route={route} cap_kbps={cap} sent_fps={:.2} decoded_fps={:.2} video_kbps={:.2} vt_skips={} missing_frame_ids={missing} capture_to_queue_p50_ms={:.3} capture_to_queue_p95_ms={:.3} encode_p95_ms={:.3} quic_rtt_p50_ms={:.3} loopback_cpu_pct_one_core={:.1}",
            sent.len() as f64 / seconds, f64::from(decoded) / seconds, bytes as f64 * 8.0 / seconds / 1000.0,
            encoded.iter().filter(|s| s.sent.is_none()).count(), percentile(&mut capture, 50),
            percentile(&mut capture, 95), percentile(&mut compression, 95), percentile(&mut rtts, 50), cpu_ns as f64 / seconds / 10_000_000.0,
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
        let send_to_host_us = input.received_at.duration_since(sent).as_micros();
        let host_receive_to_post_us = input.posted_at.duration_since(input.received_at).as_micros();
        let post_to_capture_us = sample.capture_to_encode_us.map_or(i128::MIN, |capture_to_encode| {
            let send_to_post = input.posted_at.duration_since(sent).as_micros() as i128;
            sample.at.duration_since(sent).as_micros() as i128 - send_to_post - i128::from(capture_to_encode)
        });
        let line = format!(
            "interaction kind={kind} codec={codec} route={route} load={load} index={index} right={right} epoch={epoch} id={id} key={} input_advance={} send_ticks={ticks} display_ticks={} capture_ticks={} send_to_host_us={send_to_host_us} host_receive_to_post_us={host_receive_to_post_us} post_to_capture_us={post_to_capture_us} input_to_encode_us={} encode_us={} input_to_queue_us={} display_to_queue_us={} capture_to_queue_us={} queue_to_decoded_us={} total_us={} capture_to_encode_us={} frame_check_wait_us={}",
            sample.keyframe, sample.input_advance, sample.timing.display_time, sample.timing.received_at,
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

fn test_kbps() -> u32 {
    std::env::var("RCR_LATENCY_KBPS").map_or(0, |v| v.parse().expect("test bitrate cap"))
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
    _forwarder: Option<mpsc::Sender<()>>,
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
        let link = (!delay.is_zero()).then(|| delayed_link(local, delay));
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

// A loopback forwarder adds propagation delay in both directions without
// changing interface settings or sending test traffic off this machine.
fn delayed_link(host: SocketAddr, delay: Duration) -> (SocketAddr, mpsc::Sender<()>) {
    let socket = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
    socket.set_nonblocking(true).unwrap();
    let address = socket.local_addr().unwrap();
    let (stop, running) = mpsc::channel();
    thread::spawn(move || {
        let mut client = None;
        let mut packet = [0; 65536];
        let mut pending = VecDeque::<(Instant, SocketAddr, Vec<u8>)>::new();
        while matches!(running.try_recv(), Err(mpsc::TryRecvError::Empty)) {
            for _ in 0..64 {
                match socket.recv_from(&mut packet) {
                    Ok((length, source)) if source == host => {
                        if let Some(client) = client {
                            pending.push_back((Instant::now() + delay, client, packet[..length].to_vec()));
                        }
                    }
                    Ok((length, source)) => {
                        client = Some(source);
                        pending.push_back((Instant::now() + delay, host, packet[..length].to_vec()));
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                    Err(error) => panic!("loopback forwarder receive failed: {error}"),
                }
            }
            while pending.front().is_some_and(|(when, _, _)| *when <= Instant::now()) {
                let (_, target, bytes) = pending.pop_front().unwrap();
                socket.send_to(&bytes, target).unwrap();
            }
            thread::sleep(Duration::from_micros(350));
        }
    });
    (address, stop)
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
    capture.configure_capture(45, CaptureFormat::SrgbBgra).unwrap();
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
    std::fs::write(&motion, []).unwrap();
    struct MotionFlag(PathBuf);
    impl Drop for MotionFlag {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let motion = MotionFlag(motion);
    let timeout = Duration::from_secs(8);
    let codec = match std::env::var("RCR_LATENCY_CODEC").as_deref() {
        Ok("h264") => VIDEO_CODEC_H264,
        _ => VIDEO_CODEC_HEVC,
    };
    let fps = std::env::var("RCR_LATENCY_FPS")
        .map_or(60, |value| value.parse::<u32>().expect("test FPS"));
    let profile = match std::env::var("RCR_LATENCY_PROFILE").as_deref() {
        Ok("data-saver") => Profile::DataSaver,
        Ok("sharp") => Profile::Sharp,
        _ => Profile::Balanced,
    };
    let cap = test_kbps();
    let capture_fps = std::env::var("RCR_LATENCY_EXPECT_FPS")
        .map_or(fps, |value| value.parse::<u32>().expect("expected capture FPS"));
    let input_hz = std::env::var("RCR_LATENCY_INPUT_HZ")
        .map_or(0, |value| value.parse::<u32>().expect("test mouse rate"));
    let delay = one_way_delay();
    let one_way_ms = delay.as_millis();
    let keep_cursor = std::env::var_os("RCR_LATENCY_KEEP_CURSOR").is_some();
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
        let link = (!delay.is_zero()).then(|| delayed_link(local, delay));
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
    for (id, requested, received) in requests {
        let sample = measured.iter().find(|sample| sample.sent.as_ref().is_some_and(|tx| {
            // The receiver already assembled the keyframe. The test may
            // disconnect before its final QUIC acknowledgement returns.
            (tx.epoch, tx.id) == (epoch, id) && sample.keyframe
        })).expect("no host record for the received recovery frame");
        if sample.at >= requested {
            recovery.push(received.duration_since(requested).as_micros() as u64);
        }
    }
    assert!(recovery.len() >= 18, "too many recovery frames were already encoding before the request");
    let all: Vec<_> = measured.iter().filter(|sample| sample.at >= start && sample.at < end).collect();
    let mut times = Vec::new();
    let mut capture_times = Vec::new();
    let mut encodes = Vec::new();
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
    assert!(!times.is_empty(), "ScreenCaptureKit returned no usable display timestamps");
    eprintln!(
        "Mac {route} loopback codec={codec} {}x{} profile={profile:?} fps_requested={fps} cap_kbps={cap} capture_fps={capture_fps} input_hz={input_hz} mouse_moves={input_count} one_way_ms={one_way_ms} cursor_visible={keep_cursor} seconds={:.3} received={received} fps={:.2} video_kbps={:.2} captured={} overwritten={} reused={reused} vt_dropped={vt_dropped} send_failed={send_failed} gaps={gaps} missing_ids={missing} samples={} timestamp_missing={timestamp_missing} display_to_quic_queue_p50_ms={:.3} p95_ms={:.3} encode_p95_ms={:.3} recovery_samples={} idle_request_p50_ms={:.3} idle_request_p95_ms={:.3}",
        dimensions.0, dimensions.1,
        (end - start).as_secs_f64(), received as f64 / (end - start).as_secs_f64(),
        bytes as f64 * 8.0 / (end - start).as_secs_f64() / 1_000.0,
        last.captured - first.captured + 1, last.overwritten - first.overwritten,
        times.len(), percentile(&mut times, 50), percentile(&mut times, 95),
        percentile(&mut encodes, 95), recovery.len(), percentile(&mut recovery, 50), percentile(&mut recovery, 95),
    );
    if !capture_times.is_empty() {
        eprintln!("Mac capture_callback_to_queue route={route} codec={codec} p50_ms={:.3} p95_ms={:.3}",
            percentile(&mut capture_times, 50), percentile(&mut capture_times, 95));
    }
}
