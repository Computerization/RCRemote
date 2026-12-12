//! Run with cargo test --offline -p rcremote --features quic --test relay_cadence -- --nocapture
#![cfg(feature = "quic")]

use rcremote::codec::{self, FrameBegin, FrameMode};
use rcremote::net::{Conn, ConnReader, ConnWriter};
use rcremote::quic::{relay, video};
use rcremote::session::{authenticate_client, authenticate_host};
use rcremote::transport::ConnectAttempt;
use std::sync::{mpsc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(5);
const TICK: Duration = Duration::from_nanos(1_000_000_000 / 60);
const FRAMES: u32 = 90;
const SIDE: u16 = 128;
const FRAME_BYTES: usize = SIDE as usize * SIDE as usize * 4;

struct Line {
    tx: video::Sender,
    rx: video::Receiver,
    _host_control: (ConnReader, ConnWriter),
    _client_control: (ConnReader, ConnWriter),
    relay: relay::Service,
}

impl Line {
    fn connect() -> Self {
        let secret = rcremote::relay::random_secret();
        let node = relay::Service::loopback(secret.clone()).unwrap();
        let address = format!("127.0.0.1:{}", node.port());
        let (room, registration) = rcremote::relay::reserve_room(&secret, 100_000);
        let (ready, registered) = mpsc::channel();
        let (host_address, host_room) = (address.clone(), room.clone());
        let host = thread::spawn(move || {
            let transport = relay::connect(
                &host_address,
                &host_room,
                Some(&registration),
                true,
                &ConnectAttempt::default(),
                WAIT,
                |_| ready.send(()).unwrap(),
            )
            .unwrap();
            let mut conn = Conn::new(Box::new(transport)).unwrap();
            authenticate_host(&mut conn, &Mutex::new("loopback-token".into()), true).unwrap();
            conn
        });
        registered.recv_timeout(WAIT).unwrap();
        let transport = relay::connect(
            &address,
            &room,
            None,
            false,
            &ConnectAttempt::default(),
            WAIT,
            |_| unreachable!(),
        )
        .unwrap();
        let mut client = Conn::new(Box::new(transport)).unwrap();
        authenticate_client(&mut client, "loopback cadence test", "loopback-token", true).unwrap();
        let host_control = host.join().unwrap().into_split();
        let client_control = client.into_split();
        // Keep the transport owners alive for their endpoint and relay leases.
        let tx = host_control.1.video_sender().unwrap();
        let mut rx = client_control.0.video_receiver().unwrap();
        rx.tune_stream_credit(60);
        Self {
            tx,
            rx,
            _host_control: host_control,
            _client_control: client_control,
            relay: node,
        }
    }

    fn send(&self, epoch: u32, id: u32) {
        // Independent synthetic BGRA frames, with an in-band route/frame marker.
        let mut payload = vec![0x42; FRAME_BYTES];
        payload[..4].copy_from_slice(&epoch.to_le_bytes());
        payload[4..8].copy_from_slice(&id.to_le_bytes());
        let begin = FrameBegin {
            frame_id: id,
            width: SIDE,
            height: SIDE,
            stride: u32::from(SIDE) * 4,
            fmt: codec::FMT_BGRA,
            chunks: 0,
            comp: 0,
            crc: rcremote::util::crc32(&payload),
            monitor: 0,
            ts_ms: 0,
            mode: FrameMode::Full as u8,
            tile: codec::TILE as u16,
            tile_count: 0,
        };
        let report = self
            .tx
            .send_owned(epoch, &begin, &[], payload, WAIT, false)
            .unwrap();
        assert!(report.delivered, "relay {epoch} could not queue frame {id}");
    }

    fn receive(&mut self, epoch: u32, id: u32) -> Instant {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(packet) = self.rx.try_recv() {
                let payload = packet.payload();
                assert_eq!((packet.epoch, packet.begin.frame_id), (epoch, id));
                assert_eq!(payload.len(), FRAME_BYTES);
                assert_eq!(payload[..4], epoch.to_le_bytes());
                assert_eq!(payload[4..8], id.to_le_bytes());
                assert_eq!(rcremote::util::crc32(payload), packet.begin.crc);
                return packet.assembled_at;
            }
            assert!(
                Instant::now() < deadline,
                "relay {epoch} timed out on frame {id}"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }
}

fn send_at(line: &Line, epoch: u32, id: u32, due: Instant) {
    thread::sleep(due.saturating_duration_since(Instant::now()));
    line.send(epoch, id);
}

fn measure(line: &mut Line, epoch: u32, first: u32, start: Instant) -> Vec<Instant> {
    (0..FRAMES)
        .map(|offset| {
            let id = first + offset;
            send_at(line, epoch, id, start + TICK * offset);
            line.receive(epoch, id)
        })
        .collect()
}

fn check_metrics(label: &str, arrivals: &[Instant]) {
    let mut intervals: Vec<_> = arrivals.windows(2).map(|p| p[1] - p[0]).collect();
    let elapsed = (arrivals[arrivals.len() - 1] - arrivals[0]).as_secs_f64();
    let fps = intervals.len() as f64 / elapsed;
    let mbps = FRAME_BYTES as f64 * 8.0 * fps / 1_000_000.0;
    intervals.sort_unstable();
    let p50_ms = intervals[intervals.len() / 2].as_secs_f64() * 1000.0;
    let p95_ms = intervals[(intervals.len() * 95).div_ceil(100) - 1].as_secs_f64() * 1000.0;
    let max_ms = intervals[intervals.len() - 1].as_secs_f64() * 1000.0;
    eprintln!(
        "{label}: {fps:.2} fps, {mbps:.2} Mbit/s payload, receive gaps p50/p95/max \
         {p50_ms:.2}/{p95_ms:.2}/{max_ms:.2} ms"
    );
    assert!((50.0..=70.0).contains(&fps), "{label}: {fps:.2} fps");
    assert!((26.0..=37.0).contains(&mbps), "{label}: {mbps:.2} Mbit/s");
    assert!(
        (8.0..=27.0).contains(&p50_ms),
        "{label}: p50 gap {p50_ms:.2} ms"
    );
    // Allow scheduler stalls in debug builds while bounding sustained jitter.
    assert!(
        p95_ms <= 85.0 && max_ms <= 200.0,
        "{label}: p95/max gaps {p95_ms:.2}/{max_ms:.2} ms exceed budget"
    );
}

#[test]
fn loopback_switch_between_two_quic_relays_at_60_fps() {
    let mut old = Line::connect();
    let mut candidate = Line::connect();
    assert_ne!(old.relay.port(), candidate.relay.port());

    for id in 1..=8 {
        old.send(1, id);
        candidate.send(2, id);
        old.receive(1, id);
        candidate.receive(2, id);
    }

    let start = Instant::now();
    let before = measure(&mut old, 1, 9, start);
    // Keep an old-path frame queued during promotion. Only the validated
    // candidate receiver supplies the rest of the measured playback.
    let switch_at = start + TICK * FRAMES;
    send_at(&old, 1, 9 + FRAMES, switch_at);
    let after = measure(&mut candidate, 2, 9, switch_at);
    old.receive(1, 9 + FRAMES);
    let gap = after[0] - before[before.len() - 1];
    eprintln!("switch receive gap: {:.2} ms", gap.as_secs_f64() * 1000.0);
    assert!(gap <= Duration::from_millis(150), "switch gap {gap:?}");
    check_metrics("first relay", &before);
    check_metrics("second relay", &after);
}
