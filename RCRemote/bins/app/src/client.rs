//! 主控的输入发送与接收解码独立运行，绘制只取最新的完整画布。

use crate::clip_sync::ClipboardSync;
use crate::telemetry::Timing;
use crate::transfer::{self, DOWNLOAD_FLAG};
use rcremote::assembler::{FrameAssembler, MAX_FRAME_BYTES};
use rcremote::codec::{self, FrameBegin, TileDesc};
use rcremote::filetx::RecvState;
use rcremote::net::{Conn, ConnWriter};
use rcremote::proto::*;
use rcremote::transport::ConnectAttempt;
use rcremote::util;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub struct FrameInfo {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub data: Arc<Vec<u8>>,
    pub monitor: u8,
    pub true_color: bool,
    pub session: u64,
    pub frame_id: u32,
    pub ready_at: Instant,
}

pub type LatestFrame = Arc<Mutex<Option<Arc<FrameInfo>>>>;

pub enum NetEvent {
    Connected(rcremote::transport::TransportKind),
    Connecting(String),
    DisplayModes(crate::display::DisplayModes),
    ConnectionFailed(String),
    ScreenInfo {
        w: u32,
        h: u32,
        monitor: u8,
        monitors: usize,
    },
    Frame(LatestFrame),
    Disconnected(String),
    Error(String),
    FileStatus {
        session: u64,
        message: String,
    },
    SharedFiles {
        session: u64,
        files: Vec<(String, u64)>,
    },
    AudioFailed {
        session: u64,
        id: u32,
        message: &'static str,
    },
    Stat {
        fps: u32,
        kbps: u32,
        rtt: Option<u32>,
    },
    ServerStat {
        fps: u32,
        kbps: u32,
        limited: bool,
        dropped: u64,
    },
}

struct Outgoing {
    kind: MsgType,
    seq: u32,
    payload: Vec<u8>,
    queued: Instant,
    flushed: Option<SyncSender<()>>,
}

fn queue_message(queue: &mut VecDeque<Outgoing>, message: Outgoing) -> bool {
    if message.kind == MsgType::MouseMove
        && queue
            .back()
            .is_some_and(|last| last.kind == MsgType::MouseMove)
    {
        *queue.back_mut().unwrap() = message;
        true
    } else {
        queue.push_back(message);
        false
    }
}

#[derive(Default)]
struct Outbox {
    queue: Mutex<VecDeque<Outgoing>>,
    ready: Condvar,
    closed: AtomicBool,
    merged: AtomicU64,
    sent: Mutex<Timing>,
}

impl Outbox {
    fn send(&self, kind: MsgType, payload: Vec<u8>) {
        self.send_tagged(kind, 0, payload);
    }

    fn send_tagged(&self, kind: MsgType, seq: u32, payload: Vec<u8>) {
        self.enqueue(kind, seq, payload, None);
    }

    fn enqueue(&self, kind: MsgType, seq: u32, payload: Vec<u8>, flushed: Option<SyncSender<()>>) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let mut queue = self.queue.lock().unwrap();
        if self.closed.load(Ordering::Relaxed) {
            return;
        }
        let queued = Instant::now();
        if queue_message(
            &mut queue,
            Outgoing {
                kind,
                seq,
                payload,
                queued,
                flushed,
            },
        ) {
            self.merged.fetch_add(1, Ordering::Relaxed);
        }
        self.ready.notify_one();
    }

    fn write_bulk(&self, kind: MsgType, seq: u32, payload: Vec<u8>) -> Result<(), String> {
        let (flushed_tx, flushed_rx) = mpsc::sync_channel(1);
        self.enqueue(kind, seq, payload, Some(flushed_tx));
        flushed_rx
            .recv_timeout(Duration::from_secs(9))
            .map_err(|_| "发送文件的连接已中断".into())
    }

    fn close(&self) {
        let mut queue = self.queue.lock().unwrap();
        self.closed.store(true, Ordering::Release);
        queue.clear();
        self.ready.notify_one();
    }

    fn write(&self, mut writer: ConnWriter) -> Result<(), String> {
        let result = loop {
            let queue = self.queue.lock().unwrap();
            let mut queue = self
                .ready
                .wait_while(queue, |q| {
                    q.is_empty() && !self.closed.load(Ordering::Acquire)
                })
                .unwrap();
            if self.closed.load(Ordering::Acquire) {
                break Ok(());
            }
            let message = queue.pop_front().unwrap();
            drop(queue);
            let mut seq = message.seq;
            if message.kind == MsgType::Ping {
                seq = u32::from_le_bytes(message.payload[..4].try_into().unwrap());
            }
            let elapsed = message.queued.elapsed();
            if let Err(error) = writer.send(&Frame::new(message.kind, seq, message.payload)) {
                break Err(error.to_string());
            }
            if let Some(flushed) = message.flushed {
                let _ = flushed.send(());
            }
            if message.kind == MsgType::Disconnect {
                break Ok(());
            }
            if matches!(
                message.kind,
                MsgType::MouseMove | MsgType::MouseButton | MsgType::MouseWheel | MsgType::KeyEvent
            ) {
                self.sent.lock().unwrap().record(elapsed);
            }
        };
        writer.shutdown();
        result
    }
}

#[derive(Default)]
struct Transfers {
    replies: Mutex<Option<(u32, Sender<crate::transfer::Reply>)>>,
    download: Mutex<Option<IncomingFile>>,
    next: AtomicU32,
    cancel: AtomicBool,
}

