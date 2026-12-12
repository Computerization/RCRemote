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

    let mut conn = Conn::new(Box::new(transport)).map_err(describe)?;
    if conn.channel_binding().map_err(describe)?.is_none() {
        conn.shutdown();
        return Err("Sharing requires a channel-bound QUIC connection.".into());
    }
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
                    Ok(_) => {
                        std::mem::swap(&mut previous, &mut rgb);
                        rgb.resize(pixels * 3, 0);
                        last_sent = Some(std::time::Instant::now());
                    }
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
