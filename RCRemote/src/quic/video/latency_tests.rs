use super::*;
use crate::assembler::FrameAssembler;
use crate::codec::{self, FrameMode};
use crate::crypto::{self, CipherTx};
use crate::net::Conn;
use crate::proto::{Frame, MsgType};
use crate::quic::{Listener, QuicTransport};
use crate::transport::{ConnectAttempt, Transport, TransportKind};

const TIMEOUT: Duration = Duration::from_secs(5);
const EPOCH: u32 = 1;
const WIDTH: u16 = 65;
const HEIGHT: u16 = 64;
const STRIDE: usize = WIDTH as usize * 4;
const FRAME_BYTES: usize = STRIDE * HEIGHT as usize;

fn loopback() -> (QuicTransport, QuicTransport) {
    let listener = Listener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let host = std::thread::spawn(move || {
        listener
            .accept(TIMEOUT)
            .unwrap()
            .establish(TransportKind::Direct)
            .unwrap()
            .0
    });
    let client = QuicTransport::connect(&address, TIMEOUT, &ConnectAttempt::default()).unwrap();
    (host.join().unwrap(), client)
}

fn frame_begin(frame_id: u32, payload: &[u8], tile_count: u16) -> FrameBegin {
    FrameBegin {
        frame_id,
        width: WIDTH,
        height: HEIGHT,
        stride: STRIDE as u32,
        fmt: codec::FMT_BGRA,
        chunks: 0,
        comp: 0,
        crc: crate::util::crc32(payload),
        monitor: 0,
        ts_ms: 0,
        mode: if tile_count == 0 {
            FrameMode::Full as u8
        } else {
            FrameMode::Tiles as u8
        },
        tile: codec::TILE as u16,
        tile_count,
    }
}

fn send_frame(video: &Sender, id: u32, tiles: &[TileDesc], payload: &[u8]) {
    let begin = frame_begin(id, payload, tiles.len() as u16);
    assert!(
        video
            .send(EPOCH, &begin, tiles, payload, TIMEOUT, true)
            .unwrap()
            .delivered
    );
}

#[test]
fn exhausted_stream_credit_returns_the_unsent_frame_to_capture() {
    let (host, _client) = loopback();
    let connection = host.quic_connection().unwrap();
    let video = Sender::new(connection);
    // Keep every stream open without creating a video reader on the peer.
    let streams = (0..VIDEO_STREAMS).map(|_| {
        block(bounded(connection.open_uni(), TIMEOUT)).unwrap()
    }).collect::<Vec<_>>();
    let payload = vec![0x42; FRAME_BYTES];
    let allocation = payload.as_ptr();
    let capacity = payload.capacity();
    let begin = frame_begin(1, &payload, 0);
    let started = Instant::now();
    let OfferReport::StreamBusy(returned) = video.offer_owned(EPOCH, &begin, &[], payload, TIMEOUT, false).unwrap() else {
        panic!("no video stream credit remains");
    };
    assert!(started.elapsed() < Duration::from_millis(180));
    assert_eq!(returned.as_ptr(), allocation);
    assert_eq!(returned.capacity(), capacity);
    assert_eq!(returned, [0x42; FRAME_BYTES]);
    assert_eq!(streams.len(), VIDEO_STREAMS as usize);
}

#[test]
fn a_spent_budget_rejects_a_frame_even_with_stream_credit() {
    let (host, client) = loopback();
    let video = Sender::new(host.quic_connection().unwrap());
    let mut reader = Receiver::new(client.quic_connection().unwrap());
    let payload = vec![0x42; FRAME_BYTES];
    let begin = frame_begin(1, &payload, 0);

    let report = video
        .send(EPOCH, &begin, &[], &payload, Duration::ZERO, false)
        .unwrap();
    assert!(!report.delivered);
    let OfferReport::Sent(report) = video
        .offer_owned(EPOCH, &begin, &[], payload, Duration::ZERO, false)
        .unwrap()
    else {
        panic!("video stream credit is available");
    };
    assert!(!report.delivered);

    send_frame(&video, 2, &[], &[0x33; FRAME_BYTES]);
    assert_eq!(recv_packet(&mut reader).begin.frame_id, 2);
}

