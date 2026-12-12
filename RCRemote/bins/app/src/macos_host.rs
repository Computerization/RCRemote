//! Opt-in macOS host for the existing encrypted QUIC desktop protocol.

mod native;
#[cfg(test)]
mod tests;

pub(crate) use native::{permissions, privacy_settings, Permission};

use crate::tr;
use rcremote::codec::{self, FrameBegin, FrameMode, TileDesc};
use rcremote::net::{Conn, ConnReader, ConnWriter};
use rcremote::proto::{Frame, MsgType, Reader, Writer};
use rcremote::quic::{self, Admission, Listener, QuicTransport};
use rcremote::transport::{ConnectAttempt, TransportKind};
use rcremote::{conncode, nat, relay, session, util};
use std::net::{IpAddr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const EPOCH: u32 = 1;
const MAX_FPS: u32 = 20;
const POLL: Duration = Duration::from_millis(150);
const KEYFRAME_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Clone, Default)]
pub(crate) struct Status {
    pub(crate) address: Option<SocketAddrV4>,
    pub(crate) code: Option<String>,
    pub(crate) connected: bool,
    pub(crate) stopped: bool,
    pub(crate) error: Option<String>,
}

pub(crate) struct Host {
    attempt: Arc<ConnectAttempt>,
    status: Arc<Mutex<Status>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Host {
    pub(crate) fn lan() -> Result<Self, String> {
        let ip = nat::local_ipv4().ok_or_else(|| {
            tr!(
                "未找到可用的 IPv4 局域网地址。",
                "No LAN IPv4 address is available.",
            )
            .to_string()
        })?;
        let listener = Listener::bind((ip, 0)).map_err(|e| e.to_string())?;
        Self::listen(listener, native::Capture::start)
    }

    fn listen<D: Desktop>(
        listener: Listener,
        capture: impl Fn() -> Result<D, String> + Send + 'static,
    ) -> Result<Self, String> {
        let addr = listener.local_addr().map_err(|e| e.to_string())?;
        let IpAddr::V4(ip) = addr.ip() else {
            unreachable!()
        };
        let token = relay::random_secret();
        let status = Status {
            address: Some(SocketAddrV4::new(ip, addr.port())),
            code: Some(conncode::encode(&ip.to_string(), addr.port(), &token)),
            ..Status::default()
        };
        Self::spawn(status, move |attempt, shared| {
            let token = Mutex::new(token);
            while !attempt.is_cancelled() {
                let Some(incoming) = listener.accept(POLL) else {
                    continue;
                };
                if let Ok((transport, Admission::Code)) = incoming.establish(TransportKind::Direct)
                {
                    let result = accept(transport, &token, attempt, shared, &capture);
                    attempt.finish();
                    match result {
                        Ok(SessionEnd::Finished) => {
                            update(shared, |status| status.connected = false)
                        }
                        Ok(SessionEnd::Preview) => {}
                        Err(error) => {
                            if shared.lock().unwrap().connected && !attempt.is_cancelled() {
                                return Err(error);
                            }
                        }
                    }
                }
            }
            Ok(())
        })
    }

    pub(crate) fn relay(input: &str) -> Result<Self, String> {
        let (address, key) = if relay::is_invitation(input) {
            let (address, key) = relay::parse_invitation(input)?;
            (address, Some(key))
        } else {
            (input.to_owned(), None)
        };
        Self::register_relay(address, key, native::Capture::start)
    }

    fn register_relay<D: Desktop>(
        address: String,
        key: Option<String>,
        capture: impl FnOnce() -> Result<D, String> + Send + 'static,
    ) -> Result<Self, String> {
        relay::validate_address(&address)?;
        Self::spawn(Status::default(), move |attempt, shared| {
            let room = relay::random_secret();
            let token = relay::random_secret();
            let invitation = format!("rcr-relay://{address}/{room}/{token}");
            let transport = quic::relay::connect(
                &address,
                &room,
                key.as_deref(),
                true,
                attempt,
                Duration::from_secs(15),
                |_| update(shared, |status| status.code = Some(invitation)),
            )?;
            accept(transport, &Mutex::new(token), attempt, shared, capture)?;
            Ok(())
        })
    }

    fn spawn(
        status: Status,
        run: impl FnOnce(&ConnectAttempt, &Mutex<Status>) -> Result<(), String> + Send + 'static,
    ) -> Result<Self, String> {
        let status = Arc::new(Mutex::new(status));
        let attempt = Arc::new(ConnectAttempt::default());
        let shared = Arc::clone(&status);
        let worker_attempt = Arc::clone(&attempt);
        let worker = thread::Builder::new()
            .name("rcr-macos-host".into())
            .spawn(move || {
                let result = run(&worker_attempt, &shared);
                worker_attempt.cancel();
                update(&shared, |status| {
                    status.connected = false;
                    status.code = None;
                    status.stopped = true;
                    status.error = result.err();
                });
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            attempt,
            status,
            worker: Some(worker),
        })
    }

    pub(crate) fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
    }

