//! 主控端网络线程：连接、鉴权、收帧、输入上行

use rcremote::assembler::FrameAssembler;
use rcremote::codec::{self, FrameBegin, TileDesc};
use rcremote::net::Conn;
use rcremote::proto::*;
use rcremote::util;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct MonitorDesc {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub primary: bool,
}

pub struct FrameInfo {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    /// 用 Arc 承载：合成器与本结构共享同一块画布，避免 4K 下每帧 33MB 拷贝
    pub data: Arc<Vec<u8>>,
    pub monitor: u8,
}

#[derive(Default)]
pub struct ConnStats {
    pub fps: AtomicU32,
    pub kbps: AtomicU32,
    pub rtt_ms: AtomicU32,
    pub total_frames: AtomicU64,
    pub total_bytes: AtomicU64,
}

pub enum NetEvent {
    Connected,
    Connecting(String),
    ConnectionFailed(String),
    ScreenInfo { w: u32, h: u32, monitor: u8, monitors: Vec<MonitorDesc> },
    Frame(Arc<FrameInfo>),
    Disconnected(String),
    Error(String),
    Clipboard(String),
    Stat { fps: u32, kbps: u32, rtt: u32 },
    /// 服务端上报的实测数据（v1.1 起）。与 Stat 分开是因为语义不同：
    /// Stat 是主控端自己数出来的接收速率，ServerStat 是对方编码侧的真实产出，
    /// 两者差距大就说明卡在网络而不是编码。
    ServerStat {
        fps: u32,
        kbps: u32,
        limited: bool,
        dropped: u64,
    },
    FileProgress { name: String, done: u64, total: u64 },
    FileDone(String),
}

pub struct ClientHandle {
    pub out: Sender<(u16, Vec<u8>)>,
    pub connected: Arc<AtomicBool>,
    pub stats: Arc<ConnStats>,
    pub screen: Arc<Mutex<(u32, u32)>>,
    pub monitors: Arc<Mutex<Vec<MonitorDesc>>>,
}

impl ClientHandle {
    pub fn send(&self, t: MsgType, payload: Vec<u8>) -> bool {
        self.out.send((t as u16, payload)).is_ok()
    }
    pub fn send_mouse_move(&self, x: i32, y: i32) {
        let mut w = Writer::new();
        w.i32(x).i32(y);
        self.send(MsgType::MouseMove, w.finish());
    }
    pub fn send_mouse_button(&self, b: u8, down: bool) {
        let mut w = Writer::new();
        w.u8(b).u8(if down { 1 } else { 0 });
        self.send(MsgType::MouseButton, w.finish());
    }
    pub fn send_wheel(&self, delta: i16) {
        let mut w = Writer::new();
        w.i16(delta).u8(0);
        self.send(MsgType::MouseWheel, w.finish());
    }
    pub fn send_key(&self, vk: u16, down: bool) {
        let mut w = Writer::new();
        w.u8(0).u16(vk).u8(if down { 1 } else { 0 });
        self.send(MsgType::KeyEvent, w.finish());
    }
    pub fn send_unicode(&self, text: &str) {
        let units: Vec<u16> = text.encode_utf16().collect();
        let mut w = Writer::new();
        w.u8(1).u16(0).u8(1);
        let mut bytes = Vec::with_capacity(units.len() * 2);
        for u in units {
            bytes.extend_from_slice(&u.to_le_bytes());
        }
        w.u32(bytes.len() as u32).bytes(&bytes);
        self.send(MsgType::KeyEvent, w.finish());
    }
    /// 下发画质 / 帧率 / 码率上限，三者一起生效
    pub fn set_quality(&self, q: u32, fps: u32, bitrate_kbps: u32) {
        let mut w = Writer::new();
        w.u32(q).u32(fps).u32(bitrate_kbps);
        self.send(MsgType::SetQuality, w.finish());
    }
    pub fn select_monitor(&self, idx: u8) {
        let mut w = Writer::new();
        w.u8(idx);
        self.send(MsgType::SelectMonitor, w.finish());
    }
    pub fn request_keyframe(&self) {
        self.send(MsgType::RequestKeyFrame, Vec::new());
    }
    pub fn send_clipboard(&self, text: &str) {
        let mut w = Writer::new();
        w.str(text);
        self.send(MsgType::ClipboardSync, w.finish());
    }
    pub fn request_clipboard(&self) {
        self.send(MsgType::ClipboardRequest, Vec::new());
    }
    pub fn ctrl_alt_del(&self) {
        self.send(MsgType::CtrlAltDel, Vec::new());
    }
    pub fn disconnect(&self) {
        self.send(MsgType::Disconnect, Vec::new());
    }
}