#[test]
fn confirmation_expires_on_first_poll_if_its_budget_has_elapsed() {
    let (host, _client) = loopback();
    let connection = host.quic_connection().unwrap();
    let stream = block(bounded(connection.open_uni(), TIMEOUT)).unwrap();

    // An unfinished stream keeps the ACK pending. Simulate a confirmation
    // task first scheduled after the frame's budget, without sleeping.
    block(async {
        let start = Instant::now() - TIMEOUT;
        let mut confirmation = std::pin::pin!(complete(stream, start, TIMEOUT));
        assert_eq!(
            confirmation.as_mut().poll(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(false),
        );
    });
}

pub(super) fn recv_packet(reader: &mut Receiver) -> Packet {
    block(async {
        tokio::time::timeout(TIMEOUT, async {
            loop {
                if let Some(packet) = reader.try_recv() {
                    break packet;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
    })
    .unwrap()
}

fn apply(assembler: &mut FrameAssembler, packet: &Packet) -> bool {
    assert_eq!(packet.epoch, EPOCH);
    assert!(codec::verify_frame(packet.payload(), packet.begin.crc));
    assembler
        .assemble(&packet.begin, &packet.tiles, packet.payload())
        .unwrap()
        .is_some()
}

#[test]
fn paced_delta_expires_and_a_full_frame_restores_the_chain() {
    let (host, mut client) = loopback();
    client.set_read_timeout(Some(TIMEOUT)).unwrap();
    let connection = host.quic_connection().unwrap();
    let video = Sender::new(connection);
    let mut reader = Receiver::new(client.quic_connection().unwrap());
    send_frame(&video, 0, &[], &[0; FRAME_BYTES]);
    let baseline = recv_packet(&mut reader);

    const CHUNK: usize = 4096;
    let large = [0x11; 64 * HEIGHT as usize * 4];
    let small = [0x22; HEIGHT as usize * 4];
    let left = TileDesc {
        x: 0,
        y: 0,
        w: 64,
        h: HEIGHT,
        off: 0,
        len: large.len() as u32,
    };
    let right = TileDesc {
        x: 64,
        y: 0,
        w: 1,
        h: HEIGHT,
        off: 0,
        len: small.len() as u32,
    };
    let begin = frame_begin(1, &large, 1);
    let mut paced = block(bounded(connection.open_uni(), TIMEOUT)).unwrap();
    block(bounded(
        async {
            paced.write_all(&EPOCH.to_le_bytes()).await?;
            paced.write_all(&begin.encode()).await?;
            paced.write_all(&left.encode()).await?;
            paced.write_all(&large[..CHUNK]).await
        },
        TIMEOUT,
    ))
    .unwrap();

    // Complete the successor while the predecessor's tail is held. The timer
    // must declare the gap on its own, even when the consumer is idle.
    send_frame(&video, 2, std::slice::from_ref(&right), &small);
    let started = Instant::now();
    let wake = reader.with_control_wake(|| client.read(&mut [0])).unwrap_err();
    assert_eq!(wake.kind(), io::ErrorKind::WouldBlock);
    assert!(started.elapsed() < Duration::from_millis(180));
    assert!(reader.needs_keyframe());
    assert!(reader.try_recv().is_none());
    assert!(reader.take_recovery());
    assert!(!reader.take_recovery());
    block(bounded(paced.write_all(&large[CHUNK..]), TIMEOUT)).unwrap();
    paced.finish().unwrap();
    assert!(block(complete(paced, Instant::now(), TIMEOUT)));
    send_frame(&video, 3, &[], &[0x33; FRAME_BYTES]);
    send_frame(&video, 4, &[right], &small);
    let recovery = recv_packet(&mut reader);
    let successor = recv_packet(&mut reader);
    assert_eq!(recovery.begin.frame_id, 3);
    assert_eq!(successor.begin.frame_id, 4);
    assert!(!reader.needs_keyframe());

    let mut assembler = FrameAssembler::new();
    assert!(apply(&mut assembler, &baseline));
    assert!(apply(&mut assembler, &recovery));
    assert!(apply(&mut assembler, &successor));
    assert_eq!(assembler.last_frame_id, Some(4));
    for row in assembler.canvas().chunks_exact(STRIDE) {
        assert_eq!(&row[..64 * 4], &[0x33; 64 * 4]);
        assert_eq!(&row[64 * 4..], &small[..4]);
    }
}

#[test]
fn full_receive_queue_keeps_stream_credit_and_control_moving() {
    const OPEN_BUDGET: Duration = Duration::from_millis(180);
    let (mut host, mut client) = loopback();
    client.set_read_timeout(Some(TIMEOUT)).unwrap();
    let connection = host.quic_connection().unwrap().clone();
    let video = Sender::new(&connection);
    let mut reader = Receiver::new(client.quic_connection().unwrap());
    let pixels = [0x33; FRAME_BYTES];
    // Leave the decoder idle for more frames than the old mailbox and stream
    // credit combined could hold.
    let sent = 2 + 3 * VIDEO_STREAMS;
    for id in 0..sent {
        let mut stream = block(bounded(connection.open_uni(), OPEN_BUDGET)).unwrap();
        let begin = frame_begin(id, &pixels, 0);
        block(bounded(
            async {
                stream.write_all(&EPOCH.to_le_bytes()).await?;
                stream.write_all(&begin.encode()).await?;
                stream.write_all(&pixels).await
            },
            TIMEOUT,
        ))
        .unwrap();
        stream.finish().unwrap();
        assert!(block(complete(stream, Instant::now(), TIMEOUT)));
    }

    host.write_all(b"ping").unwrap();
    let mut ping = [0; 4];
    let mut read = 0;
    while read < ping.len() {
        let count = client.read(&mut ping[read..]).unwrap();
        assert!(count > 0);
        read += count;
    }
    assert_eq!(&ping, b"ping");
    let first = recv_packet(&mut reader);
    assert!(first.begin.frame_id > 0);
    assert!(apply(&mut FrameAssembler::new(), &first));
    send_frame(&video, sent, &[], &pixels);
    let mut last = first.begin.frame_id;
    while last != sent {
        let packet = recv_packet(&mut reader);
        assert!(apply(&mut FrameAssembler::new(), &packet));
        assert!(packet.begin.frame_id > last);
        last = packet.begin.frame_id;
    }
}

fn await_ready(reader: &Receiver) {
    block(async { tokio::time::timeout(TIMEOUT, reader.state.packet_or_recovery_ready()).await }).unwrap();
}

#[test]
fn ready_video_wakes_idle_control_until_the_queue_is_drained() {
    let (host, mut client) = loopback();
    client
        .set_read_timeout(Some(Duration::from_millis(150)))
        .unwrap();
    let sender = Sender::new(host.quic_connection().unwrap());
    let mut reader = Receiver::new(client.quic_connection().unwrap());
    send_frame(&sender, 1, &[], &[0x33; FRAME_BYTES]);
    await_ready(&reader);
    let tile = TileDesc {
        x: 64,
        y: 0,
        w: 1,
        h: HEIGHT,
        off: 0,
        len: (HEIGHT as u32 * 4),
    };
    send_frame(&sender, 2, &[tile], &[0x42; HEIGHT as usize * 4]);

    for id in [1, 2] {
        let error = reader
            .with_control_wake(|| client.read(&mut [0]))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(reader.try_recv().unwrap().begin.frame_id, id);
    }
    let error = reader
        .with_control_wake(|| client.read(&mut [0]))
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
}

fn control_wire(tx: &mut CipherTx, frame: &Frame) -> Vec<u8> {
    let mut plain = Vec::new();
    frame.encode(&mut plain);
    let bytes = tx.seal(&plain, b"RCR");
    let mut wire = (bytes.len() as u32).to_le_bytes().to_vec();
    wire.extend_from_slice(&bytes);
    wire
}

#[test]
fn video_wake_preserves_fragmented_encrypted_control_order_and_eof() {
    let (mut host, client) = loopback();
    let mut client = Conn::new(Box::new(client)).unwrap();
    let salt = [17; 16];
    let (client_rx, client_tx) = crypto::make_pair("loopback fixture", &salt, false);
    client.set_cipher_pair(client_rx, client_tx);
    let (_, mut host_tx) = crypto::make_pair("loopback fixture", &salt, true);
    let sender = Sender::new(host.quic_connection().unwrap());
    let (mut client, _writer) = client.into_split();
    let mut video = client.video_receiver().unwrap();

    let first = Frame::new(MsgType::Ping, 100, vec![1; 96 * 1024]);
    let second = Frame::new(MsgType::Ping, 101, vec![2; 32]);
    let first_wire = control_wire(&mut host_tx, &first);
    let second_wire = control_wire(&mut host_tx, &second);
    // Split inside the length prefix and then inside the ciphertext.
    for (id, fragment) in [(1, &first_wire[..2]), (2, &first_wire[2..16_384])] {
        host.write_all(fragment).unwrap();
        send_frame(&sender, id, &[], &[0x33; FRAME_BYTES]);
        await_ready(&video);
        assert!(video.with_control_wake(|| client.recv()).unwrap().is_none());
        assert_eq!(video.try_recv().unwrap().begin.frame_id, id);
    }
    host.write_all(&first_wire[16_384..]).unwrap();
    host.write_all(&second_wire).unwrap();
    host.finish_write();
    send_frame(&sender, 3, &[], &[0x33; FRAME_BYTES]);
    await_ready(&video);
    for expected in [first, second] {
        let frame = video.with_control_wake(|| client.recv()).unwrap().unwrap();
        assert_eq!(frame.seq, expected.seq);
        assert_eq!(frame.msg_type, expected.msg_type);
        assert_eq!(frame.payload, expected.payload);
    }
    assert_eq!(
        video
            .with_control_wake(|| client.recv())
            .unwrap_err()
            .kind(),
        io::ErrorKind::UnexpectedEof,
    );
    assert_eq!(video.try_recv().unwrap().begin.frame_id, 3);
}