impl Transfers {
    fn next_id(&self) -> u32 {
        self.next.fetch_add(1, Ordering::Relaxed) % (DOWNLOAD_FLAG - 1) + 1
    }
}

struct IncomingFile {
    id: u32,
    name: String,
    recv: RecvState,
    last: Instant,
    size: Option<u64>,
    received: u64,
    percent: u64,
}

struct Playback {
    id: u32,
    running: Arc<AtomicBool>,
    packets: SyncSender<Vec<u8>>,
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Release);
    }
}

pub struct ClientHandle {
    out: Arc<Outbox>,
    pending: Arc<ConnectAttempt>,
    disconnecting: Arc<AtomicBool>,
    clipboard: Arc<Mutex<ClipboardSync>>,
    transfers: Arc<Transfers>,
    audio: Arc<Mutex<Option<Playback>>>,
    #[cfg(windows)]
    audio_id: AtomicU32,
    events: Sender<NetEvent>,
    pub session: u64,
}

impl ClientHandle {
    fn send(&self, kind: MsgType, payload: Vec<u8>) {
        self.out.send(kind, payload);
    }

    pub fn send_mouse_move(&self, x: i32, y: i32) {
        let mut w = Writer::new();
        w.i32(x).i32(y);
        self.send(MsgType::MouseMove, w.finish());
    }

    pub fn send_mouse_button(&self, b: u8, down: bool) {
        let mut w = Writer::new();
        w.u8(b).u8(u8::from(down));
        self.send(MsgType::MouseButton, w.finish());
    }

    pub fn send_wheel(&self, delta: i16, horizontal: bool) {
        let mut w = Writer::new();
        w.i16(delta).u8(u8::from(horizontal));
        self.send(MsgType::MouseWheel, w.finish());
    }

    pub fn send_key(&self, vk: u16, down: bool) {
        if down && matches!(vk, 0x56 | 0x2D) {
            flush_clipboard(&self.out, &self.clipboard, true);
        }
        let mut w = Writer::new();
        w.u8(0).u16(vk).u8(u8::from(down));
        self.send(MsgType::KeyEvent, w.finish());
    }

    pub fn send_text(&self, units: &[u16]) {
        let mut w = Writer::new();
        w.u8(1).u32((units.len() * 2) as u32);
        for &unit in units {
            w.u16(unit);
        }
        self.send(MsgType::KeyEvent, w.finish());
    }

    pub fn set_quality(
        &self,
        quality: u32,
        fps: u32,
        kbps: u32,
        true_color: bool,
        lock_after_disconnect: bool,
    ) {
        let mut w = Writer::new();
        w.u32(quality)
            .u32(fps)
            .u32(kbps)
            .u8(u8::from(true_color))
            .u8(u8::from(lock_after_disconnect));
        rcremote::info!(
            "[client:{:016x}] settings target_fps={fps} bitrate_kbps={kbps} true_color={true_color}",
            self.session
        );
        self.send(MsgType::SetQuality, w.finish());
    }

    pub fn select_monitor(&self, idx: u8) {
        self.send(MsgType::SelectMonitor, vec![idx]);
    }

    pub fn set_display_mode(&self, monitor: u8, resolution: crate::display::Resolution) {
        let mut writer = Writer::new();
        writer.u8(monitor);
        resolution.write(&mut writer);
        self.send(MsgType::SetDisplayMode, writer.finish());
    }

    pub fn request_keyframe(&self) {
        self.send(MsgType::RequestKeyFrame, Vec::new());
    }

    pub fn set_clipboard_sync(&self, enabled: bool) {
        let mut clipboard = self.clipboard.lock().unwrap();
        clipboard.set_enabled(enabled);
        self.send(MsgType::ClipboardMode, vec![u8::from(enabled)]);
    }

    #[cfg(windows)]
    pub fn set_audio(&self, enabled: bool) {
        let id = self
            .audio_id
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        let mut audio = self.audio.lock().unwrap();
        *audio = enabled.then(|| {
            let (packets, rx) = mpsc::sync_channel(4);
            let running = Arc::new(AtomicBool::new(true));
            let worker = running.clone();
            let events = self.events.clone();
            let session = self.session;
            std::thread::spawn(move || {
                if let Err(error) = crate::audio::play(&worker, rx) {
                    rcremote::warn2!("[client] audio_playback_error {error}");
                    if worker.load(Ordering::Acquire) {
                        emit(
                            &events,
                            NetEvent::AudioFailed {
                                session,
                                id,
                                message: "本机无法播放远端声音",
                            },
                        );
                    }
                }
            });
            Playback {
                id,
                running,
                packets,
            }
        });
        self.out
            .send_tagged(MsgType::AudioMode, id, vec![u8::from(enabled)]);
    }

    #[cfg(windows)]
    pub fn audio_failed(&self, id: u32) -> bool {
        if self.audio_id.load(Ordering::Relaxed) == id {
            self.set_audio(false);
            true
        } else {
            false
        }
    }

    pub fn transferring(&self) -> bool {
        self.transfers.replies.lock().unwrap().is_some()
            || self.transfers.download.lock().unwrap().is_some()
    }

    pub fn cancel_files(&self) {
        self.transfers.cancel.store(true, Ordering::Release);
        if let Some(job) = self.transfers.download.lock().unwrap().take() {
            self.out
                .send_tagged(MsgType::FileCancel, job.id, Vec::new());
            self.file_status("文件下载已取消".into());
        }
    }

    pub fn query_shared_files(&self) {
        self.send(MsgType::FileQuery, Vec::new());
    }