/// 启动客户端网络线程
///
/// `addr` 支持三种形态，全部交给 `build_endpoints` 解析：
///   * `192.168.50.211:9000`                直连
///   * `relay://1.2.3.4:9100/ROOM`          纯中继
///   * `auto://1.2.3.4:9100/ROOM/192.168.1.5` 先直连后中继
pub fn start(
    addr: String,
    token: String,
    encrypt: bool,
    ev_tx: Sender<NetEvent>,
) -> Result<ClientHandle, String> {
    let (tx, rx) = std::sync::mpsc::channel::<(u16, Vec<u8>)>();
    let connected = Arc::new(AtomicBool::new(false));
    let stats = Arc::new(ConnStats::default());
    let screen = Arc::new(Mutex::new((1920u32, 1080u32)));
    let monitors = Arc::new(Mutex::new(Vec::new()));

    let handle = ClientHandle {
        out: tx,
        connected: connected.clone(),
        stats: stats.clone(),
        screen: screen.clone(),
        monitors: monitors.clone(),
    };

    let h2 = handle.clone_refs();
    std::thread::spawn(move || {
        let event = match run_loop(addr, token, encrypt, ev_tx.clone(), rx, &h2) {
            Ok(reason) => NetEvent::Disconnected(reason),
            Err(error) => NetEvent::ConnectionFailed(error),
        };
        h2.connected_flag.store(false, Ordering::SeqCst);
        let _ = ev_tx.send(event);
    });

    Ok(handle)
}

impl ClientHandle {
    fn clone_refs(&self) -> HandleRefs {
        HandleRefs {
            connected_flag: self.connected.clone(),
            stats: self.stats.clone(),
            screen: self.screen.clone(),
            monitors: self.monitors.clone(),
        }
    }
}

struct HandleRefs {
    connected_flag: Arc<AtomicBool>,
    stats: Arc<ConnStats>,
    screen: Arc<Mutex<(u32, u32)>>,
    monitors: Arc<Mutex<Vec<MonitorDesc>>>,
}

