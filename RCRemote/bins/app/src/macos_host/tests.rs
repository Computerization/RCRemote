use super::control::decode_input;
use super::*;
use crate::client::{self, NetEvent};
use crate::display::Resolution;
use rcremote::proto::Reader;
use std::sync::atomic::{AtomicBool, AtomicU32};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Instant;

const WIDTH: u16 = 192;
const HEIGHT: u16 = 128;
const TIMEOUT: Duration = Duration::from_secs(8);
const ORIGINAL_PIXEL: [u8; 4] = [17, 42, 231, 255];
const CHANGED_PIXEL: [u8; 4] = [203, 77, 29, 255];
const ORIGINAL_RGB565_PIXEL: [u8; 4] = [16, 40, 231, 255];
const CHANGED_RGB565_PIXEL: [u8; 4] = [206, 77, 24, 255];

struct TestDesktop {
    dimensions: (u16, u16),
    inputs: Sender<Input>,
    changed: Arc<AtomicBool>,
}

impl Desktop for TestDesktop {
    type Input = Sender<Input>;

    fn dimensions(&self) -> (u16, u16) {
        self.dimensions
    }

    fn input(&self) -> Self::Input {
        self.inputs.clone()
    }

    fn read(&mut self, pixels: &mut [u8]) -> Result<CaptureRead<()>, String> {
        thread::sleep(Duration::from_millis(15));
        for pixel in pixels.chunks_exact_mut(4) {
            pixel.copy_from_slice(&ORIGINAL_PIXEL);
        }
        if self.changed.load(Ordering::Acquire) {
            pixels[..4].copy_from_slice(&CHANGED_PIXEL);
        }
        Ok(CaptureRead::Frame(()))
    }
}

impl InputSink for Sender<Input> {
    fn send(&mut self, input: Input) {
        let _ = Sender::send(self, input);
    }
}

fn event(events: &Receiver<NetEvent>, mut expect: impl FnMut(NetEvent) -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let event = events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("desktop client event timed out");
        if let NetEvent::ConnectionFailed(error) | NetEvent::Disconnected(error) = &event {
            panic!("client disconnected before expected event: {error}");
        }
        if expect(event) {
            return;
        }
    }
}

fn codec_reply(reader: &mut rcremote::net::ConnReader, seq: u32) -> Vec<u8> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "control reply timed out");
        if let Some(frame) = reader.recv_timeout(remaining).unwrap() {
            if frame.msg_type == MsgType::VideoCodec as u16
                && frame.seq == seq
                && frame.payload.len() == 1
            {
                return frame.payload;
            }
        }
    }
}

#[track_caller]
fn video_packet(
    video: &mut quic::video::Receiver,
    stage: &str,
    mut select: impl FnMut(&quic::video::Packet) -> bool,
) -> quic::video::Packet {
    let deadline = Instant::now() + TIMEOUT;
    let mut unmatched = 0;
    let mut last_unmatched = None;
    while Instant::now() < deadline {
        if let Some(packet) = video.try_recv() {
            if select(&packet) {
                return packet;
            }
            unmatched += 1;
            last_unmatched = Some((
                packet.epoch,
                packet.begin.frame_id,
                packet.begin.mode,
                packet.begin.fmt,
                packet.begin.comp,
                packet.payload().len(),
            ));
        } else {
            thread::sleep(Duration::from_millis(2));
        }
    }
    panic!(
        "{stage}: expected video packet timed out after {TIMEOUT:?}; \
         unmatched={unmatched}, last (epoch, id, mode, fmt, comp, bytes)={last_unmatched:?}"
    );
}

fn assert_compressed(packet: &quic::video::Packet, width: u16, height: u16) {
    assert_eq!(
        (packet.begin.width, packet.begin.height, packet.begin.stride),
        (width, height, u32::from(width) * 2)
    );
    assert_eq!(
        (packet.begin.fmt, packet.begin.comp),
        (codec::FMT_RGB565, 1)
    );
}

