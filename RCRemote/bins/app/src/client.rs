//! 主控的输入发送与接收解码独立运行，绘制只取最新的完整画布。

use crate::telemetry::Timing;
use rcremote::assembler::{FrameAssembler, MAX_FRAME_BYTES};
use rcremote::codec::{self, FrameBegin, TileDesc};
use rcremote::net::{Conn, ConnWriter};
use rcremote::proto::*;
use rcremote::util;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub struct FrameInfo {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub data: Arc<Vec<u8>>,
    pub monitor: u8,
    pub session: u64,
    pub frame_id: u32,
    pub ready_at: Instant,
}

pub type LatestFrame = Arc<Mutex<Option<Arc<FrameInfo>>>>;

pub enum NetEvent {
    Connected,
    Connecting(String),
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
    Clipboard(String),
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
    payload: Vec<u8>,
    queued: Instant,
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
                payload,
                queued,
            },
        ) {
            self.merged.fetch_add(1, Ordering::Relaxed);
        }
        self.ready.notify_one();
    }

    fn close(&self) {
        let _queue = self.queue.lock().unwrap();
        self.closed.store(true, Ordering::Release);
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
            let mut seq = 0;
            if message.kind == MsgType::Ping {
                seq = u32::from_le_bytes(message.payload[..4].try_into().unwrap());
            }
            let elapsed = message.queued.elapsed();
            if let Err(error) = writer.send(&Frame::new(message.kind, seq, message.payload)) {
                break Err(error.to_string());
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

pub struct ClientHandle {
    out: Arc<Outbox>,
    disconnecting: Arc<AtomicBool>,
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
        let mut w = Writer::new();
        w.u8(0).u16(vk).u8(u8::from(down));
        self.send(MsgType::KeyEvent, w.finish());
    }

    pub fn set_quality(&self, quality: u32, fps: u32, kbps: u32) {
        let mut w = Writer::new();
        w.u32(quality).u32(fps).u32(kbps);
        self.send(MsgType::SetQuality, w.finish());
    }

    pub fn select_monitor(&self, idx: u8) {
        self.send(MsgType::SelectMonitor, vec![idx]);
    }

    pub fn request_keyframe(&self) {
        self.send(MsgType::RequestKeyFrame, Vec::new());
    }

    pub fn send_clipboard(&self, value: &str) {
        let mut w = Writer::new();
        w.str(value);
        self.send(MsgType::ClipboardSync, w.finish());
    }

    pub fn request_clipboard(&self) {
        self.send(MsgType::ClipboardRequest, Vec::new());
    }

    pub fn ctrl_alt_del(&self) {
        self.send(MsgType::CtrlAltDel, Vec::new());
    }

    pub fn disconnect(&self) {
        if !self.disconnecting.swap(true, Ordering::AcqRel) {
            self.send(MsgType::Disconnect, Vec::new());
        }
    }
}

fn emit(tx: &Sender<NetEvent>, event: NetEvent) {
    if tx.send(event).is_ok() {
        crate::ui::post_redraw();
    }
}

pub fn start(addr: String, token: String, encrypt: bool, events: Sender<NetEvent>) -> ClientHandle {
    let out = Arc::new(Outbox::default());
    let disconnecting = Arc::new(AtomicBool::new(false));
    let worker_out = out.clone();
    let worker_disconnect = disconnecting.clone();
    std::thread::spawn(move || {
        let event = match connect(&addr, &token, encrypt, &events) {
            Ok(conn) => {
                emit(&events, NetEvent::Connected);
                NetEvent::Disconnected(receive(conn, worker_out, &worker_disconnect, &events))
            }
            Err(error) => {
                worker_out.close();
                NetEvent::ConnectionFailed(error)
            }
        };
        emit(&events, event);
    });
    ClientHandle { out, disconnecting }
}

fn connect(
    addr: &str,
    token: &str,
    encrypt: bool,
    events: &Sender<NetEvent>,
) -> Result<Conn, String> {
    let start = Instant::now();
    let endpoints = build_endpoints(addr)?;
    let mut attempts = 0;
    let mut last_error = None;
    let mut transport = None;
    for endpoint in &endpoints {
        attempts += 1;
        let mode = match endpoint {
            rcremote::transport::Endpoint::Direct(_) => "直连",
            rcremote::transport::Endpoint::Relay { .. } => "中继",
        };
        let attempt_start = Instant::now();
        emit(events, NetEvent::Connecting(format!("正在尝试{mode}")));
        match rcremote::transport::connect_cascade(
            std::slice::from_ref(endpoint),
            Duration::from_secs(8),
            false,
            &|_| {},
        ) {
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

fn receive(
    conn: Conn,
    out: Arc<Outbox>,
    disconnecting: &AtomicBool,
    events: &Sender<NetEvent>,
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
    let mut last_clip_req = start;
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
        if last_clip_req.elapsed() >= Duration::from_secs(20) {
            last_clip_req = Instant::now();
            out.send(MsgType::ClipboardRequest, Vec::new());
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
            Some(MsgType::ClipboardSync) => {
                if let Ok(value) = Reader::new(&f.payload).str() {
                    emit(events, NetEvent::Clipboard(value));
                }
            }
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

/// 解析中继和直连地址；格式有误时不悄悄退成另一个目标。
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
                NetEvent::Connected => break,
                NetEvent::Connecting(_) => {}
                _ => panic!("expected connection to finish"),
            }
        }
        let ping = host.recv_timeout(timeout).unwrap().unwrap();
        assert_eq!(ping.msg_type, MsgType::Ping as u16);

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
                    payload: vec![index as u8],
                    queued: Instant::now(),
                },
            );
        }
        assert_eq!(
            queue.iter().map(|m| m.payload[0]).collect::<Vec<_>>(),
            [1, 2, 4, 5, 6]
        );
    }
}