    pub(crate) fn stop(&self) {
        self.attempt.cancel();
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.stop();
        // Give an active Quartz session time to release held keys and buttons.
        let status = self.status();
        if status.connected || status.stopped {
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }
}

fn update(shared: &Mutex<Status>, edit: impl FnOnce(&mut Status)) {
    edit(&mut shared.lock().unwrap());
    crate::gui::wake();
}

enum SessionEnd {
    Preview,
    Finished,
}

fn accept<D: Desktop>(
    transport: QuicTransport,
    token: &Mutex<String>,
    attempt: &ConnectAttempt,
    shared: &Mutex<Status>,
    capture: impl FnOnce() -> Result<D, String>,
) -> Result<SessionEnd, String> {
    transport.bind_attempt(attempt).map_err(|e| e.to_string())?;
    let mut conn = Conn::new(Box::new(transport)).map_err(|e| e.to_string())?;
    match session::authenticate_host(&mut conn, token, true) {
        Ok(None) => return Ok(SessionEnd::Preview),
        Err(error) => return Err(error),
        Ok(Some(_)) => {}
    }
    if attempt.is_cancelled() {
        conn.shutdown();
        return Ok(SessionEnd::Finished);
    }
    update(shared, |status| status.connected = true);
    let desktop = match capture() {
        Ok(desktop) => desktop,
        Err(error) => {
            conn.shutdown();
            return Err(error);
        }
    };
    stream(conn, desktop, attempt)?;
    Ok(SessionEnd::Finished)
}

trait Desktop {
    type Input: InputSink;