fn check_controller(
    code: &str,
    route: TransportKind,
    inputs: Receiver<Input>,
    changed: Arc<AtomicBool>,
    end: impl FnOnce(&client::ClientHandle),
) {
    let (address, token) = client::parse_target(code).unwrap();
    let (tx, events) = mpsc::channel();
    let controller = client::start(address, token, true, tx);
    event(
        &events,
        |event| matches!(event, NetEvent::Connected(kind, _) if kind == route),
    );
    event(&events, |event| {
        matches!(event, NetEvent::ScreenInfo { w, h, monitor: 0, monitors: 1 }
        if (w, h) == (u32::from(WIDTH), u32::from(HEIGHT)))
    });
    event(&events, |event| {
        matches!(event, NetEvent::Frame(frame)
        if frame.lock().unwrap().take().is_some_and(|frame| !frame.true_color && frame.data[..4] == ORIGINAL_RGB565_PIXEL))
    });
    changed.store(true, Ordering::Release);
    event(&events, |event| {
        matches!(event, NetEvent::Frame(frame)
        if frame.lock().unwrap().take().is_some_and(|frame| {
            !frame.true_color && frame.data[..4] == CHANGED_RGB565_PIXEL && frame.tiles.len() == 1
        }))
    });
    controller.request_keyframe();
    event(&events, |event| {
        matches!(event, NetEvent::Frame(frame)
        if frame.lock().unwrap().take().is_some_and(|frame| {
            !frame.true_color && frame.data[..4] == CHANGED_RGB565_PIXEL && frame.tiles.is_empty()
        }))
    });

    controller.send_mouse_move(83, 55);
    controller.send_mouse_button(0, true);
    controller.send_mouse_button(0, false);
    controller.send_wheel(-120, true);
    controller.send_key(0x41, true);
    controller.send_key(0x41, false);
    let text = "远🙂".encode_utf16().collect::<Vec<_>>();
    controller.send_text(&text);
    for expected in [
        Input::Move(83, 55),
        Input::Button(0, true),
        Input::Button(0, false),
        Input::Wheel(-120, true),
        Input::Key(0x41, true),
        Input::Key(0x41, false),
        Input::Text(text),
    ] {
        assert_eq!(inputs.recv_timeout(TIMEOUT).unwrap(), expected);
    }
    end(&controller);
    let deadline = Instant::now() + TIMEOUT;
    while let Ok(event) = events.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        if matches!(event, NetEvent::Disconnected(_)) {
            return;
        }
    }
    panic!("desktop client did not observe session disconnect");
}

#[test]
fn mac_host_accepts_existing_lan_controller_and_stops_active_session() {
    let listener = Listener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let (inputs, received) = mpsc::channel();
    let changed = Arc::new(AtomicBool::new(false));
    let captures = Arc::new(AtomicU32::new(0));
    let captured = Arc::clone(&captures);
    let pixels_changed = Arc::clone(&changed);
    let host = Host::listen(
        listener,
        move || {
            captured.fetch_add(1, Ordering::Relaxed);
            Ok(TestDesktop {
                dimensions: (WIDTH, HEIGHT),
                inputs: inputs.clone(),
                changed: Arc::clone(&pixels_changed),
            })
        },
        || true,
    )
    .unwrap();
    let code = host.status().code.unwrap();

    let attempt = ConnectAttempt::default();
    let transport = QuicTransport::connect(&addr.to_string(), TIMEOUT, &attempt).unwrap();
    let mut conn = Conn::new(Box::new(transport)).unwrap();
    assert!(session::preview_host(&mut conn, true, TIMEOUT).is_ok());
    conn.shutdown();
    let transport = QuicTransport::connect(&addr.to_string(), TIMEOUT, &attempt).unwrap();
    let mut conn = Conn::new(Box::new(transport)).unwrap();
    assert!(session::authenticate_client(&mut conn, "wrong code", "wrong", true).is_err());
    conn.shutdown();

    assert_eq!(captures.load(Ordering::Relaxed), 0);
    check_controller(&code, TransportKind::Direct, received, changed, |_| {
        host.stop()
    });
    assert_eq!(captures.load(Ordering::Relaxed), 1);
}