fn run_loop(
    addr: String,
    token: String,
    encrypt: bool,
    ev_tx: Sender<NetEvent>,
    out_rx: Receiver<(u16, Vec<u8>)>,
    refs: &HandleRefs,
) -> Result<String, String> {
    // ---- 建立传输：直连优先，失败自动退到中继 ----
    //
    // addr 的几种形态：
    //   "192.168.50.211:9000"            → 直连
    //   "relay://1.2.3.4:9100/AB12"      → 纯中继（房间 AB12）
    //   "auto://1.2.3.4:9100/AB12/192.168.50.211" → 先直连后中继
    let endpoints = build_endpoints(&addr)?;
    let _ = ev_tx.send(NetEvent::Connecting(format!(
        "准备连接: {}",
        endpoints
            .iter()
            .map(|e| e.describe())
            .collect::<Vec<_>>()
            .join(" → ")
    )));

    let ev_tx_log = ev_tx.clone();
    let transport = rcremote::transport::connect_cascade(
        &endpoints,
        Duration::from_secs(8),
        false,
        &move |m| {
            let _ = ev_tx_log.send(NetEvent::Connecting(m.to_string()));
        },
    )?;

    let mut conn = Conn::new(transport).map_err(|e| e.to_string())?;


    let srv_ver = rcremote::session::authenticate_client(
        &mut conn, "RCRemote 主控端", &token, encrypt,
    )?;
    util::log(1, format_args!("服务端版本 {srv_ver}，加密={encrypt}"));
    refs.connected_flag.store(true, Ordering::SeqCst);
    let _ = ev_tx.send(NetEvent::Connected);
    util::log(1, format_args!("主控端已连上，进入会话"));

    // ---- 主循环 ----
    let mut cur_begin: Option<FrameBegin> = None;
    let mut cur_tiles: Vec<TileDesc> = Vec::new();
    let mut chunks: Vec<Vec<u8>> = Vec::new();
    let mut frame_bytes = 0;
    let mut asm = FrameAssembler::new();
    let mut last_rx = Instant::now();
    let mut fps_counter = 0u32;
    let mut bytes_counter = 0u64;
    let mut last_report = Instant::now();
    let mut last_ping = Instant::now();
    let mut ping_sent_at = Instant::now();
    let mut last_clip_req = Instant::now();

    loop {
        // 1) 发送队列
        while let Ok((t, payload)) = out_rx.try_recv() {
            let mt = MsgType::from_u16(t).unwrap_or(MsgType::Ping);
            if let Err(e) = conn.send(&Frame::new(mt, 0, payload)) {
                return Ok(e.to_string());
            }
            if mt == MsgType::Disconnect {
                return Ok("主控端主动断开".into());
            }
        }

        // 控制消息不能等待画面流出现空档，否则持续推流时被控端收不到心跳。
        if last_ping.elapsed() >= Duration::from_secs(2) {
            last_ping = Instant::now();
            ping_sent_at = last_ping;
            let mut w = Writer::new();
            w.u64(util::now_ms());
            let _ = conn.send(&Frame::new(MsgType::Ping, 0, w.finish()));
        }
        if last_clip_req.elapsed() >= Duration::from_secs(20) {
            last_clip_req = Instant::now();
            let _ = conn.send(&Frame::new(MsgType::ClipboardRequest, 0, Vec::new()));
        }

        // 2) 接收一帧；只有实际读到消息才刷新存活时间。
        let incoming = conn.recv();
        if matches!(&incoming, Ok(Some(_))) {
            last_rx = Instant::now();
        }
        match incoming {
            Ok(Some(f)) => match MsgType::from_u16(f.msg_type) {
                Some(MsgType::FrameBegin) => {
                    if let Ok(b) = FrameBegin::decode(&f.payload) {
                        frame_bytes = 0;
                        chunks.clear();
                        cur_tiles.clear();
                        cur_begin = Some(b);
                    }
                }
                Some(MsgType::FrameChunk) => {
                    let mut r = Reader::new(&f.payload);
                    let _fid = r.u32().unwrap_or(0);
                    let _idx = r.u16().unwrap_or(0);
                    // 服务端按顺序发送分片，这里按到达顺序追加即可
                    // （旧实现依赖 begin.chunks 预分配，但 v1 协议里该字段填 0，
                    //   导致 chunks 长度为 0，所有分片被丢弃 —— 已修复）
                    if cur_begin.is_none() { continue; }
                    let body = r.rest();
                    if body.is_empty() || body.len() > rcremote::assembler::MAX_FRAME_BYTES - frame_bytes {
                        cur_begin = None;
                        chunks.clear();
                        cur_tiles.clear();
                        let _ = conn.send(&Frame::new(MsgType::RequestKeyFrame, 0, Vec::new()));
                        continue;
                    }
                    frame_bytes += body.len();
                    chunks.push(body.to_vec());
                }
                Some(MsgType::FrameEnd) => {
                    if let Some(b) = cur_begin.take() {
                        let total: usize = chunks.iter().map(|c| c.len()).sum();
                        let mut joined = Vec::with_capacity(total);
                        for c in chunks.drain(..) {
                            joined.extend_from_slice(&c);
                        }
                        bytes_counter += joined.len() as u64;
                        // CRC 在压缩后的负载上计算
                        if !codec::verify_frame(&joined, b.crc) {
                            util::log(2, format_args!(
                                "CRC 不匹配 frame={} mode={} payload={}B",
                                b.frame_id, b.mode, joined.len()
                            ));
                            let _ = ev_tx.send(NetEvent::Error(
                                "帧校验失败，已请求关键帧".into(),
                            ));
                            let _ = conn.send(&Frame::new(MsgType::RequestKeyFrame, 0, Vec::new()));
                            continue;
                        }
                        match asm.assemble(&b, &cur_tiles, &joined) {
                            Ok(Some(canvas)) => {
                                fps_counter += 1;
                                *refs.screen.lock().unwrap() = (b.width as u32, b.height as u32);
                                // 零拷贝：canvas 是 Arc，与合成器内部画布共享同一块内存。
                                // 下一帧合成前会检查引用计数，UI 已画完就能原地复用，
                                // 不必再为 4K 每帧复制 33MB。
                                let fi = Arc::new(FrameInfo {
                                    width: b.width as u32,
                                    height: b.height as u32,
                                    stride: asm.width * 4,
                                    data: canvas,
                                    monitor: b.monitor,
                                });
                                let _ = ev_tx.send(NetEvent::Frame(fi));
                            }
                            Ok(None) => {
                                // 需要关键帧
                                let _ = conn.send(&Frame::new(MsgType::RequestKeyFrame, 0, Vec::new()));
                            }
                            Err(e) => {
                                let _ = ev_tx.send(NetEvent::Error(format!("帧合成失败: {e}")));
                                let _ = conn.send(&Frame::new(MsgType::RequestKeyFrame, 0, Vec::new()));
                            }
                        }
                        cur_tiles.clear();
                    }
                }
                Some(MsgType::TileDesc) => {
                    if cur_begin.as_ref().is_some_and(|b| cur_tiles.len() < b.tile_count as usize) {
                        if let Ok(t) = TileDesc::decode(&f.payload) {
                            cur_tiles.push(t);
                        }
                    }
                }
                Some(MsgType::ScreenInfo) => {
                    let mut r = Reader::new(&f.payload);
                    let w = r.u16().unwrap_or(0) as u32;
                    let h = r.u16().unwrap_or(0) as u32;
                    let _fmt = r.u8().unwrap_or(0);
                    let mon = r.u16().unwrap_or(0) as u8;
                    let mut mons = Vec::new();
                    if let Ok(n) = r.u8() {
                        for _ in 0..n {
                            if let (Ok(name), Ok(x), Ok(y), Ok(mw), Ok(mh), Ok(p)) = (
                                r.str(),
                                r.i32(),
                                r.i32(),
                                r.i32(),
                                r.i32(),
                                r.u8(),
                            ) {
                                mons.push(MonitorDesc {
                                    name,
                                    x,
                                    y,
                                    w: mw,
                                    h: mh,
                                    primary: p == 1,
                                });
                            }
                        }
                    }
                    *refs.screen.lock().unwrap() = (w, h);
                    *refs.monitors.lock().unwrap() = mons.clone();
                    let _ = ev_tx.send(NetEvent::ScreenInfo {
                        w,
                        h,
                        monitor: mon,
                        monitors: mons,
                    });
                }
                Some(MsgType::Ping) => {
                    let mut w = Writer::new();
                    w.u64(util::now_ms());
                    let _ = conn.send(&Frame::new(MsgType::Pong, 0, w.finish()));
                }
                Some(MsgType::Pong) => {
                    let rtt = ping_sent_at.elapsed().as_millis() as u32;
                    refs.stats.rtt_ms.store(rtt, Ordering::Relaxed);
                }
                Some(MsgType::ClipboardSync) => {
                    let mut r = Reader::new(&f.payload);
                    if let Ok(t) = r.str() {
                        let _ = ev_tx.send(NetEvent::Clipboard(t));
                    }
                }
                Some(MsgType::Stat) => {
                    let mut r = Reader::new(&f.payload);
                    let _frames = r.u64().unwrap_or(0);
                    let _bytes = r.u64().unwrap_or(0);
                    // v1.1 追加段：老服务端不带这些字段，读到 None 就跳过，
                    // 界面上继续显示本地统计，不会显示成 0。
                    if let (Ok(rf), Ok(rk)) = (r.u32(), r.u32()) {
                        let lim = r.u8().unwrap_or(0) == 1;
                        let drop = r.u64().unwrap_or(0);
                        let _ = ev_tx.send(NetEvent::ServerStat {
                            fps: rf,
                            kbps: rk,
                            limited: lim,
                            dropped: drop,
                        });
                    }
                }
                Some(MsgType::Error) => {
                    let mut r = Reader::new(&f.payload);
                    if let Ok(t) = r.str() {
                        let _ = ev_tx.send(NetEvent::Error(t));
                    }
                }
                Some(MsgType::Disconnect) => {
                    return Ok("服务端主动断开".into());
                }
                _ => {}
            },
            Ok(None) => {
                if last_rx.elapsed() > Duration::from_secs(30) {
                    return Ok("与服务端失联（30 秒无任何响应）".into());
                }
            }
            Err(e) => return Ok(e.to_string()),
        }

        // 3) 统计
        if last_report.elapsed() > Duration::from_millis(1000) {
            let secs = last_report.elapsed().as_secs_f32().max(0.001);
            let fps = (fps_counter as f32 / secs) as u32;
            let kbps = ((bytes_counter as f32 * 8.0) / secs / 1000.0) as u32;
            refs.stats.fps.store(fps, Ordering::Relaxed);
            refs.stats.kbps.store(kbps, Ordering::Relaxed);
            refs.stats
                .total_frames
                .fetch_add(fps_counter as u64, Ordering::Relaxed);
            refs.stats
                .total_bytes
                .fetch_add(bytes_counter, Ordering::Relaxed);
            let _ = ev_tx.send(NetEvent::Stat {
                fps,
                kbps,
                rtt: refs.stats.rtt_ms.load(Ordering::Relaxed),
            });
            fps_counter = 0;
            bytes_counter = 0;
            last_report = Instant::now();
        }
    }
}