    fn dimensions(&self) -> (u16, u16);
    fn input(&self) -> Self::Input;
    /// The tightly packed BGRA destination always matches dimensions().
    fn read(&mut self, pixels: &mut [u8]) -> Result<bool, String>;
}

trait InputSink: Send {
    fn send(&mut self, input: Input);
}

#[derive(Debug, PartialEq, Eq)]
enum Input {
    Move(i32, i32),
    Button(u8, bool),
    Wheel(i16, bool),
    Key(u16, bool),
    Text(Vec<u16>),
}

fn stream(
    mut conn: Conn,
    mut desktop: impl Desktop,
    attempt: &ConnectAttempt,
) -> Result<(), String> {
    let (width, height) = desktop.dimensions();
    let mut screen = Writer::new();
    screen
        .u16(width)
        .u16(height)
        .u8(codec::FMT_RGB565)
        .u16(0)
        .u8(1)
        .str("Mac primary display")
        .i32(0)
        .i32(0)
        .i32(i32::from(width))
        .i32(i32::from(height))
        .u8(1)
        .i32(0)
        .i32(0);
    if conn
        .send(&Frame::new(MsgType::ScreenInfo, EPOCH, screen.finish()))
        .is_err()
    {
        conn.shutdown();
        return Ok(());
    }

    let (reader, writer) = conn.into_split();
    let video = writer.video_sender().ok_or("QUIC video is unavailable")?;
    let writer = Mutex::new(writer);
    let encoder = Encoder::new(width, height);
    let state = Controls::default();
    let input = desktop.input();
    thread::scope(|scope| {
        let controls = scope.spawn(|| receive_controls(reader, &writer, &state, attempt, input));
        let result = encoder.run(&video, &mut desktop, &state, attempt);
        state.done.store(true, Ordering::Release);
        writer.lock().unwrap().shutdown();
        let _ = controls.join();
        result
    })
}

struct Controls {
    done: AtomicBool,
    keyframe: AtomicBool,
    fps: AtomicU32,
}

impl Default for Controls {
    fn default() -> Self {
        Self {
            done: AtomicBool::new(false),
            keyframe: AtomicBool::new(true),
            fps: AtomicU32::new(MAX_FPS),
        }
    }
}

fn receive_controls(
    mut reader: ConnReader,
    writer: &Mutex<ConnWriter>,
    state: &Controls,
    attempt: &ConnectAttempt,
    mut input: impl InputSink,
) {
    let mut last = Instant::now();
    while !state.done.load(Ordering::Acquire) && !attempt.is_cancelled() {
        let frame = match reader.recv() {
            Ok(Some(frame)) => frame,
            Ok(None) if last.elapsed() < Duration::from_secs(35) => continue,
            _ => break,
        };
        last = Instant::now();
        if state.done.load(Ordering::Acquire) || attempt.is_cancelled() {
            break;
        }
        let mut payload = Reader::new(&frame.payload);
        match MsgType::from_u16(frame.msg_type) {
            Some(MsgType::Ping) => {
                let mut pong = Writer::new();
                pong.u64(util::now_ms());
                if writer
                    .lock()
                    .unwrap()
                    .send(&Frame::new(MsgType::Pong, frame.seq, pong.finish()))
                    .is_err()
                {
                    break;
                }
            }
            Some(MsgType::RequestKeyFrame) => state.keyframe.store(true, Ordering::Release),
            Some(MsgType::SetQuality) => {
                if payload.u32().is_ok() {
                    state.fps.store(
                        payload.u32().unwrap_or(MAX_FPS).clamp(1, MAX_FPS),
                        Ordering::Relaxed,
                    );
                }
            }
            Some(MsgType::AudioMode) if frame.payload == [1] => {
                let _ = writer.lock().unwrap().send(&Frame::new(
                    MsgType::AudioMode,
                    frame.seq,
                    vec![0],
                ));
            }
            Some(MsgType::Disconnect) => break,
            Some(kind) => {
                if let Ok(Some(command)) = decode_input(kind, payload) {
                    input.send(command);
                }
            }
            None => {}
        }
    }
    state.done.store(true, Ordering::Release);
}

fn decode_input(kind: MsgType, mut payload: Reader<'_>) -> Result<Option<Input>, String> {
    let input = match kind {
        MsgType::MouseMove => Input::Move(payload.i32()?, payload.i32()?),
        MsgType::MouseButton => {
            let (button, down) = (payload.u8()?, payload.u8()?);
            if button > 4 || down > 1 {
                return Ok(None);
            }
            Input::Button(button, down == 1)
        }
        MsgType::MouseWheel => {
            let delta = payload.i16()?;
            let horizontal = match payload.remaining() {
                0 => false,
                _ => match payload.u8()? {
                    0 => false,
                    1 => true,
                    _ => return Ok(None),
                },
            };
            Input::Wheel(delta, horizontal)
        }
        MsgType::KeyEvent => match payload.u8()? {
            0 => {
                let (key, down) = (payload.u16()?, payload.u8()?);
                if down > 1 {
                    return Ok(None);
                }
                Input::Key(key, down == 1)
            }
            1 => {
                let length = payload.u32()? as usize;
                if length == 0 || length % 2 != 0 || length > 16_384 {
                    return Ok(None);
                }
                let units = payload
                    .take(length)?
                    .chunks_exact(2)
                    .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]))
                    .collect::<Vec<_>>();
                if char::decode_utf16(units.iter().copied()).any(|unit| unit.is_err()) {
                    return Ok(None);
                }
                Input::Text(units)
            }
            _ => return Ok(None),
        },
        _ => return Ok(None),
    };
    Ok((payload.remaining() == 0).then_some(input))
}

struct Encoder {
    width: u16,
    height: u16,
    frame_id: u32,
    previous: Vec<u8>,
    packed: Vec<u8>,
}