    pub fn download_file(&self, name: String) -> bool {
        if self.transferring() {
            return false;
        }
        let id = self.transfers.next_id() | DOWNLOAD_FLAG;
        let mut download = self.transfers.download.lock().unwrap();
        *download = Some(IncomingFile {
            id,
            name: name.clone(),
            recv: RecvState::new(crate::paths::received_dir()),
            last: Instant::now(),
            size: None,
            received: 0,
            percent: 0,
        });
        self.out
            .send_tagged(MsgType::FileRequest, id, name.into_bytes());
        true
    }

    fn file_status(&self, message: String) {
        emit(
            &self.events,
            NetEvent::FileStatus {
                session: self.session,
                message,
            },
        );
    }

    pub fn send_files(&self, paths: Vec<PathBuf>) -> bool {
        if paths.is_empty() || self.transferring() {
            return false;
        }
        let (replies_tx, replies_rx) = mpsc::channel();
        let mut replies = self.transfers.replies.lock().unwrap();
        if replies.is_some() {
            return false;
        }
        self.transfers.cancel.store(false, Ordering::Release);
        let id = self.transfers.next_id();
        *replies = Some((id, replies_tx));
        let transfers = self.transfers.clone();
        let out = self.out.clone();
        let events = self.events.clone();
        let session = self.session;
        std::thread::spawn(move || {
            let message = crate::transfer::run(
                paths,
                |kind, payload| out.write_bulk(kind, id, payload),
                replies_rx,
                || out.send_tagged(MsgType::FileCancel, id, Vec::new()),
                &transfers.cancel,
                |message| emit(&events, NetEvent::FileStatus { session, message }),
            );
            *transfers.replies.lock().unwrap() = None;
            emit(&events, NetEvent::FileStatus { session, message });
        });
        true
    }

    pub fn disconnect(&self) {
        if !self.disconnecting.swap(true, Ordering::AcqRel) {
            self.cancel_files();
            self.send(MsgType::Disconnect, Vec::new());
        }
    }

    pub fn cancel_connection(&self) {
        self.pending.cancel();
    }
}

static WAKE: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

pub fn set_event_wake(wake: fn()) {
    let _ = WAKE.set(wake);
}

fn emit(tx: &Sender<NetEvent>, event: NetEvent) {
    if tx.send(event).is_ok() {
        if let Some(wake) = WAKE.get() {
            wake();
        }
    }
}

pub fn start(addr: String, token: String, encrypt: bool, events: Sender<NetEvent>) -> ClientHandle {
    static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);
    let session = NEXT_SESSION.fetch_add(1, Ordering::Relaxed);
    let handle_events = events.clone();
    let transfers = Arc::new(Transfers::default());
    let worker_transfers = transfers.clone();
    let out = Arc::new(Outbox::default());
    let pending = Arc::new(ConnectAttempt::default());
    let disconnecting = Arc::new(AtomicBool::new(false));
    let clipboard = Arc::new(Mutex::new(ClipboardSync::new(false)));
    let worker_clipboard = clipboard.clone();
    let audio = Arc::new(Mutex::new(None));
    let worker_audio = audio.clone();
    let worker_out = out.clone();
    let worker_disconnect = disconnecting.clone();
    let worker_pending = pending.clone();
    std::thread::spawn(move || {
        let connection = connect(&addr, &token, encrypt, &events, &worker_pending);
        if worker_pending.is_cancelled() {
            worker_out.close();
            return;
        }
        let event = match connection {
            Ok(conn) => {
                emit(&events, NetEvent::Connected(conn.kind));
                NetEvent::Disconnected(receive(
                    conn,
                    session,
                    worker_out,
                    &worker_disconnect,
                    &events,
                    &worker_clipboard,
                    &worker_transfers,
                    &worker_audio,
                ))
            }
            Err(error) => {
                worker_out.close();
                NetEvent::ConnectionFailed(error)
            }
        };
        worker_pending.finish();
        emit(&events, event);
    });
    ClientHandle {
        out,
        pending,
        disconnecting,
        clipboard,
        transfers,
        events: handle_events,
        session,
        audio,
        #[cfg(windows)]
        audio_id: AtomicU32::new(0),
    }
}

fn connect(
    addr: &str,
    token: &str,
    encrypt: bool,
    events: &Sender<NetEvent>,
    pending: &ConnectAttempt,
) -> Result<Conn, String> {
    let start = Instant::now();
    let endpoints = build_endpoints(addr)?;
    let mut attempts = 0;
    let mut last_error = None;
    let mut transport = None;
    for endpoint in &endpoints {
        if pending.is_cancelled() {
            return Err("已取消连接".into());
        }
        attempts += 1;
        let mode = match endpoint {
            rcremote::transport::Endpoint::Direct(_) => "直连",
            rcremote::transport::Endpoint::Relay { .. }
            | rcremote::transport::Endpoint::PrivateRelay { .. } => "中继",
        };
        let attempt_start = Instant::now();
        emit(events, NetEvent::Connecting(format!("正在尝试{mode}")));
        let timeout = if endpoints.len() > 1 && attempts == 1 {
            Duration::from_millis(700)
        } else {
            Duration::from_secs(8)
        };
        match endpoint.connect(timeout, false, Some(pending)) {
            Ok(connected) => {
                transport = Some(connected);
                break;
            }
            Err(error) => {
                rcremote::warn2!(
                    "[client] route_failed attempt={attempts} mode={mode} elapsed_ms={}",
                    attempt_start.elapsed().as_millis()
                );
                last_error = Some(error);
            }
        }
    }
    let transport =
        transport.ok_or_else(|| last_error.unwrap_or_else(|| "无可用连接方式".into()))?;
    let transport_ms = start.elapsed().as_millis();
    let mut conn = Conn::new(transport).map_err(|e| e.to_string())?;
    let auth = Instant::now();
    let version =
        match rcremote::session::authenticate_client(&mut conn, "RCRemote", token, encrypt) {
            Ok(version) => version,
            Err(error) => {
                rcremote::warn2!(
                    "[client] authentication_failed elapsed_ms={}",
                    auth.elapsed().as_millis()
                );
                return Err(error);
            }
        };
    let version = version
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || ".-".contains(*c))
        .take(24)
        .collect::<String>();
    rcremote::info!("[client:{:016x}] connected transport={:?} host_version={version} encrypted={encrypt} attempts={attempts} transport_ms={transport_ms} auth_ms={}",
        conn.session_id, conn.kind, auth.elapsed().as_millis());
    Ok(conn)
}

