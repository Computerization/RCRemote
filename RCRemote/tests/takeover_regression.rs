use rcremote::assembler::FrameAssembler;
use rcremote::codec::{self, FrameBegin, FrameMode, TileDesc};
use rcremote::filetx::RecvState;
use rcremote::net::Conn;
use rcremote::session::{authenticate_client, authenticate_host};
use rcremote::transport::DirectTransport;
use rcremote::{crypto, util, Frame, MsgType, Reader, Writer};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const TIME: Duration = Duration::from_secs(2);
const OLD: &str = "DEMO-AAAA-1111";
const NEW: &str = "DEMO-BBBB-2222";

fn wrap(stream: TcpStream) -> Conn {
    let addr = stream.peer_addr().unwrap();
    Conn::new(Box::new(
        DirectTransport::from_stream(stream, addr).unwrap(),
    ))
    .unwrap()
}

#[test]
fn same_listener_accepts_new_token_and_rejects_old() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let token = Arc::new(Mutex::new(OLD.to_string()));
    let host_token = token.clone();
    let host = std::thread::spawn(move || {
        for expected in [true, false, true] {
            let (s, _) = listener.accept().unwrap();
            let mut conn = wrap(s);
            let outcome = authenticate_host(&mut conn, &host_token, true);
            assert_eq!(outcome.is_ok(), expected);
            if expected {
                let ping = conn.recv_timeout(TIME).unwrap().unwrap();
                assert_eq!(ping.msg_type, MsgType::Ping as u16);
                conn.send(&Frame::new(MsgType::Pong, ping.seq, ping.payload))
                    .unwrap();
            }
        }
    });
    for (index, secret) in [OLD, OLD, NEW].into_iter().enumerate() {
        if index == 1 {
            *token.lock().unwrap() = NEW.into();
        }
        let mut conn = wrap(TcpStream::connect(addr).unwrap());
        let outcome = authenticate_client(&mut conn, "loopback", secret, true);
        assert_eq!(outcome.is_ok(), index != 1);
        if outcome.is_ok() {
            conn.send(&Frame::new(MsgType::Ping, 7, vec![42])).unwrap();
            let pong = conn.recv_timeout(TIME).unwrap().unwrap();
            assert_eq!(
                (pong.msg_type, pong.seq, pong.payload),
                (MsgType::Pong as u16, 7, vec![42])
            );
        }
    }
    host.join().unwrap();
}

#[test]
fn rotation_during_handshake_rejects_previous_token() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut client = wrap(TcpStream::connect(listener.local_addr().unwrap()).unwrap());
    let (stream, _) = listener.accept().unwrap();
    let token = Arc::new(Mutex::new(OLD.to_string()));
    let host_token = token.clone();
    let host = std::thread::spawn(move || authenticate_host(&mut wrap(stream), &host_token, true));
    let mut hello = Writer::new();
    hello.str("test").str("loopback").u8(1);
    client
        .send(&Frame::new(MsgType::Hello, 0, hello.finish()))
        .unwrap();
    let ack = client.recv_timeout(TIME).unwrap().unwrap();
    let mut r = Reader::new(&ack.payload);
    r.str().unwrap();
    let salt = r.take(16).unwrap().try_into().unwrap();
    let (rx, tx) = crypto::make_pair(OLD, &salt, false);
    client.set_cipher_pair(rx, tx);
    *token.lock().unwrap() = NEW.into();
    let mut auth = Writer::new();
    auth.str(OLD);
    client
        .send(&Frame::new(MsgType::Auth, 0, auth.finish()))
        .unwrap();
    let response = client.recv_timeout(TIME).unwrap().unwrap();
    assert_eq!(response.msg_type, MsgType::AuthResult as u16);
    assert_eq!(Reader::new(&response.payload).u8().unwrap(), 0);
    assert!(host.join().unwrap().is_err());
}

#[test]
fn client_does_not_send_token_on_unencrypted_ack() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut client = wrap(TcpStream::connect(listener.local_addr().unwrap()).unwrap());
    let (stream, _) = listener.accept().unwrap();
    let host = std::thread::spawn(move || {
        let mut conn = wrap(stream);
        assert_eq!(
            conn.recv_timeout(TIME).unwrap().unwrap().msg_type,
            MsgType::Hello as u16
        );
        let mut ack = Writer::new();
        ack.str("test").bytes(&[0; 16]).u8(0);
        conn.send(&Frame::new(MsgType::HelloAck, 0, ack.finish()))
            .unwrap();
        assert!(!matches!(conn.recv_timeout(TIME), Ok(Some(_))));
    });
    assert!(authenticate_client(&mut client, "loopback", OLD, true)
        .unwrap_err()
        .contains("未发送令牌"));
    drop(client);
    host.join().unwrap();
}