impl Encoder {
    fn new(width: u16, height: u16) -> Self {
        Self {
            width,
            height,
            frame_id: 1,
            previous: Vec::new(),
            packed: Vec::new(),
        }
    }

    fn run(
        mut self,
        video: &quic::video::Sender,
        desktop: &mut impl Desktop,
        state: &Controls,
        attempt: &ConnectAttempt,
    ) -> Result<(), String> {
        let mut pixels = vec![0; usize::from(self.width) * usize::from(self.height) * 4];
        let mut last_keyframe = None::<Instant>;
        let mut last_sent = None::<Instant>;
        let mut usable_frame = false;
        let started = Instant::now();
        while !state.done.load(Ordering::Acquire) && !attempt.is_cancelled() {
            let fresh = desktop.read(&mut pixels)?;
            usable_frame |= fresh;
            if !usable_frame {
                if started.elapsed() > Duration::from_secs(5) {
                    return Err(tr!(
                        "未收到 Mac 屏幕画面。",
                        "No frames arrived from the Mac display."
                    )
                    .into());
                }
                continue;
            }
            let interval = Duration::from_secs(1) / state.fps.load(Ordering::Relaxed);
            if last_sent.is_some_and(|time| time.elapsed() < interval) {
                // Preserve the newest capture in pixels until the next send slot.
                continue;
            }
            let key = state.keyframe.swap(false, Ordering::AcqRel)
                || video.needs_keyframe()
                || last_keyframe.is_none_or(|time| time.elapsed() >= KEYFRAME_INTERVAL);
            let Some((begin, tiles, payload)) = self.encode(&pixels, key) else {
                continue;
            };
            if state.done.load(Ordering::Acquire) || attempt.is_cancelled() {
                break;
            }
            last_sent = Some(Instant::now());
            let report = match video.send_owned(
                EPOCH,
                &begin,
                &tiles,
                payload,
                Duration::from_millis(750),
                false,
            ) {
                Ok(report) => report,
                Err(_) => break,
            };
            self.frame_id = self.frame_id.wrapping_add(1);
            if report.delivered {
                self.previous.clear();
                self.previous.extend_from_slice(&pixels);
                if begin.is_keyframe() {
                    last_keyframe = last_sent;
                }
            } else {
                state.keyframe.store(true, Ordering::Release);
            }
        }
        Ok(())
    }

    fn encode(
        &mut self,
        pixels: &[u8],
        force_key: bool,
    ) -> Option<(FrameBegin, Vec<TileDesc>, Vec<u8>)> {
        let (width, height) = (usize::from(self.width), usize::from(self.height));
        let mut tiles = Vec::new();
        let mut payload = Vec::new();
        let dirty = if force_key {
            Vec::new()
        } else {
            codec::detect_dirty_tiles(
                &self.previous,
                pixels,
                width * 4,
                width,
                height,
                codec::TILE,
            )
        };
        if !force_key && dirty.is_empty() {
            return None;
        }
        let key = force_key
            || dirty.len() * 2 > width.div_ceil(codec::TILE) * height.div_ceil(codec::TILE);
        if key {
            codec::bgra_to_rgb565(pixels, width * height, &mut self.packed);
            payload = codec::compress_frame_bounded(&self.packed, 1, self.packed.len() - 1)
                .unwrap_or_else(|| self.packed.clone());
        } else {
            let bodies =
                codec::compress_desktop_tiles(pixels, width * 4, &dirty, codec::FMT_RGB565, 2, 1);
            for ((x, y, w, h), body) in dirty.into_iter().zip(bodies) {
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
        }
        let begin = FrameBegin {
            frame_id: self.frame_id,
            width: self.width,
            height: self.height,
            stride: u32::from(self.width) * 2,
            fmt: codec::FMT_RGB565,
            chunks: 1,
            comp: 1,
            crc: util::crc32(&payload),
            monitor: 0,
            ts_ms: util::now_ms(),
            mode: if key {
                FrameMode::Full
            } else {
                FrameMode::Tiles
            } as u8,
            tile: codec::TILE as u16,
            tile_count: tiles.len() as u16,
        };
        Some((begin, tiles, payload))
    }
}