#[derive(Default)]
struct ReceiveWindow {
    assembly: Timing,
    decode: Timing,
    bytes: u64,
    replaced_frames: u64,
    invalid: u64,
}

struct IncomingFrame {
    begin: FrameBegin,
    at: Instant,
    chunks: usize,
}

fn flush_clipboard(out: &Outbox, clipboard: &Mutex<ClipboardSync>, flush: bool) {
    let mut clipboard = clipboard.lock().unwrap();
    if let Some(data) = clipboard.poll(flush) {
        out.send(MsgType::ClipboardSync, data);
    }
}

fn receive(
    conn: Conn,
    event_session: u64,
    out: Arc<Outbox>,
    disconnecting: &AtomicBool,
    events: &Sender<NetEvent>,
    clipboard: &Mutex<ClipboardSync>,
    transfers: &Transfers,
    audio: &Mutex<Option<Playback>>,
) -> String {
    let session = conn.session_id;
    let (mut reader, writer) = conn.into_split();
    let tx = out.clone();
    let write_thread = std::thread::spawn(move || tx.write(writer));
    let start = Instant::now();
    let mut current: Option<IncomingFrame> = None;
    let mut tiles = Vec::<TileDesc>::new();
    let mut payload = Vec::new();
    let mut assembler = FrameAssembler::new();
    let mut latest = LatestFrame::default();
    let mut last_rx = start;
    let mut report = start;
    let mut ping = None;
    let mut last_ping = start - Duration::from_secs(2);
    let mut ping_seq = 0u32;
    let mut rtt = None;
    let mut last_recovery = start - Duration::from_secs(1);
    let mut window = ReceiveWindow::default();
    let mut total_frames = 0u64;

    let mut reason = loop {
        if util::is_shutdown() {
            break "程序退出".into();
        }
        if last_ping.elapsed() >= Duration::from_secs(2) {
            last_ping = Instant::now();
            ping_seq = ping_seq.wrapping_add(1);
            ping = Some((ping_seq, last_ping));
            out.send(MsgType::Ping, u64::from(ping_seq).to_le_bytes().to_vec());
        }
        flush_clipboard(&out, clipboard, false);
        {
            let mut download = transfers.download.lock().unwrap();
            if download
                .as_ref()
                .is_some_and(|job| job.last.elapsed() >= Duration::from_secs(60))
            {
                let job = download.take().unwrap();
                out.send_tagged(MsgType::FileCancel, job.id, Vec::new());
                emit(
                    events,
                    NetEvent::FileStatus {
                        session: event_session,
                        message: "文件下载超时".into(),
                    },
                );
            }
        }
        if report.elapsed() >= Duration::from_secs(2) {
            let elapsed = report.elapsed();
            let fps = (window.decode.count() as f64 / elapsed.as_secs_f64()).round() as u32;
            let kbps = (window.bytes as f64 * 0.008 / elapsed.as_secs_f64()).round() as u32;
            let input = std::mem::take(&mut *out.sent.lock().unwrap());
            let merged = out.merged.swap(0, Ordering::Relaxed);
            rcremote::info!("[client:{session:016x}] receive window_ms={} frames={} fps={fps} kbps={kbps} rtt_ms={} invalid={} replaced={} receive_ms={} decode_ms={} inputs={} merged_moves={merged} input_queue_ms={input}",
                elapsed.as_millis(), window.decode.count(), rtt.map_or("-".into(), |ms: u32| ms.to_string()),
                window.invalid, window.replaced_frames, window.assembly, window.decode, input.count());
            emit(events, NetEvent::Stat { fps, kbps, rtt });
            window = ReceiveWindow::default();
            report = Instant::now();
        }

        let f = match reader.recv() {
            Ok(Some(frame)) => {
                last_rx = Instant::now();
                frame
            }
            Ok(None) if last_rx.elapsed() > Duration::from_secs(30) => {
                break "与被控端失联（30 秒无响应）".into()
            }
            Ok(None) => continue,
            Err(error) => break error.to_string(),
        };
        let mut recover = false;
        match MsgType::from_u16(f.msg_type) {
            Some(MsgType::FrameBegin) => {
                tiles.clear();
                payload.clear();
                current = FrameBegin::decode(&f.payload)
                    .ok()
                    .map(|begin| IncomingFrame {
                        begin,
                        at: Instant::now(),
                        chunks: 0,
                    });
                recover = current.is_none();
            }
            Some(MsgType::TileDesc) => {
                if let Some(frame) = &current {
                    match TileDesc::decode(&f.payload) {
                        Ok(tile) if tiles.len() < frame.begin.tile_count as usize => {
                            tiles.push(tile)
                        }
                        _ => {
                            current = None;
                            recover = true;
                        }
                    }
                }
            }
            Some(MsgType::FrameChunk) => {
                if let Some(frame) = &mut current {
                    let mut r = Reader::new(&f.payload);
                    let fid = r.u32().ok();
                    let idx = r.u16().ok();
                    let body = r.rest();
                    if fid != Some(frame.begin.frame_id)
                        || idx.map(usize::from) != Some(frame.chunks)
                        || body.is_empty()
                        || body.len() > MAX_FRAME_BYTES - payload.len()
                    {
                        current = None;
                        recover = true;
                    } else {
                        frame.chunks += 1;
                        payload.extend_from_slice(body);
                    }
                }
            }
            Some(MsgType::FrameEnd) => {
                if let Some(frame) = current.take() {
                    let b = frame.begin;
                    window.assembly.record(frame.at.elapsed());
                    window.bytes += payload.len() as u64;
                    let started = Instant::now();
                    let result = if codec::verify_frame(&payload, b.crc) {
                        assembler.assemble(&b, &tiles, &payload)
                    } else {
                        Err("CRC mismatch".to_string())
                    };
                    match result {
                        Ok(Some(canvas)) => {
                            let ready_at = Instant::now();
                            window.decode.record(ready_at - started);
                            total_frames += 1;
                            let info = Arc::new(FrameInfo {
                                width: b.width.into(),
                                height: b.height.into(),
                                stride: assembler.width * 4,
                                data: canvas,
                                monitor: b.monitor,
                                true_color: b.fmt == codec::FMT_BGRA,
                                session,
                                frame_id: b.frame_id,
                                ready_at,
                            });
                            let replaced = latest.lock().unwrap().replace(info).is_some();
                            if replaced {
                                window.replaced_frames += 1;
                            } else {
                                emit(events, NetEvent::Frame(latest.clone()));
                            }
                        }
                        Ok(None) => recover = true,
                        Err(error) => {
                            if last_recovery.elapsed() >= Duration::from_secs(1) {
                                rcremote::warn2!(
                                    "[client:{session:016x}] frame_rejected id={} error={error}",
                                    b.frame_id
                                );
                            }
                            recover = true;
                        }
                    }
                }
            }
            Some(MsgType::DisplayModes) => {
                if let Ok(modes) = crate::display::DisplayModes::read(&f.payload) {
                    emit(events, NetEvent::DisplayModes(modes));
                }
            }
            Some(MsgType::ScreenInfo) => {
                let mut r = Reader::new(&f.payload);
                if let (Ok(w), Ok(h), Ok(_), Ok(monitor)) = (r.u16(), r.u16(), r.u8(), r.u16()) {
                    *latest.lock().unwrap() = None;
                    latest = LatestFrame::default();
                    assembler = FrameAssembler::new();
                    let monitors = r.u8().unwrap_or(1) as usize;
                    rcremote::info!("[client:{session:016x}] screen monitor={monitor} count={monitors} size={w}x{h}");
                    emit(
                        events,
                        NetEvent::ScreenInfo {
                            w: w.into(),
                            h: h.into(),
                            monitor: monitor as u8,
                            monitors,
                        },
                    );
                }
            }
            Some(MsgType::Pong) => {
                if let Some((seq, sent)) = ping {
                    if seq == f.seq {
                        rtt = Some(sent.elapsed().as_millis() as u32);
                        ping = None;
                    }
                }
            }
            Some(MsgType::Ping) => out.send(MsgType::Pong, util::now_ms().to_le_bytes().to_vec()),
            Some(MsgType::AudioData) => {
                let audio = audio.lock().unwrap();
                if let Some(selected) = audio.as_ref().filter(|selected| selected.id == f.seq) {
                    if f.payload.len() <= 128 * 1024 + 4 {
                        let _ = selected.packets.try_send(f.payload);
                    }
                }
            }
            Some(MsgType::AudioMode) if f.payload == [0] => {
                emit(
                    events,
                    NetEvent::AudioFailed {
                        session: event_session,
                        id: f.seq,
                        message: "被控端无法捕获系统声音",
                    },
                );
            }
            Some(MsgType::FileList) => {
                if let Some(files) = transfer::decode_list(&f.payload) {
                    emit(
                        events,
                        NetEvent::SharedFiles {
                            session: event_session,
                            files,
                        },
                    );
                }
            }
            Some(
                kind @ (MsgType::FileOffer
                | MsgType::FileChunk
                | MsgType::FileDone
                | MsgType::FileResult),
            ) if f.seq & DOWNLOAD_FLAG != 0 => {
                if let Some(message) = download_frame(&transfers.download, &out, kind, f) {
                    emit(
                        events,
                        NetEvent::FileStatus {
                            session: event_session,
                            message,
                        },
                    );
                }
            }
            Some(kind @ (MsgType::FileAccept | MsgType::FileResult)) => {
                if let Some((id, tx)) = &*transfers.replies.lock().unwrap() {
                    if *id == f.seq {
                        let _ = tx.send(crate::transfer::reply(kind, &f.payload));
                    }
                }
            }
            Some(MsgType::ClipboardSync) => clipboard.lock().unwrap().receive(&f.payload),
            Some(MsgType::Stat) => {
                let mut r = Reader::new(&f.payload);
                if let (Ok(_), Ok(_), Ok(fps), Ok(kbps)) = (r.u64(), r.u64(), r.u32(), r.u32()) {
                    let limited = r.u8().unwrap_or(0) == 1;
                    let dropped = r.u64().unwrap_or(0);
                    emit(
                        events,
                        NetEvent::ServerStat {
                            fps,
                            kbps,
                            limited,
                            dropped,
                        },
                    );
                }
            }
            Some(MsgType::Error) => {
                if let Ok(message) = Reader::new(&f.payload).str() {
                    emit(events, NetEvent::Error(message));
                }
            }
            Some(MsgType::Disconnect) => break "被控端主动断开".into(),
            _ => {}
        }
        if recover {
            window.invalid += 1;
            assembler = FrameAssembler::new();
            if last_recovery.elapsed() >= Duration::from_secs(1) {
                last_recovery = Instant::now();
                out.send(MsgType::RequestKeyFrame, Vec::new());
            }
        }
    };

    transfers.cancel.store(true, Ordering::Release);
    transfers.download.lock().unwrap().take();
    audio.lock().unwrap().take();
    out.close();
    reader.shutdown();
    let write_result = write_thread.join();
    if disconnecting.load(Ordering::Acquire) {
        reason = "主控端主动断开".into();
    } else if let Ok(Err(error)) = write_result {
        reason = error;
    }
    rcremote::info!(
        "[client:{session:016x}] disconnected seconds={:.1} frames={total_frames} reason={reason}",
        start.elapsed().as_secs_f64()
    );
    reason
}

