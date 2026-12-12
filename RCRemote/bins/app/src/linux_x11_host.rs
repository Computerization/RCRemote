use crate::linux_x11_share::{local_display, X11Share};
use rcremote::codec::{self, FrameBegin, FrameMode};
use rcremote::net::{Conn, ConnReader, ConnWriter};
use rcremote::proto::{Frame, MsgType, Writer};
use rcremote::quic;
use rcremote::relay;
use rcremote::session;
use rcremote::transport::ConnectAttempt;
use rcremote::util;
use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

#[derive(Clone, Copy)]
struct ShareFormat {
    width: u16,
    height: u16,
    fps: u32,
}

impl ShareFormat {
    fn parse(value: &str) -> Result<Self, String> {
        let usage = "RCR_X11_FORMAT must be WIDTHxHEIGHT@fps, e.g. 1280x720@12";
        let (size, fps) = value.split_once('@').ok_or(usage)?;
        let (width, height) = size.split_once('x').ok_or(usage)?;
        let width = width.parse::<u16>().map_err(|_| usage)?;
        let height = height.parse::<u16>().map_err(|_| usage)?;
        let fps = fps.parse::<u32>().map_err(|_| usage)?;
        if !(320..=1920).contains(&width)
            || !(180..=1080).contains(&height)
            || width % 2 != 0
            || height % 2 != 0
            || !(1..=30).contains(&fps)
        {
            return Err("Use even dimensions within 320x180 to 1920x1080 and 1–30 fps".into());
        }
        Ok(Self { width, height, fps })
    }
}
const EPOCH: u32 = 1;
const INVITE_LIFETIME: Duration = Duration::from_secs(120);

fn describe(error: io::Error) -> String {
    error.to_string()
}

/// Linux CLI entry point for one private relay share.
pub fn run(address: &str) -> Result<(), String> {
    relay::validate_address(address)?;
    let format = ShareFormat::parse(
        &std::env::var("RCR_X11_FORMAT").unwrap_or_else(|_| "1280x720@12".into()),
    )?;
    local_display().map_err(describe)?;
    if !io::stdout().is_terminal() {
        return Err("Use an interactive terminal to display the private invitation.".into());
    }

    let room = relay::random_secret();
    let token = relay::random_secret();
    let attempt = ConnectAttempt::default();
    let transport = thread::scope(|scope| {
        // The relay connection timeout covers registration. Guest admission
        // has a separate deadline enforced by cancelling the existing attempt.
        let (done, wait) = mpsc::channel();
        let deadline_attempt = &attempt;
        let timer = scope.spawn(move || {
            if matches!(
                wait.recv_timeout(INVITE_LIFETIME),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                deadline_attempt.cancel();
            }
        });
        let result = quic::relay::connect(
            address,
            &room,
            None,
            true,
            &attempt,
            Duration::from_secs(15),
            |_| {
                let mut terminal = io::stdout().lock();
                if writeln!(
                    terminal,
                    "Give this one-time invitation only to your intended viewer:\nrcr-relay://{address}/{room}/{token}\nA local approval prompt will appear after authentication."
                )
                .and_then(|()| terminal.flush())
                .is_err()
                {
                    attempt.cancel();
                }
            },
        );
        let _ = done.send(());
        let _ = timer.join();
        result
    })?;
    attempt.finish();

    let conn = Conn::new(Box::new(transport)).map_err(describe)?;
    if conn.channel_binding().map_err(describe)?.is_none() {
        conn.shutdown();
        return Err("Sharing requires a channel-bound QUIC connection.".into());
    }
    authenticate_and_share(conn, token, format)
}

fn authenticate_and_share(
    mut conn: Conn,
    token: String,
    format: ShareFormat,
) -> Result<(), String> {
    let authentication = session::authenticate_host(&mut conn, &Mutex::new(token), true);
    match authentication {
        Ok(Some(_)) => share(conn, format),
        Ok(None) => {
            conn.shutdown();
            Ok(())
        }
        Err(error) => {
            conn.shutdown();
            Err(error)
        }
    }
}