#[test]
fn mac_host_checks_local_permissions_even_with_a_valid_token() {
    let listener = Listener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let host = Host::listen::<TestDesktop>(
        listener,
        || panic!("capture must not start after local authorization is denied"),
        || false,
    )
    .unwrap();
    let token = conncode::decode(&host.status().code.unwrap())
        .unwrap()
        .token;
    let attempt = ConnectAttempt::default();
    let transport = QuicTransport::connect(&addr.to_string(), TIMEOUT, &attempt).unwrap();
    let mut conn = Conn::new(Box::new(transport)).unwrap();
    let _ = session::authenticate_client(&mut conn, "test", &token, true);
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let status = host.status();
        assert!(!status.connected);
        if status.stopped {
            assert!(status.error.is_some());
            break;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn mac_host_streams_to_existing_controller_over_private_relay() {
    let key = relay::random_secret();
    let node = quic::relay::Service::start(0, key.clone()).unwrap();
    let address = format!("127.0.0.1:{}", node.port());
    let (inputs, received) = mpsc::channel();
    let changed = Arc::new(AtomicBool::new(false));
    let desktop = TestDesktop {
        dimensions: (WIDTH, HEIGHT),
        inputs,
        changed: Arc::clone(&changed),
    };
    let host = Host::register_relay(address, Some(key), || Ok(desktop), || true).unwrap();
    let code = relay_code(&host);
    check_controller(
        &code,
        TransportKind::Relay,
        received,
        changed,
        |controller| controller.disconnect(),
    );
}

fn relay_code(host: &Host) -> String {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let status = host.status();
        if let Some(code) = status.code {
            return code;
        }
        assert!(
            !status.stopped && Instant::now() < deadline,
            "{:?}",
            status.error
        );
        thread::sleep(Duration::from_millis(15));
    }
}

#[test]
fn mac_host_keeps_compressed_video_when_relay_requests_raw() {
    let key = relay::random_secret();
    let node = quic::relay::Service::start(0, key.clone()).unwrap();
    let (inputs, _received) = mpsc::channel();
    let changed = Arc::new(AtomicBool::new(false));
    let desktop = TestDesktop {
        dimensions: (WIDTH, HEIGHT),
        inputs,
        changed: Arc::clone(&changed),
    };
    let host = Host::register_relay(
        format!("127.0.0.1:{}", node.port()),
        Some(key),
        || Ok(desktop),
        || true,
    )
    .unwrap();
    let (address, token) = client::parse_target(&relay_code(&host)).unwrap();
    let endpoints = crate::connection::build_endpoints(&address).unwrap();
    assert_eq!(endpoints.len(), 1);
    let attempt = ConnectAttempt::default();
    let transport = quic::connect_endpoint(&endpoints[0], TIMEOUT, &attempt).unwrap();
    let mut conn = Conn::new(transport).unwrap();
    assert_eq!(conn.kind, TransportKind::Relay);
    session::authenticate_client(&mut conn, "relay codec test", &token, true).unwrap();
    let (mut reader, mut writer) = conn.into_split();
    let mut video = reader.video_receiver().unwrap();
    let initial = video_packet(&mut video, "relay initial", |_| true);
    assert!(initial.begin.is_keyframe());
    assert_compressed(&initial, WIDTH, HEIGHT);

    writer
        .send(&Frame::new(MsgType::VideoCodec, 1, vec![2]))
        .unwrap();
    assert_eq!(codec_reply(&mut reader, 1), [0]);

    // Any raw output, including a keyframe emitted at codec negotiation,
    // must fail before we accept a newer compressed keyframe.
    changed.store(true, Ordering::Release);
    writer
        .send(&Frame::new(MsgType::RequestKeyFrame, 3, Vec::new()))
        .unwrap();
    let mut packed = Vec::new();
    codec::bgra_to_rgb565(&CHANGED_PIXEL, 1, &mut packed);
    video_packet(&mut video, "relay compressed after raw request", |packet| {
        assert_compressed(packet, WIDTH, HEIGHT);
        if !packet.begin.is_keyframe() || packet.begin.frame_id == initial.begin.frame_id {
            return false;
        }
        let unpacked = codec::decompress_any(
            packet.payload(),
            usize::from(WIDTH) * usize::from(HEIGHT) * 2,
        )
        .unwrap();
        unpacked.starts_with(&packed)
    });
    host.stop();
}

#[test]
fn mac_host_negotiates_lossless_on_direct_and_relay_and_rejects_unsupported_hevc() {
    for route in [TransportKind::Direct, TransportKind::Relay] {
        let key = relay::random_secret();
        let relay_node = (route == TransportKind::Relay)
            .then(|| quic::relay::Service::start(0, key.clone()).unwrap());
        let (inputs, _received) = mpsc::channel();
        let changed = Arc::new(AtomicBool::new(false));
        let desktop = TestDesktop {
            dimensions: (WIDTH, HEIGHT),
            inputs,
            changed: Arc::clone(&changed),
        };
        let host = if let Some(node) = &relay_node {
            Host::register_relay(
                format!("127.0.0.1:{}", node.port()),
                Some(key),
                || Ok(desktop),
                || true,
            )
        } else {
            let listener = Listener::bind(("127.0.0.1", 0)).unwrap();
            let desktop = Mutex::new(Some(desktop));
            Host::listen(
                listener,
                move || {
                    desktop
                        .lock()
                        .unwrap()
                        .take()
                        .ok_or("desktop already used".into())
                },
                || true,
            )
        }
        .unwrap();
        let code = if route == TransportKind::Relay {
            relay_code(&host)
        } else {
            host.status().code.unwrap()
        };
        let (address, token) = client::parse_target(&code).unwrap();
        let endpoints = crate::connection::build_endpoints(&address).unwrap();
        assert_eq!(endpoints.len(), 1);
        let attempt = ConnectAttempt::default();
        let transport = quic::connect_endpoint(&endpoints[0], TIMEOUT, &attempt).unwrap();
        let mut conn = Conn::new(transport).unwrap();
        assert_eq!(conn.kind, route);
        session::authenticate_client(&mut conn, "lossless codec test", &token, true).unwrap();
        let (mut reader, mut writer) = conn.into_split();
        let mut video = reader.video_receiver().unwrap();
        assert_compressed(
            &video_packet(&mut video, "lossless negotiation initial", |_| true),
            WIDTH,
            HEIGHT,
        );

        const HEVC_REQUEST: u32 = 37;
        writer
            .send(&Frame::new(MsgType::VideoCodec, HEVC_REQUEST, vec![3]))
            .unwrap();
        assert_eq!(codec_reply(&mut reader, HEVC_REQUEST), [0], "{route:?}");

        writer
            .send(&Frame::new(MsgType::VideoCodec, 38, vec![4]))
            .unwrap();
        let full = video_packet(&mut video, "lossless full", |packet| {
            packet.begin.fmt == codec::FMT_BGRA
        });
        assert!(full.begin.is_keyframe(), "{route:?}");
        assert_eq!(
            (
                full.begin.width,
                full.begin.height,
                full.begin.stride,
                full.begin.comp
            ),
            (WIDTH, HEIGHT, u32::from(WIDTH) * 4, 1),
            "{route:?}"
        );
        let pixels = usize::from(WIDTH) * usize::from(HEIGHT);
        assert!(full.payload().len() < pixels * 4, "{route:?}");
        let mut assembler = rcremote::assembler::FrameAssembler::new();
        let canvas = assembler
            .assemble(&full.begin, &full.tiles, full.payload())
            .unwrap()
            .unwrap();
        assert_eq!(canvas.len(), pixels * 4, "{route:?}");
        assert!(
            canvas.chunks_exact(4).all(|pixel| pixel == ORIGINAL_PIXEL),
            "{route:?}"
        );
        drop(canvas);

        changed.store(true, Ordering::Release);
        let delta = video_packet(&mut video, "lossless update", |packet| {
            !packet.begin.is_keyframe()
        });
        assert_eq!(
            (delta.begin.fmt, delta.begin.comp),
            (codec::FMT_BGRA, 0),
            "{route:?}"
        );
        assert_eq!(delta.tiles.len(), 1, "{route:?}");
        let tile = &delta.tiles[0];
        assert_eq!((tile.x, tile.y, tile.w, tile.h), (0, 0, 1, 1), "{route:?}");
        assert_eq!(delta.payload().len(), 4, "{route:?}");
        let canvas = assembler
            .assemble(&delta.begin, &delta.tiles, delta.payload())
            .unwrap()
            .unwrap();
        assert_eq!(&canvas[..4], &CHANGED_PIXEL, "{route:?}");
        assert!(
            canvas[4..]
                .chunks_exact(4)
                .all(|pixel| pixel == ORIGINAL_PIXEL),
            "{route:?}"
        );
        host.stop();
    }
}

#[test]
fn mac_host_sends_raw_4k_frames_and_updates_over_existing_quic() {
    let listener = Listener::bind(("127.0.0.1", 0)).unwrap();
    let (inputs, _received) = mpsc::channel();
    let changed = Arc::new(AtomicBool::new(false));
    let desktop = Mutex::new(Some(TestDesktop {
        dimensions: (3840, 2160),
        inputs,
        changed: Arc::clone(&changed),
    }));
    let host = Host::listen(
        listener,
        move || {
            desktop
                .lock()
                .unwrap()
                .take()
                .ok_or("desktop was already used".into())
        },
        || true,
    )
    .unwrap();
    let (address, token) = client::parse_target(&host.status().code.unwrap()).unwrap();
    let attempt = ConnectAttempt::default();
    let transport = QuicTransport::connect(&address, TIMEOUT, &attempt).unwrap();
    let mut conn = Conn::new(Box::new(transport)).unwrap();
    session::authenticate_client(&mut conn, "raw 4K test", &token, true).unwrap();
    let info = conn.recv_timeout(TIMEOUT).unwrap().unwrap();
    assert_eq!(info.msg_type, MsgType::ScreenInfo as u16);
    let mut screen = Reader::new(&info.payload);
    assert_eq!(
        (
            screen.u16().unwrap(),
            screen.u16().unwrap(),
            screen.u8().unwrap()
        ),
        (3840, 2160, codec::FMT_RGB565)
    );
    let mut quality = Writer::new();
    quality.u32(75).u32(120);
    conn.send(&Frame::new(MsgType::SetQuality, 0, quality.finish()))
        .unwrap();
    assert_eq!(conn.kind, TransportKind::Direct);
    let (mut reader, mut writer) = conn.into_split();
    let mut video = reader.video_receiver().unwrap();
    let initial = video_packet(&mut video, "raw 4K initial compressed", |_| true);
    assert!(initial.begin.is_keyframe());
    assert_compressed(&initial, 3840, 2160);
    assert!(initial.payload().len() < 3840 * 2160 * 2);
    drop(initial);

    // Consume the direct route's capability announcement before testing the reply.
    let caps = [codec_reply(&mut reader, 0), codec_reply(&mut reader, 0)];
    assert!(caps.contains(&vec![2]) && caps.contains(&vec![4]));

    // Synthetic capture has no VideoToolbox encoder.
    writer
        .send(&Frame::new(MsgType::VideoCodec, 1, vec![1]))
        .unwrap();
    assert_eq!(codec_reply(&mut reader, 1), [0]);

    writer
        .send(&Frame::new(MsgType::VideoCodec, 2, vec![2]))
        .unwrap();
    let full = video_packet(&mut video, "raw 4K full BGRA", |packet| {
        packet.begin.fmt == codec::FMT_BGRA
    });
    assert!(full.begin.is_keyframe());
    assert_eq!(
        (full.begin.width, full.begin.height, full.begin.stride),
        (3840, 2160, 3840 * 4)
    );
    assert_eq!((full.begin.fmt, full.begin.comp), (codec::FMT_BGRA, 0));
    assert_eq!(full.payload().len(), 3840 * 2160 * 4);
    assert!(full
        .payload()
        .chunks_exact(4)
        .all(|pixel| pixel == ORIGINAL_PIXEL));
    drop(full);

    changed.store(true, Ordering::Release);
    let update = video_packet(&mut video, "raw 4K BGRA update", |packet| {
        packet.begin.fmt == codec::FMT_BGRA
    });
    assert_eq!(
        (update.begin.mode, update.begin.comp),
        (codec::FrameMode::Tiles as u8, 0)
    );
    assert_eq!(update.tiles.len(), 1);
    let tile = &update.tiles[0];
    assert_eq!((tile.x, tile.y, tile.w, tile.h), (0, 0, 64, 64));
    assert_eq!(update.payload().len(), 64 * 64 * 4);
    assert_eq!(&update.payload()[..4], &CHANGED_PIXEL);
    assert!(update.payload()[4..]
        .chunks_exact(4)
        .all(|pixel| pixel == ORIGINAL_PIXEL));
    host.stop();
}

#[test]
#[ignore = "requires an unlocked desktop and a process granted Screen Recording and Accessibility"]
fn direct_capture_wake_preserves_the_pending_frame() {
    let mut capture = native::Capture::start(CaptureSize::Compact).unwrap();
    let wake = capture.enable_capture_wake(true).unwrap();
    let deadline = Instant::now() + TIMEOUT;
    loop {
        assert!(Instant::now() < deadline, "no native frame to refresh");
        if matches!(capture.read_surface(CAPTURE_IDLE_WAIT).unwrap(), CaptureRead::Frame(_)) {
            break;
        }
    }
    capture.refresh();
    wake.notify();
    assert!(matches!(capture.read_surface(CAPTURE_IDLE_WAIT).unwrap(), CaptureRead::Interrupted));
    assert!(matches!(capture.read_surface(CAPTURE_IDLE_WAIT).unwrap(), CaptureRead::Frame(_)));
}

fn wait_for_cursor(visible: bool) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while native::local_cursor_visible() != visible {
        assert!(Instant::now() < deadline, "local cursor visibility did not become {visible}");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
#[ignore = "requires an unlocked desktop and a process granted Screen Recording and Accessibility"]
fn local_cursor_restores_after_last_control_lease() {
    wait_for_cursor(true);
    let first = native::Capture::start(CaptureSize::Compact).unwrap();
    let second = native::Capture::start(CaptureSize::Compact).unwrap();
    first.set_control_cursor_hidden(true);
    wait_for_cursor(false);
    second.set_control_cursor_hidden(true);
    drop(first);
    thread::sleep(Duration::from_millis(150));
    assert!(!native::local_cursor_visible(), "cursor restored while a second control lease was active");
    drop(second);
    wait_for_cursor(true);
}

#[test]
#[ignore = "requires an unlocked desktop and a process granted Screen Recording and Accessibility"]
fn mac_host_streams_real_primary_display() {
    use crate::client::VideoMode;
    use rcremote::rate::adaptive::Profile;

    wait_for_cursor(true);
    let listener = Listener::bind(("127.0.0.1", 0)).unwrap();
    let host = Host::listen(
        listener,
        || native::Capture::start(super::CaptureSize::Compact),
        native_authorized,
    )
    .unwrap();
    let (address, token) = client::parse_target(&host.status().code.unwrap()).unwrap();
    let (tx, events) = mpsc::channel();
    let controller = client::start(address, token, true, tx);
    event(&events, |event| {
        matches!(event, NetEvent::ScreenInfo { w, h, monitor: 0, monitors: 1 }
        if (2..=3840).contains(&w) && (2..=3840).contains(&h))
    });
    wait_for_cursor(false);
    event(&events, |event| {
        matches!(event, NetEvent::Frame(frame)
        if frame.lock().unwrap().take().is_some_and(|frame| {
            frame.data.len() == frame.stride * frame.height as usize
                && frame.data.chunks_exact(4).any(|pixel| pixel[3] != 0)
        }))
    });
    for (mode, label, fps, cap, available) in [
        (VideoMode::Hevc, "hevc", 45, 40_000, vt::supports_hevc() && client::hardware_test_available(true)),
        (VideoMode::H264, "h264", 30, 12_000, vt::supports_h264() && client::hardware_test_available(false)),
        (VideoMode::Lossless, "lossless", 30, 20_000, true),
    ] {
        if !available {
            continue;
        }
        if !controller.supports_mode(mode) {
            event(&events, |_| controller.supports_mode(mode));
        }
        controller.set_quality(80, fps, cap, true, false, Profile::Balanced);
        controller.set_video_mode(mode);
        event(&events, |event| {
            matches!(event, NetEvent::Frame(frame)
            if frame.lock().unwrap().take().is_some_and(|frame| {
                frame.codec_label == label && frame.data.len() == frame.stride * frame.height as usize
            }))
        });
        eprintln!("ScreenCaptureKit {label} roundtrip: passed");
    }
    host.stop();
    wait_for_cursor(true);
}

#[test]
fn mac_host_changes_display_mode_without_reconnecting() {
    const INITIAL: Resolution = Resolution(WIDTH, HEIGHT);
    const RESIZED: Resolution = Resolution(128, 96);
    const UNSUPPORTED: Resolution = Resolution(144, 112);

    struct ResizableDesktop {
        mode: Resolution,
        inputs: Sender<Input>,
        mark_frame: Arc<AtomicBool>,
    }

    impl Desktop for ResizableDesktop {
        type Input = Sender<Input>;

        fn dimensions(&self) -> (u16, u16) {
            (self.mode.0, self.mode.1)
        }

        fn modes(&self) -> Vec<Resolution> {
            vec![INITIAL, RESIZED]
        }

        fn resize(&mut self, mode: Resolution) -> Result<(), String> {
            if !self.modes().contains(&mode) {
                return Err("unsupported synthetic display mode".into());
            }
            self.mode = mode;
            Ok(())
        }

        fn input(&self) -> Self::Input {
            self.inputs.clone()
        }

        fn read(&mut self, pixels: &mut [u8]) -> Result<CaptureRead<()>, String> {
            thread::sleep(Duration::from_millis(15));
            assert_eq!(
                pixels.len(),
                usize::from(self.mode.0) * usize::from(self.mode.1) * 4
            );
            let color = if self.mark_frame.load(Ordering::Acquire) {
                [0, 255, 0, 255]
            } else if self.mode == INITIAL {
                [0, 0, 255, 255]
            } else {
                [255, 0, 0, 255]
            };
            for pixel in pixels.chunks_exact_mut(4) {
                pixel.copy_from_slice(&color);
            }
            Ok(CaptureRead::Frame(()))
        }
    }

    let listener = Listener::bind(("127.0.0.1", 0)).unwrap();
    let (inputs, received) = mpsc::channel();
    let marker = Arc::new(AtomicBool::new(false));
    let marker_for_host = Arc::clone(&marker);
    let host = Host::listen(
        listener,
        move || {
            Ok(ResizableDesktop {
                mode: INITIAL,
                inputs: inputs.clone(),
                mark_frame: Arc::clone(&marker_for_host),
            })
        },
        || true,
    )
    .unwrap();
    let (address, token) = client::parse_target(&host.status().code.unwrap()).unwrap();
    let (tx, events) = mpsc::channel();
    let controller = client::start(address, token, true, tx);
    event(&events, |event| {
        matches!(event, NetEvent::Connected(TransportKind::Direct, _))
    });

    let first_frame = |mode: Resolution, color: [u8; 4]| {
        let mut screen_seen = false;
        let mut modes_seen = false;
        let mut picture = None;
        event(&events, |event| {
            match event {
                NetEvent::ScreenInfo {
                    w,
                    h,
                    monitor: 0,
                    monitors: 1,
                } => {
                    screen_seen |= (w, h) == (u32::from(mode.0), u32::from(mode.1));
                }
                NetEvent::DisplayModes(modes) if modes.monitor == 0 => {
                    assert!(modes.modes.contains(&INITIAL));
                    assert!(modes.modes.contains(&RESIZED));
                    assert!(!modes.modes.contains(&UNSUPPORTED));
                    modes_seen = true;
                }
                NetEvent::Frame(slot) if picture.is_none() => {
                    if let Some(frame) = slot.lock().unwrap().take() {
                        if (frame.width, frame.height) == (u32::from(mode.0), u32::from(mode.1)) {
                            assert_eq!(frame.monitor, 0);
                            assert!(
                                frame.tiles.is_empty(),
                                "a new display epoch must start with a full frame"
                            );
                            assert_eq!(frame.data.len(), frame.stride * frame.height as usize);
                            assert_eq!(&frame.data[..4], &color);
                            picture = Some(frame);
                        }
                    }
                }
                _ => {}
            }
            screen_seen && modes_seen && picture.is_some()
        });
        picture.unwrap()
    };

    let initial = first_frame(INITIAL, [0, 0, 255, 255]);
    controller.set_display_mode(0, RESIZED);
    let resized = first_frame(RESIZED, [255, 0, 0, 255]);
    assert_eq!(resized.session, initial.session);
    assert_ne!(resized.epoch, initial.epoch);

    controller.set_display_mode(0, UNSUPPORTED);
    controller.send_mouse_move(3, 4);
    assert_eq!(received.recv_timeout(TIMEOUT).unwrap(), Input::Move(3, 4));
    marker.store(true, Ordering::Release);
    controller.request_keyframe();
    event(&events, |event| match event {
        NetEvent::ScreenInfo { w, h, .. } => {
            panic!("recovering a keyframe must not republish the viewport ({w}x{h})");
        }
        NetEvent::Frame(slot) => slot.lock().unwrap().take().is_some_and(|frame| {
            assert_eq!(
                (frame.width, frame.height),
                (u32::from(RESIZED.0), u32::from(RESIZED.1))
            );
            frame.epoch == resized.epoch && frame.data[..4] == [0, 255, 0, 255]
        }),
        _ => false,
    });
    host.stop();
}

#[test]
fn mac_host_rejects_malformed_input_payloads() {
    assert!(matches!(
        decode_input(MsgType::MouseMove, Reader::new(&[0; 7])),
        Err(_)
    ));
    assert_eq!(
        decode_input(MsgType::MouseButton, Reader::new(&[5, 1])).unwrap(),
        None
    );
    assert_eq!(
        decode_input(MsgType::KeyEvent, Reader::new(&[0, 65, 0, 2])).unwrap(),
        None
    );
    assert_eq!(
        decode_input(MsgType::KeyEvent, Reader::new(&[1, 2, 0, 0, 0, 0, 0xd8])).unwrap(),
        None
    );
    assert_eq!(
        decode_input(MsgType::MouseWheel, Reader::new(&[120, 0])).unwrap(),
        Some(Input::Wheel(120, false))
    );
}

// Exercises the real negotiation, hardware codecs and QUIC without requiring
// Screen Recording or Accessibility. VMs may have no VideoToolbox hardware.
#[test]
fn videotoolbox_round_trip_if_available() {
    use crate::client::VideoMode;
    use std::ffi::c_void;
    extern "C" {
        fn CVPixelBufferCreate(
            allocator: *const c_void,
            w: usize,
            h: usize,
            fmt: u32,
            attrs: *const c_void,
            buffer: *mut *mut c_void,
        ) -> i32;
        fn CVPixelBufferLockBaseAddress(buffer: *mut c_void, flags: u64) -> i32;
        fn CVPixelBufferGetBaseAddress(buffer: *mut c_void) -> *mut u8;
        fn CVPixelBufferGetBytesPerRow(buffer: *mut c_void) -> usize;
        fn CVPixelBufferUnlockBaseAddress(buffer: *mut c_void, flags: u64) -> i32;
    }
    struct Bars;
    impl Desktop for Bars {
        type Input = Sender<Input>;
        fn dimensions(&self) -> (u16, u16) {
            (320, 240)
        }
        fn supports_vt(&self) -> bool {
            true
        }
        fn input(&self) -> Self::Input {
            mpsc::channel().0
        }
        fn read(&mut self, pixels: &mut [u8]) -> Result<CaptureRead<()>, String> {
            thread::sleep(Duration::from_millis(16));
            pixels.fill(127);
            Ok(CaptureRead::Frame(()))
        }
        fn read_surface(&mut self, _: Duration) -> Result<CaptureRead<Surface>, String> {
            thread::sleep(Duration::from_millis(16));
            unsafe {
                let mut ptr = std::ptr::null_mut();
                assert_eq!(
                    CVPixelBufferCreate(
                        std::ptr::null(),
                        320,
                        240,
                        u32::from_be_bytes(*b"BGRA"),
                        std::ptr::null(),
                        &mut ptr
                    ),
                    0
                );
                let surface = Surface(ptr, 0);
                assert_eq!(CVPixelBufferLockBaseAddress(ptr, 0), 0);
                let base = CVPixelBufferGetBaseAddress(ptr);
                let stride = CVPixelBufferGetBytesPerRow(ptr);
                assert!(!base.is_null() && stride >= 1280);
                for row in 0..240 {
                    let line = std::slice::from_raw_parts_mut(base.add(row * stride), 1280);
                    for (x, pixel) in line.chunks_exact_mut(4).enumerate() {
                        pixel.copy_from_slice(if x < 160 {
                            &[0, 0, 255, 255]
                        } else {
                            &[255, 0, 0, 255]
                        });
                    }
                }
                assert_eq!(CVPixelBufferUnlockBaseAddress(ptr, 0), 0);
                Ok(CaptureRead::Frame(surface))
            }
        }
    }
    for (mode, label) in [(VideoMode::H264, "h264"), (VideoMode::Hevc, "hevc")] {
        let hevc = mode == VideoMode::Hevc;
        let available = client::hardware_test_available(hevc);
        if !available || vt::Encoder::new((320, 240), hevc, CaptureFormat::Bgra, 0).is_err() {
            eprintln!("VT {label} roundtrip: hardware unavailable");
            assert!(std::env::var_os("RCR_REQUIRE_VT").is_none());
            continue;
        }
        let listener = Listener::bind(("127.0.0.1", 0)).unwrap();
        let host = Host::listen(listener, || Ok(Bars), || true).unwrap();
        let (address, token) = client::parse_target(&host.status().code.unwrap()).unwrap();
        let (tx, rx) = mpsc::channel();
        let controller = client::start(address, token, true, tx);
        event(&rx, |_| controller.supports_mode(mode));
        controller.set_video_mode(mode);
        event(&rx, |ev| match ev {
            NetEvent::HardwareVideoFallback => panic!("{label} unexpectedly fell back"),
            NetEvent::Frame(slot) => slot.lock().unwrap().take().is_some_and(|frame| {
                if frame.codec_label != label {
                    return false;
                }
                assert_eq!(frame.data.len(), 320 * 240 * 4);
                for (x, channel) in [(80, 2), (240, 0)] {
                    let offset = 120 * frame.stride + x * 4;
                    assert!(
                        frame.data[offset + channel] > 190 && frame.data[offset + 2 - channel] < 60
                    );
                }
                true
            }),
            _ => false,
        });
        eprintln!("VT {label} roundtrip: hardware passed");
        host.stop();
    }
}