fn download_frame(
    active: &Mutex<Option<IncomingFile>>,
    out: &Outbox,
    kind: MsgType,
    frame: Frame,
) -> Option<String> {
    let mut active = active.lock().unwrap();
    let file = active.as_mut().filter(|job| job.id == frame.seq)?;
    file.last = Instant::now();
    let id = file.id;
    match kind {
        MsgType::FileOffer if file.size.is_none() => {
            let offered = Reader::new(&frame.payload).str().ok();
            let size = if offered.as_deref() == Some(file.name.as_str()) {
                file.recv.begin(&frame.payload).ok().map(|(_, size)| size)
            } else {
                None
            };
            let message = if let Some(size) = size {
                file.size = Some(size);
                "正在下载文件  /  0%"
            } else {
                active.take();
                "无法保存下载文件，请检查接收文件夹是否存在同名文件"
            };
            out.send_tagged(
                MsgType::FileAccept,
                id,
                transfer::response(size.is_some(), message, true),
            );
            Some(message.into())
        }
        MsgType::FileChunk => {
            if let Ok(bytes) = file.recv.write_chunk(&frame.payload) {
                file.received += bytes as u64;
                let percent = file.received.saturating_mul(100) / file.size.unwrap_or(0).max(1);
                if percent == file.percent {
                    return None;
                }
                file.percent = percent;
                Some(format!("正在下载文件  /  {percent}%"))
            } else {
                active.take();
                out.send_tagged(
                    MsgType::FileResult,
                    id,
                    transfer::response(false, "本机文件写入失败", false),
                );
                Some("本机文件写入失败".into())
            }
        }
        MsgType::FileDone => {
            let saved = file.recv.finish(&frame.payload).is_ok();
            active.take();
            let message = if saved {
                "文件已保存到本机接收文件夹"
            } else {
                "下载文件校验失败"
            };
            out.send_tagged(
                MsgType::FileResult,
                id,
                transfer::response(saved, message, false),
            );
            Some(message.into())
        }
        MsgType::FileResult => {
            let transfer::Reply::Failed(error) = transfer::reply(kind, &frame.payload) else {
                return None;
            };
            active.take();
            Some(error)
        }
        _ => None,
    }
}