struct TestDir(PathBuf);
impl TestDir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("rcremote-test-{}", crypto::gen_token()));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}
impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn file_receive_rejects_overwrite_and_removes_incomplete_transfers() {
    let tmp = TestDir::new();
    let dest = tmp.0.join("example.txt");
    let data = b"a local test file";
    let crc = util::crc32(data);
    let mut w = Writer::new();
    w.str("example.txt").u64(data.len() as u64).u32(crc);
    let offer = w.finish();
    let mut w = Writer::new();
    w.u32(0).bytes(data);
    let chunk = w.finish();
    let mut w = Writer::new();
    w.u64(data.len() as u64).u32(crc);
    let done = w.finish();
    let mut recv = RecvState::new(tmp.0.clone());
    assert!(recv.finish(&done).is_err());
    std::fs::write(&dest, b"existing").unwrap();
    assert!(recv.begin(&offer).is_err());
    assert_eq!(std::fs::read(&dest).unwrap(), b"existing");
    std::fs::remove_file(&dest).unwrap();
    recv.begin(&offer).unwrap();
    assert!(recv.finish(&done).is_err());
    assert!(!dest.exists());
    recv.begin(&offer).unwrap();
    let mut oversized = chunk.clone();
    oversized.push(0);
    assert!(recv.write_chunk(&oversized).is_err());
    recv.cancel();
    assert!(!dest.exists());
    recv.begin(&offer).unwrap();
    recv.write_chunk(&chunk).unwrap();
    let mut wrong_crc = done.clone();
    wrong_crc[8] ^= 1;
    assert!(recv.finish(&wrong_crc).is_err());
    assert!(!dest.exists());
    recv.begin(&offer).unwrap();
    recv.write_chunk(&chunk).unwrap();
    assert!(recv.finish(&done).unwrap().ends_with("example.txt"));
    drop(recv);
    assert_eq!(std::fs::read(&dest).unwrap(), data);
}

#[test]
fn rle_literal_boundary_and_bounded_zlib_roundtrip() {
    // 第一平面由 127 字节字面量、两字节同值以及长重复段组成。
    let low = (0..127)
        .map(|i| (i % 2) as u8)
        .chain([2, 2])
        .chain(std::iter::repeat_n(7, 400));
    let data: Vec<_> = low.flat_map(|l| [l, 0]).collect();
    let compressed = codec::compress_fast(&data);
    assert!(compressed.len() < data.len());
    assert_eq!(
        codec::decompress_any(&compressed, data.len()).unwrap(),
        data
    );
    assert!(codec::decompress_any(&compressed[..compressed.len() - 1], data.len()).is_err());
    let zlib = codec::compress(&data, 1);
    assert!(codec::decompress(&zlib, data.len() - 1).is_err());
    assert_eq!(codec::decompress(&zlib, data.len()).unwrap(), data);
}

#[test]
fn malformed_delta_does_not_change_canvas_and_requires_new_keyframe() {
    let mut asm = FrameAssembler::new();
    let mut begin = FrameBegin {
        frame_id: 1,
        width: 2,
        height: 2,
        stride: 8,
        fmt: codec::FMT_RGB565,
        chunks: 1,
        comp: 1,
        crc: 0,
        monitor: 0,
        ts_ms: 0,
        mode: FrameMode::Full as u8,
        tile: 1,
        tile_count: 0,
    };
    asm.assemble(&begin, &[], &[0; 8]).unwrap().unwrap();
    let canvas = asm.canvas().to_vec();
    begin.frame_id = 2;
    begin.mode = FrameMode::Tiles as u8;
    let good = TileDesc {
        x: 0,
        y: 0,
        w: 1,
        h: 1,
        off: 0,
        len: 2,
    };
    let bad = TileDesc {
        x: 2,
        y: 0,
        w: 1,
        h: 1,
        off: 2,
        len: 2,
    };
    assert!(asm
        .assemble(&begin, &[good.clone(), bad], &[255; 4])
        .is_err());
    assert_eq!(asm.canvas(), canvas);
    assert!(asm.assemble(&begin, &[good], &[255; 2]).unwrap().is_none());
    begin.mode = FrameMode::Full as u8;
    assert!(asm.assemble(&begin, &[], &[255; 8]).unwrap().is_some());
    begin.width = 16384;
    begin.height = 16384;
    assert!(asm.assemble(&begin, &[], &[]).is_err());
}

#[test]
fn split_transport_keeps_encrypted_order_and_shared_session_id() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let host = std::thread::spawn(move || {
        let mut conn = wrap(listener.accept().unwrap().0);
        authenticate_host(&mut conn, &Mutex::new(OLD.into()), true).unwrap();
        let session = conn.session_id;
        let (mut rx, mut tx) = conn.into_split();
        let write = std::thread::spawn(move || {
            for n in 0..32 {
                tx.send(&Frame::new(
                    MsgType::FrameChunk,
                    n,
                    vec![n as u8; 96 * 1024],
                ))
                .unwrap();
            }
        });
        for n in 0..32 {
            let input = rx.recv_timeout(TIME).unwrap().unwrap();
            assert_eq!((input.msg_type, input.seq), (MsgType::MouseMove as u16, n));
        }
        write.join().unwrap();
        session
    });
    let mut conn = wrap(TcpStream::connect(addr).unwrap());
    authenticate_client(&mut conn, "loopback", OLD, true).unwrap();
    let session = conn.session_id;
    let (mut rx, mut tx) = conn.into_split();
    let write = std::thread::spawn(move || {
        for n in 0..32 {
            tx.send(&Frame::new(MsgType::MouseMove, n, vec![0; 8]))
                .unwrap();
        }
    });
    for n in 0..32 {
        let frame = rx.recv_timeout(TIME).unwrap().unwrap();
        assert_eq!((frame.msg_type, frame.seq), (MsgType::FrameChunk as u16, n));
        assert_eq!(frame.payload, vec![n as u8; 96 * 1024]);
    }
    write.join().unwrap();
    assert_eq!(session, host.join().unwrap());
}

#[test]
fn dirty_detection_covers_the_last_partial_tile() {
    let width = codec::TILE + 3;
    let stride = width * 4;
    let previous = vec![0; stride * 2];
    let mut next = previous.clone();
    next[stride * 2 - 4] = 255;
    assert_eq!(
        codec::detect_dirty_tiles(&previous, &next, stride, width, 2, codec::TILE),
        [(codec::TILE, 0, 3, 2)]
    );
}