/// 解析中继和直连地址；格式有误时不悄悄退成另一个目标。
pub(crate) fn build_endpoints(addr: &str) -> Result<Vec<rcremote::transport::Endpoint>, String> {
    use rcremote::transport::Endpoint;
    let relay = |a: &str, room: &str| {
        if a.is_empty() || room.is_empty() || room.len() > 63 || room.contains('/') {
            return Err("中继格式：relay://地址:端口/房间 令牌".to_string());
        }
        Ok(Endpoint::Relay { addr: a.into(), room: room.into() })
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
        let handle = start(addr.to_string(), token.into(), true, events_tx).unwrap();
        let (stream, peer) = listener.accept().unwrap();
        let transport = DirectTransport::from_stream(stream, peer).unwrap();
        let mut host = Conn::new(Box::new(transport)).unwrap();
        authenticate_host(&mut host, &Mutex::new(token.into()), true).unwrap();
        let timeout = Duration::from_secs(5);
        let deadline = Instant::now() + timeout;
        loop {
            match events_rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap() {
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
            match events_rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap() {
                NetEvent::Disconnected(_) => break,
                NetEvent::Stat { .. } => {}
                _ => panic!("expected local disconnect to finish"),
            }
        }
        assert!(!handle.connected.load(Ordering::SeqCst));
    }
}
