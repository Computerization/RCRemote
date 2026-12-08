use super::*;
use crate::assembler::FrameAssembler;
use crate::codec::{self, FrameMode};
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

fn recv_packet(reader: &mut Receiver) -> Packet {
    block(async { tokio::time::timeout(TIMEOUT, reader.0.recv()).await })
        .unwrap()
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
#[ignore = "characterizes current QUIC receive scheduling on loopback"]
fn paced_delta_can_complete_after_its_successor() {
    let (host, client) = loopback();
    let connection = host.quic_connection().unwrap();
    let video = Sender::new(connection);
    let mut reader = Receiver::new(client.quic_connection().unwrap());
    send_frame(&video, 0, &[], &[0; FRAME_BYTES]);
    let baseline = recv_packet(&mut reader);

    const CHUNK: usize = 4096;
    const PACE: Duration = Duration::from_millis(20);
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

    // Hold the tail until the receiver has handed off the shorter stream.
    send_frame(&video, 2, &[right], &small);
    let successor = recv_packet(&mut reader);
    let overtook_at = Instant::now();
    assert_eq!(successor.begin.frame_id, 2);
    block(bounded(
        async {
            for chunk in large[CHUNK..].chunks(CHUNK) {
                tokio::time::sleep(PACE).await;
                paced.write_all(chunk).await?;
            }
            Ok::<_, quinn::WriteError>(())
        },
        TIMEOUT,
    ))
    .unwrap();
    paced.finish().unwrap();
    let predecessor = recv_packet(&mut reader);
    let reorder_gap = overtook_at.elapsed();
    assert_eq!(predecessor.begin.frame_id, 1);

    let mut assembler = FrameAssembler::new();
    assert!(apply(&mut assembler, &baseline));
    assert!(!apply(&mut assembler, &successor));
    assert!(!apply(&mut assembler, &predecessor));
    assert!(assembler.need_keyframe);

    // Both deltas are usable when replayed in frame order.
    let mut assembler = FrameAssembler::new();
    assert!(apply(&mut assembler, &baseline));
    assert!(apply(&mut assembler, &predecessor));
    assert!(apply(&mut assembler, &successor));
    assert_eq!(assembler.last_frame_id, Some(2));
    for row in assembler.canvas().chunks_exact(STRIDE) {
        assert_eq!(&row[..64 * 4], &large[..64 * 4]);
        assert_eq!(&row[64 * 4..], &small[..4]);
    }
    println!(
        "delta handoff=0,2,1 gap_ms={} applied_in_handoff_order=1/3 applied_in_frame_order=3/3",
        reorder_gap.as_millis()
    );
}

#[test]
#[ignore = "characterizes current QUIC receive backpressure on loopback"]
fn full_receive_queue_stalls_stream_open() {
    const OPEN_BUDGET: Duration = Duration::from_millis(180);
    let (mut host, mut client) = loopback();
    client.set_read_timeout(Some(TIMEOUT)).unwrap();
    let connection = host.quic_connection().unwrap().clone();
    let video = Sender::new(&connection);
    let mut reader = Receiver::new(client.quic_connection().unwrap());
    let pixels = [0x33; FRAME_BYTES];
    for id in 0..2 {
        send_frame(&video, id, &[], &pixels);
        block(async {
            tokio::time::timeout(TIMEOUT, async {
                while reader.0.len() <= id as usize {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .unwrap();
        });
    }
    let full_at = Instant::now();

    // A full mailbox leaves at most VIDEO_STREAMS read tasks and VIDEO_STREAMS
    // further streams in Quinn. Send until there is no stream credit left.
    let mut sent = 2;
    let open_wait = loop {
        assert!(sent <= 2 + 2 * VIDEO_STREAMS);
        let opening = Instant::now();
        let mut stream = match block(bounded(connection.open_uni(), OPEN_BUDGET)) {
            Ok(stream) => stream,
            Err(error) if error.kind() == io::ErrorKind::TimedOut => break opening.elapsed(),
            Err(error) => panic!("open_uni failed: {error}"),
        };
        let begin = frame_begin(sent, &pixels, 0);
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
        assert!(block(complete(stream, TIMEOUT)));
        sent += 1;
    };
    assert!(sent > 2);
    assert_eq!(reader.0.len(), 2);

    let control_at = Instant::now();
    host.write_all(b"ping").unwrap();
    let mut ping = [0; 4];
    let mut read = 0;
    while read < ping.len() {
        let count = client.read(&mut ping[read..]).unwrap();
        assert!(count > 0);
        read += count;
    }
    assert_eq!(&ping, b"ping");
    let control_elapsed = control_at.elapsed();

    let first = reader.try_recv().unwrap();
    let mailbox_age = full_at.elapsed();
    assert_eq!(first.begin.frame_id, 0);
    let mut ids = vec![first.begin.frame_id];
    for _ in 1..sent {
        let packet = recv_packet(&mut reader);
        assert!(apply(&mut FrameAssembler::new(), &packet));
        ids.push(packet.begin.frame_id);
    }
    ids.sort_unstable();
    assert_eq!(ids, (0..sent).collect::<Vec<_>>());
    send_frame(&video, sent, &[], &pixels);
    assert_eq!(recv_packet(&mut reader).begin.frame_id, sent);
    println!("mailbox=2 acknowledged_while_full={} open_wait_ms={} oldest_mailbox_age_at_least_ms={} oldest_read_us={} control_us={} stream_credit_recovered=true", sent - 2, open_wait.as_millis(), mailbox_age.as_millis(), first.assembled_in.as_micros(), control_elapsed.as_micros());
}