/// 解析中继和直连地址；格式有误时不悄悄退成另一个目标。
/// 中继或手工地址需要在地址后明确提供令牌；两者分开传给网络层。
pub fn parse_target(input: &str) -> Result<(String, String), String> {
    let raw = input.trim();
    if raw.starts_with("rcr-relay://") || raw.starts_with("relay://") || raw.starts_with("auto://")
    {
        let mut words = raw.split_whitespace();
        let addr = words.next().unwrap();
        let token = words.next().ok_or("在中继地址后输入空格和连接令牌")?;
        if words.next().is_some() {
            return Err("连接令牌不能含空格".into());
        }
        build_endpoints(addr)?;
        if addr.starts_with("rcr-relay://") && !rcremote::relay::valid_secret(token) {
            return Err("中继连接码不完整，请重新复制".into());
        }
        return Ok((addr.into(), token.into()));
    }
    if let Some((addr, token)) = raw.split_once(char::is_whitespace) {
        let dst = rcremote::conncode::decode(addr)?;
        let token = token.trim();
        if !dst.plain_addr || token.is_empty() || token.contains(char::is_whitespace) {
            return Err("请输入连接码，或输入 地址:端口 令牌".into());
        }
        return Ok((format!("{}:{}", dst.host, dst.port), token.into()));
    }
    let info = rcremote::conncode::decode(raw)?;
    if info.plain_addr {
        return Err("仅输入地址不能鉴权；请在地址后加空格和令牌".into());
    }
    let addr = if info.host.is_empty() {
        "127.0.0.1:9000".into()
    } else {
        format!("{}:{}", info.host, info.port)
    };
    Ok((addr, info.token))
}

