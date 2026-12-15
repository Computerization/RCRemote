//! Opt-in macOS host for the existing encrypted QUIC desktop protocol.

mod control;
mod desktop;
mod encoder_recovery;
#[cfg(test)]
mod latency_test;
mod native;
#[cfg(test)]
mod tests;
mod video;
mod vt;

pub(crate) use native::{permissions, privacy_settings, Permission};

use crate::tr;
use control::{receive_controls, Controls, Input, InputSink};
use rcremote::codec;
use rcremote::net::{Conn, ConnWriter};
use rcremote::proto::{Frame, MsgType, Writer};
use rcremote::quic::{self, Admission, Listener, QuicTransport};
use rcremote::rate::adaptive::Policy;
use rcremote::transport::{ConnectAttempt, TransportKind};
use rcremote::{conncode, nat, relay, session};
use std::net::{IpAddr, SocketAddrV4};
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;
use video::Encoder;

const POLL: Duration = Duration::from_millis(150);
const CAPTURE_IDLE_WAIT: Duration = Duration::from_millis(100);

#[derive(Clone)]
pub(crate) struct SessionQuality {
    pub(crate) initial_kbps: u32,
    pub(crate) max_kbps: Option<u32>,
    pub(crate) policy: Policy,
}

impl Default for SessionQuality {
    fn default() -> Self {
        Self { initial_kbps: 20_000, max_kbps: None, policy: Policy::default() }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Status {
    pub(crate) address: Option<SocketAddrV4>,
    pub(crate) code: Option<String>,
    pub(crate) connected: bool,
    pub(crate) stopped: bool,
    pub(crate) error: Option<String>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum CaptureSize {
    Compact,
    #[default]
    Balanced,
    Detail,
}
impl CaptureSize {
    pub(crate) fn long_edge(self) -> u32 {
        match self {
            Self::Compact => 1920,
            Self::Balanced => 2560,
            Self::Detail => 3840,
        }
    }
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
        Self::listen(
            listener,
            || native::Capture::start(CaptureSize::default()),
            native_authorized,
        )
    }

    fn listen<D: Desktop>(
        listener: Listener,
        capture: impl Fn() -> Result<D, String> + Send + 'static,
        authorized: fn() -> bool,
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
                    let result = accept(transport, &token, attempt, shared, &capture, authorized);
                    attempt.finish();
                    match result {
                        Ok(SessionEnd::Finished) => {
                            update(shared, |status| status.connected = false)
                        }
                        Ok(SessionEnd::Unauthenticated) => {}
                        Err(error) => {
                            if !attempt.is_cancelled() {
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
        Self::register_relay(
            address,
            key,
            || native::Capture::start(CaptureSize::default()),
            native_authorized,
        )
    }

    fn register_relay<D: Desktop>(
        address: String,
        key: Option<String>,
        capture: impl FnOnce() -> Result<D, String> + Send + 'static,
        authorized: fn() -> bool,
    ) -> Result<Self, String> {
        relay::validate_address(&address)?;
        Self::spawn(Status::default(), move |attempt, shared| {
            let mut capture = Some(capture);
            while !attempt.is_cancelled() {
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
                let result = accept(
                    transport,
                    &Mutex::new(token),
                    attempt,
                    shared,
                    || capture.take().expect("capture starts at most once")(),
                    authorized,
                );
                attempt.finish();
                match result? {
                    SessionEnd::Finished => break,
                    SessionEnd::Unauthenticated => update(shared, |status| status.code = None),
                }
            }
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

fn native_authorized() -> bool {
    native::permissions(false).is_ok()
}

enum SessionEnd {
    Unauthenticated,
    Finished,
}

fn accept<D: Desktop>(
    transport: QuicTransport,
    token: &Mutex<String>,
    attempt: &ConnectAttempt,
    shared: &Mutex<Status>,
    capture: impl FnOnce() -> Result<D, String>,
    authorized: fn() -> bool,
) -> Result<SessionEnd, String> {
    if transport.bind_attempt(attempt).is_err() {
        return Ok(SessionEnd::Unauthenticated);
    }
    let Ok(mut conn) = Conn::new(Box::new(transport)) else {
        return Ok(SessionEnd::Unauthenticated);
    };
    match session::authenticate_host(&mut conn, token, true) {
        Ok(None) => return Ok(SessionEnd::Unauthenticated),
        Err(_) => {
            conn.shutdown();
            return Ok(SessionEnd::Unauthenticated);
        }
        Ok(Some(_)) => {}
    }
    if attempt.is_cancelled() {
        conn.shutdown();
        return Ok(SessionEnd::Finished);
    }
    stream(conn, || {
        if !authorized() {
            return Err(tr!(
                "Mac 共享权限已失效。",
                "Mac sharing permissions are no longer available."
            ).into());
        }
        update(shared, |status| status.connected = true);
        capture()
    }, attempt, authorized, &SessionQuality::default())?;
    Ok(SessionEnd::Finished)
}

pub(crate) fn answer_organization_probe(transport: QuicTransport) {
    if let Ok(mut conn) = Conn::new(Box::new(transport)) {
        let probe_only = Mutex::new(relay::random_secret());
        let _ = session::authenticate_host(&mut conn, &probe_only, true);
        conn.shutdown();
    }
}

pub(crate) fn serve_organization(
    transport: QuicTransport,
    token: &Mutex<String>,
    attempt: &ConnectAttempt,
    quality: &SessionQuality,
    on_authenticated: impl FnOnce(&rcremote::peer::PeerInfo),
) -> Result<(), String> {
    use crate::device::{self, Direction};

    transport.bind_attempt(attempt).map_err(|error| error.to_string())?;
    let mut conn = Conn::new(Box::new(transport)).map_err(|error| error.to_string())?;
    let Some((peer, _lease)) = session::authenticate_host_with_identity_without_bulk(
        &mut conn, token, true, device::key,
        |peer| device::register(peer, Direction::Inbound),
    )? else {
        return Ok(());
    };
    if attempt.is_cancelled() {
        return Ok(());
    }
    stream(conn, || {
        let desktop = native::Capture::start(CaptureSize::default())?;
        on_authenticated(&peer);
        Ok(desktop)
    }, attempt, native_authorized, quality)
}

/// Owned +1 Core Video reference, scoped to the capture/encode thread.
struct Surface(*mut std::ffi::c_void, u64);
impl Drop for Surface {
    fn drop(&mut self) {
        extern "C" {
            fn CVPixelBufferRelease(pixel: *mut std::ffi::c_void);
        }
        unsafe { CVPixelBufferRelease(self.0) };
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
enum CaptureFormat {
    #[default]
    Bgra,
    Nv12,
    SrgbBgra,
}

enum CaptureRead<T> {
    Frame(T),
    Idle,
    Interrupted,
}

trait Desktop {
    #[cfg(test)]
    fn test_capture_rate(&self) -> Option<u32> {
        None
    }
    #[cfg(test)]
    fn captured_input_probe_side(&self) -> Option<bool> {
        None
    }
    #[cfg(test)]
    fn captured_fixture(&self) -> Option<(usize, bool)> {
        None
    }
    #[cfg(test)]
    fn encoder_timeout_injection(&self) -> Option<&latency_test::EncoderTimeoutInjection> {
        None
    }
    #[cfg(test)]
    fn prepared_recovery_probe(&self) -> Option<&latency_test::PreparedRecoveryProbe> {
        None
    }
    #[cfg(test)]
    fn input_measurement(&self) -> Option<std::sync::mpsc::Sender<latency_test::InputSample>> {
        None
    }
    #[cfg(test)]
    fn measurement(&self) -> Option<(&std::sync::mpsc::Sender<latency_test::Sample>, native::CaptureTiming)> {
        None
    }
    fn supports_vt(&self) -> bool {
        false
    }
    fn read_surface(&mut self, _: Duration) -> Result<CaptureRead<Surface>, String> {
        Ok(CaptureRead::Idle)
    }
    fn captured_display_ticks(&self) -> Option<u64> {
        None
    }
    fn captured_callback_ticks(&self) -> Option<u64> {
        None
    }
    fn enable_capture_wake(&mut self, _: bool) -> Option<native::CaptureWake> {
        None
    }
    fn encode_with_frame_check<T>(&self, encode: impl FnOnce() -> T) -> Result<T, String> {
        Ok(encode())
    }
    fn set_control_cursor_hidden(&self, _: bool) {}
    fn supports_capture_formats(&self) -> bool {
        false
    }
    fn refresh(&mut self) {}
    fn configure_capture(&mut self, _: u32, _: CaptureFormat, _: bool) -> Result<(), String> {
        Ok(())
    }
    type Input: InputSink;

    fn dimensions(&self) -> (u16, u16);
    fn input(&self) -> Self::Input;
    fn modes(&self) -> Vec<crate::display::Resolution> {
        let (w, h) = self.dimensions();
        vec![crate::display::Resolution(w, h)]
    }
    fn resize(&mut self, _: crate::display::Resolution) -> Result<(), String> {
        Err("Fixed capture size".into())
    }
    /// The tightly packed BGRA destination always matches dimensions().
    fn read(&mut self, pixels: &mut [u8]) -> Result<CaptureRead<()>, String>;
}

fn publish_display(
    writer: &Mutex<rcremote::net::ConnWriter>,
    desktop: &impl Desktop,
    epoch: u32,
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
    let modes = crate::display::DisplayModes {
        monitor: 0,
        modes: desktop.modes(),
    };
    let mut writer = writer.lock().unwrap();
    writer
        .send(&Frame::new(MsgType::ScreenInfo, epoch, screen.finish()))
        .and_then(|_| writer.send(&Frame::new(MsgType::DisplayModes, epoch, modes.encode())))
        .map_err(|err| err.to_string())
}

fn stream<D: Desktop>(
    conn: Conn,
    open: impl FnOnce() -> Result<D, String>,
    attempt: &ConnectAttempt,
    authorized: fn() -> bool,
    quality: &SessionQuality,
) -> Result<(), String> {
    let direct = conn.kind == TransportKind::Direct;
    let (reader, writer) = conn.into_split();
    let video = writer.video_sender().ok_or("QUIC video is unavailable")?;
    #[cfg(test)]
    let video = if !direct && std::env::var_os("RCR_LATENCY_RELAY_PREDICTION_PRIORITY").is_some() {
        eprintln!("Mac relay HEVC prediction priority enabled");
        video.with_deferred_hevc_predictions()
    } else {
        video
    };
    let writer = Mutex::new(writer);
    let (ready_tx, ready_rx) = mpsc::channel::<(Arc<Controls>, D::Input)>();
    thread::scope(|scope| {
        let controls = scope.spawn(|| {
            if let Some((reader, pending, (state, input))) =
                control::wait_for_desktop(reader, &writer, attempt, ready_rx)
            {
                receive_controls(reader, pending, &writer, &state, attempt, input, authorized);
            }
        });
        let mut desktop = open();
        let result = match &mut desktop {
            Ok(desktop) => stream_desktop(desktop, direct, &writer, &video, attempt, quality, ready_tx),
            Err(_) => {
                drop(ready_tx);
                Ok(())
            }
        };
        writer.lock().unwrap().shutdown();
        let _ = controls.join();
        // Let the input sink release held keys while the capture is still alive.
        drop(desktop?);
        result
    })
}

fn stream_desktop<D: Desktop>(
    desktop: &mut D,
    direct: bool,
    writer: &Mutex<ConnWriter>,
    video: &quic::video::Sender,
    attempt: &ConnectAttempt,
    quality: &SessionQuality,
    ready: mpsc::Sender<(Arc<Controls>, D::Input)>,
) -> Result<(), String> {
    if attempt.is_cancelled() {
        return Ok(());
    }
    let (width, height) = desktop.dimensions();
    publish_display(writer, desktop, 1)?;
    let encoder = Encoder::new(width, height);
    let state = Arc::new(Controls {
        direct,
        capture_wake: desktop.enable_capture_wake(direct),
        #[cfg(test)]
        input_measurement: desktop.input_measurement(),
        vt: desktop.supports_vt() && vt::supports_h264(),
        hevc: desktop.supports_vt() && vt::supports_hevc(),
        kbps: quality.initial_kbps.min(1_000_000).into(),
        quality: quality.clone(),
        ..Controls::default()
    });
    control::announce(writer, rcremote::proto::VIDEO_CODEC_LOSSLESS)?;
    if direct {
        control::announce(writer, rcremote::proto::VIDEO_CODEC_RAW)?;
    }
    if state.hevc {
        control::announce(writer, rcremote::proto::VIDEO_CODEC_HEVC)?;
    }
    if state.vt {
        control::announce(writer, rcremote::proto::VIDEO_CODEC_H264)?;
    }
    desktop.set_control_cursor_hidden(true);
    let result = (|| {
        ready.send((Arc::clone(&state), desktop.input()))
            .map_err(|_| "Control connection closed during Mac desktop startup".to_owned())?;
        let codecs = state.full_chroma_codecs();
        if state.done.load(Ordering::Acquire) || attempt.is_cancelled() {
            return Ok(());
        }
        for codec in control::FULL_CHROMA_CODECS {
            if codecs & (1 << codec) != 0 {
                control::announce(writer, codec)?;
            }
        }
        encoder.run(video, desktop, &state, attempt, writer)
    })();
    state.done.store(true, Ordering::Release);
    desktop.set_control_cursor_hidden(false);
    result
}