fn share(conn: Conn, ShareFormat { width, height, fps }: ShareFormat) -> Result<(), String> {
    let (reader, writer) = conn.into_split();
    let video = writer.video_sender().ok_or("QUIC video is unavailable")?;
    let writer = Mutex::new(writer);
    let cancelled = Arc::new(AtomicBool::new(false));

    thread::scope(|scope| {
        let controls = scope.spawn(|| receive_controls(reader, &writer, &cancelled));
        let result = (|| {
            // Possession of the one-time code authenticates the session. It
            // does not establish an account or a human-readable identity.
            let Some(mut capture) = X11Share::request(
                "the viewer holding your one-time invitation",
                width.into(),
                height.into(),
                fps,
                Arc::clone(&cancelled),
            )
            .map_err(describe)?
            else {
                return Ok(());
            };
            if !capture.is_active() {
                return Ok(());
            }

            let mut screen = Writer::new();
            screen
                .u16(width)
                .u16(height)
                .u8(codec::FMT_RGB565)
                .u16(0)
                .u8(1)
                .str("X11 desktop")
                .i32(0)
                .i32(0)
                .i32(width.into())
                .i32(height.into())
                .u8(1)
                .i32(0)
                .i32(0);
            writer
                .lock()
                .unwrap()
                .send(&Frame::new(MsgType::ScreenInfo, EPOCH, screen.finish()))
                .map_err(describe)?;

            let pixels = usize::from(width) * usize::from(height);
            let mut rgb = vec![0; pixels * 3];
            let mut packed = Vec::with_capacity(pixels * 2);
            let mut frame_id = 1u32;
            let mut previous = Vec::new();
            let mut last_sent = None::<std::time::Instant>;
            while capture.read_frame(&mut rgb).map_err(describe)? {
                if previous == rgb
                    && last_sent.is_some_and(|t| t.elapsed() < Duration::from_secs(2))
                {
                    continue;
                }
                packed.clear();
                for pixel in rgb.chunks_exact(3) {
                    let value = (u16::from(pixel[0] >> 3) << 11)
                        | (u16::from(pixel[1] >> 2) << 5)
                        | u16::from(pixel[2] >> 3);
                    packed.extend_from_slice(&value.to_le_bytes());
                }
                let compressed = codec::compress_frame(&packed, 1);
                let payload = if compressed.len() < packed.len() {
                    &compressed
                } else {
                    &packed
                };
                let begin = FrameBegin {
                    frame_id,
                    width: width,
                    height: height,
                    stride: u32::from(width) * 2,
                    fmt: codec::FMT_RGB565,
                    chunks: 1,
                    comp: 1,
                    crc: util::crc32(payload),
                    monitor: 0,
                    ts_ms: util::now_ms(),
                    mode: FrameMode::Full as u8,
                    tile: codec::TILE as u16,
                    tile_count: 0,
                };
                if !capture.is_active() {
                    break;
                }
                match video.send(
                    EPOCH,
                    &begin,
                    &[],
                    payload,
                    Duration::from_millis(250),
                    false,
                ) {
                    Ok(report) if report.delivered => {
                        std::mem::swap(&mut previous, &mut rgb);
                        rgb.resize(pixels * 3, 0);
                        last_sent = Some(std::time::Instant::now());
                    }
                    Ok(_) => {}
                    Err(_) if cancelled.load(Ordering::Acquire) => break,
                    Err(error) => return Err(describe(error)),
                }
                frame_id = frame_id.wrapping_add(1);
            }
            Ok(())
        })();

        cancelled.store(true, Ordering::Release);
        // Wake a blocked reader even when the viewer sends no more input.
        writer.lock().unwrap().shutdown();
        let _ = controls.join();
        result
    })
}