pub(crate) fn build_endpoints(addr: &str) -> Result<Vec<rcremote::transport::Endpoint>, String> {
    use rcremote::transport::Endpoint;
    let relay = |a: &str, room: &str| {
        if a.is_empty() || room.is_empty() || room.len() > 63 || room.contains('/') {
            return Err("中继格式：relay://地址:端口/房间 令牌".to_string());
        }
        Ok(Endpoint::Relay {
            addr: a.into(),
            room: room.into(),
        })
    };
    if let Some(rest) = addr.strip_prefix("rcr-relay://") {
        let (address, room) = rest.split_once('/').ok_or("中继连接码不完整")?;
        rcremote::relay::validate_address(address)?;
        if !rcremote::relay::valid_secret(room) {
            return Err("中继连接码不完整，请重新复制".into());
        }
        return Ok(vec![Endpoint::PrivateRelay {
            addr: address.into(),
            room: room.into(),
        }]);
    }
    if let Some(rest) = addr.strip_prefix("relay://") {
        if let Some((a, room)) = rest.split_once('/') {
            return Ok(vec![relay(a, room)?]);
        }
        return Err("中继格式：relay://地址:端口/房间 令牌".into());
    }
    if let Some(rest) = addr.strip_prefix("auto://") {
        let parts: Vec<_> = rest.split('/').collect();
        if let [a, room, direct] = parts.as_slice() {
            if !direct.is_empty() {
                return Ok(vec![Endpoint::Direct((*direct).into()), relay(a, room)?]);
            }
        }
        return Err("自动格式：auto://中继地址:端口/房间/直连地址:端口 令牌".into());
    }
    Ok(vec![Endpoint::Direct(addr.into())])
}

#[cfg(test)]
mod tests {
    use super::{start, Conn, Duration, Instant, MsgType, Mutex, NetEvent, Ordering};
    use rcremote::session::authenticate_host;
    use rcremote::transport::DirectTransport;
    use std::io::Read;
    use std::{net::TcpListener, sync::mpsc};

    #[test]
    fn local_disconnect_completes_while_peer_remains_open() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let token = "LOCAL-TEST-TOKEN";
        let (events_tx, events_rx) = mpsc::channel();
        let handle = start(addr.to_string(), token.into(), true, events_tx);
        let (stream, peer) = listener.accept().unwrap();
        let transport = DirectTransport::from_stream(stream, peer).unwrap();
        let mut host = Conn::new(Box::new(transport)).unwrap();
        authenticate_host(&mut host, &Mutex::new(token.into()), true).unwrap();
        let timeout = Duration::from_secs(5);
        let deadline = Instant::now() + timeout;
        loop {
            match events_rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap()
            {
                NetEvent::Connected(_) => break,
                NetEvent::Connecting(_) => {}
                _ => panic!("expected connection to finish"),
            }
        }
        let ping = host.recv_timeout(timeout).unwrap().unwrap();
        assert_eq!(ping.msg_type, MsgType::Ping as u16);

        let text: Vec<_> = "你好𠮷".encode_utf16().collect();
        handle.send_text(&text);
        let input = host.recv_timeout(timeout).unwrap().unwrap();
        assert_eq!(input.msg_type, MsgType::KeyEvent as u16);
        let mut payload = super::Reader::new(&input.payload);
        assert_eq!(payload.u8().unwrap(), 1);
        assert_eq!(payload.u32().unwrap() as usize, text.len() * 2);
        for unit in text {
            assert_eq!(payload.u16().unwrap(), unit);
        }
        assert_eq!(payload.remaining(), 0);

        handle.disconnect();
        let disconnect = host.recv_timeout(timeout).unwrap().unwrap();
        assert_eq!(disconnect.msg_type, MsgType::Disconnect as u16);
        let deadline = Instant::now() + timeout;
        loop {
            match events_rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap()
            {
                NetEvent::Disconnected(_) => break,
                NetEvent::Stat { .. } => {}
                _ => panic!("expected local disconnect to finish"),
            }
        }
        assert!(handle.out.closed.load(Ordering::Acquire));
    }

    #[test]
    fn cancelling_a_pending_relay_closes_the_socket_without_connecting() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (events_tx, events_rx) = mpsc::channel();
        let handle = start(
            format!("relay://{addr}/TEST"),
            "LOCAL-TEST-TOKEN".into(),
            true,
            events_tx,
        );
        let (mut relay, _) = listener.accept().unwrap();
        relay
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut handshake = [0; 11];
        relay.read_exact(&mut handshake).unwrap();
        assert_eq!(&handshake[7..], b"TEST");
        handle.cancel_connection();
        match relay.read(&mut [0; 1]) {
            Ok(0) => {}
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
            result => panic!("relay socket still open: {result:?}"),
        }
        assert!(matches!(
            events_rx.try_recv().unwrap(),
            NetEvent::Connecting(_)
        ));
        let out = handle.out.clone();
        drop(handle);
        assert!(matches!(
            events_rx.recv_timeout(Duration::from_secs(3)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
        assert!(out.closed.load(Ordering::Acquire));
    }

    #[test]
    fn encrypted_file_session_handles_multiple_chunks_and_cancels_download() {
        use super::{transfer, Frame, Reader, RecvState, Writer};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let token = "LOCAL-TEST-TOKEN";
        let (events_tx, events_rx) = mpsc::channel();
        let handle = start(addr.to_string(), token.into(), true, events_tx);
        let (stream, peer) = listener.accept().unwrap();
        let transport = DirectTransport::from_stream(stream, peer).unwrap();
        let mut host = Conn::new(Box::new(transport)).unwrap();
        authenticate_host(&mut host, &Mutex::new(token.into()), true).unwrap();
        let timeout = Duration::from_secs(5);
        wait_event(&events_rx, timeout, |event| {
            matches!(event, NetEvent::Connected(_))
        });

        let root = std::env::temp_dir().join(format!("rcr-{}", rcremote::crypto::gen_token()));
        let name = format!("{}.bin", root.file_name().unwrap().to_string_lossy());
        std::fs::create_dir(&root).unwrap();
        let path = root.join(&name);
        let host_dest = root.join("saved");
        let content: Vec<u8> = (0..(rcremote::filetx::FILE_CHUNK * 2 + 17))
            .map(|n| (n % 249) as u8)
            .collect();
        std::fs::write(&path, &content).unwrap();
        let mut host_receiver = RecvState::new(host_dest.clone());
        let receive = |host: &mut Conn, expected: MsgType| loop {
            let frame = host.recv_timeout(timeout).unwrap().unwrap();
            if frame.msg_type == MsgType::Ping as u16 {
                continue;
            }
            assert_eq!(frame.msg_type, expected as u16);
            break frame;
        };
        assert!(handle.send_files(vec![path.clone()]));
        let offer = receive(&mut host, MsgType::FileOffer);
        host_receiver.begin(&offer.payload).unwrap();
        host.send(&Frame::new(
            MsgType::FileAccept,
            offer.seq,
            transfer::response(true, "", true),
        ))
        .unwrap();
        for _ in 0..3 {
            let chunk = receive(&mut host, MsgType::FileChunk);
            assert_eq!(chunk.seq, offer.seq);
            host_receiver.write_chunk(&chunk.payload).unwrap();
        }
        let done = receive(&mut host, MsgType::FileDone);
        let stored = host_receiver.finish(&done.payload).unwrap();
        assert_eq!(std::fs::read(&stored).unwrap(), content);
        host.send(&Frame::new(
            MsgType::FileResult,
            offer.seq,
            transfer::response(true, "", false),
        ))
        .unwrap();
        wait_event(
            &events_rx,
            timeout,
            |event| matches!(event, NetEvent::FileStatus { message, .. } if message.starts_with("已保存到远端")),
        );
        assert!(!handle.transferring());

        assert!(handle.download_file(name.clone()));
        let request = receive(&mut host, MsgType::FileRequest);
        assert_eq!(request.payload, name.as_bytes());
        host.send(&Frame::new(
            MsgType::FileOffer,
            request.seq,
            offer.payload.clone(),
        ))
        .unwrap();
        let accepted = receive(&mut host, MsgType::FileAccept);
        assert_eq!(Reader::new(&accepted.payload).u8().unwrap(), 1);
        let local = crate::paths::received_dir().join(&name);
        assert!(local.exists());
        handle.cancel_files();
        assert_eq!(receive(&mut host, MsgType::FileCancel).seq, request.seq);
        assert!(!local.exists());

        assert!(handle.download_file(name.clone()));
        let next = receive(&mut host, MsgType::FileRequest);
        assert_ne!(next.seq, request.seq);
        host.send(&Frame::new(
            MsgType::FileResult,
            request.seq,
            transfer::response(false, "stale", false),
        ))
        .unwrap();
        host.send(&Frame::new(MsgType::FileOffer, next.seq, offer.payload))
            .unwrap();
        assert_eq!(receive(&mut host, MsgType::FileAccept).seq, next.seq);
        for (index, bytes) in content.chunks(rcremote::filetx::FILE_CHUNK).enumerate() {
            let mut chunk = Writer::new();
            chunk.u32(index as u32).bytes(bytes);
            host.send(&Frame::new(MsgType::FileChunk, next.seq, chunk.finish()))
                .unwrap();
        }
        host.send(&Frame::new(MsgType::FileDone, next.seq, done.payload))
            .unwrap();
        let result = receive(&mut host, MsgType::FileResult);
        assert_eq!(result.seq, next.seq);
        assert_eq!(result.payload[0], 1);
        assert_eq!(std::fs::read(&local).unwrap(), content);
        handle.disconnect();
        assert_eq!(receive(&mut host, MsgType::Disconnect).seq, 0);
        std::fs::remove_file(local).unwrap();
        std::fs::remove_file(stored).unwrap();
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(host_dest).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    fn wait_event(
        events: &mpsc::Receiver<NetEvent>,
        timeout: Duration,
        found: impl Fn(&NetEvent) -> bool,
    ) {
        let deadline = Instant::now() + timeout;
        loop {
            let event = events
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            if found(&event) {
                return;
            }
        }
    }
}

#[cfg(test)]
mod input_tests {
    use super::*;

    #[test]
    fn only_adjacent_pointer_moves_are_merged() {
        let mut queue = VecDeque::new();
        for (index, kind) in [
            MsgType::MouseMove,
            MsgType::MouseMove,
            MsgType::MouseButton,
            MsgType::MouseMove,
            MsgType::MouseMove,
            MsgType::MouseWheel,
            MsgType::KeyEvent,
        ]
        .into_iter()
        .enumerate()
        {
            queue_message(
                &mut queue,
                Outgoing {
                    kind,
                    seq: 0,
                    payload: vec![index as u8],
                    queued: Instant::now(),
                    flushed: None,
                },
            );
        }
        assert_eq!(
            queue.iter().map(|m| m.payload[0]).collect::<Vec<_>>(),
            [1, 2, 4, 5, 6]
        );
    }
}