fn receive_controls(mut reader: ConnReader, writer: &Mutex<ConnWriter>, cancelled: &AtomicBool) {
    while !cancelled.load(Ordering::Acquire) {
        match reader.recv() {
            Ok(Some(frame)) if frame.msg_type == MsgType::Ping as u16 => {
                let mut payload = Writer::new();
                payload.u64(util::now_ms());
                if writer
                    .lock()
                    .unwrap()
                    .send(&Frame::new(MsgType::Pong, frame.seq, payload.finish()))
                    .is_err()
                {
                    break;
                }
            }
            Ok(Some(frame)) if frame.msg_type == MsgType::Disconnect as u16 => break,
            // Input, files, clipboard, audio and any other commands have no handler.
            Ok(_) => {}
            Err(_) => break,
        }
    }
    cancelled.store(true, Ordering::Release);
    reader.shutdown();
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcremote::assembler::FrameAssembler;
    use rcremote::proto::Reader;
    use std::time::Instant;

    #[test]
    #[ignore = "requires an isolated Xvfb, ffmpeg, zenity and local consent/stop actions"]
    fn xvfb_read_only_share_delivers_a_decodable_frame() {
        let display = std::env::var("DISPLAY").expect("set DISPLAY to an isolated Xvfb");
        assert_eq!(
            std::env::var("RCR_X11_TEST_DISPLAY").as_deref(),
            Ok(display.as_str())
        );
        let key = relay::random_secret();
        let service = quic::relay::Service::loopback(key.clone()).unwrap();
        let address = format!("127.0.0.1:{}", service.port());
        let (room, room_key) = relay::reserve_room(&key, 4_000);
        let token = relay::random_secret();
        let format = ShareFormat::parse("320x180@8").unwrap();
        let (registered, ready) = mpsc::channel();
        let host_address = address.clone();
        let host_room = room.clone();
        let host_token = token.clone();
        let attempt = Arc::new(ConnectAttempt::default());
        let host_attempt = Arc::clone(&attempt);
        let host = thread::spawn(move || {
            let transport = quic::relay::connect(
                &host_address,
                &host_room,
                Some(&room_key),
                true,
                &host_attempt,
                Duration::from_secs(5),
                |_| {
                    let _ = registered.send(());
                },
            )?;
            let conn = Conn::new(Box::new(transport)).map_err(describe)?;
            authenticate_and_share(conn, host_token, format)
        });
        if ready.recv_timeout(Duration::from_secs(5)).is_err() {
            attempt.cancel();
            panic!("test host did not register");
        }
        let transport = quic::relay::connect(
            &address,
            &room,
            None,
            false,
            &ConnectAttempt::default(),
            Duration::from_secs(5),
            |_| {},
        )
        .unwrap();
        let mut conn = Conn::new(Box::new(transport)).unwrap();
        assert!(conn.channel_binding().unwrap().is_some());
        session::authenticate_client(&mut conn, "Xvfb viewer", &token, true).unwrap();
        let (mut reader, mut writer) = conn.into_split();
        let mut video = reader.video_receiver().unwrap();

        assert!(reader
            .recv_timeout(Duration::from_millis(250))
            .unwrap()
            .is_none());
        assert!(video.try_recv().is_none());
        eprintln!("Xvfb test: approve the local share prompt");
        let screen = reader
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .expect("ScreenInfo");
        assert_eq!(screen.msg_type, MsgType::ScreenInfo as u16);
        assert_eq!(screen.seq, EPOCH);
        let mut info = Reader::new(&screen.payload);
        assert_eq!((info.u16().unwrap(), info.u16().unwrap()), (320, 180));

        let deadline = Instant::now() + Duration::from_secs(5);
        let packet = loop {
            if let Some(packet) = video.try_recv() {
                break packet;
            }
            assert!(Instant::now() < deadline, "no QUIC video packet");
            thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(packet.epoch, EPOCH);
        assert_eq!(util::crc32(packet.payload()), packet.begin.crc);
        let canvas = FrameAssembler::new()
            .assemble(&packet.begin, &packet.tiles, packet.payload())
            .unwrap()
            .expect("complete desktop frame");
        assert_eq!(canvas.len(), 320 * 180 * 4);
        // Zenity is visible on the isolated server, so captured pixels must
        // include actual non-black X11 content.
        assert!(canvas.chunks_exact(4).any(|pixel| pixel[..3] != [0, 0, 0]));

        writer
            .send(&Frame::new(MsgType::Ping, 42, Vec::new()))
            .unwrap();
        let pong = reader
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .expect("Pong");
        assert_eq!((pong.msg_type, pong.seq), (MsgType::Pong as u16, 42));

        eprintln!("Xvfb test: close the local Stop sharing dialog");
        assert!(
            reader.recv_timeout(Duration::from_secs(10)).is_err(),
            "local stop must close the viewer connection"
        );
        host.join().unwrap().unwrap();
    }
}
