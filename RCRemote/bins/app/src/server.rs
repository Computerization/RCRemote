//! 被控端服务：QUIC 监听、握手鉴权、会话管理、输入/剪贴板/文件传输
//!
//! 线程模型：
//!   accept 线程 → 每会话 2 线程（采集推送 push / 控制接收）
//!   会话鉴权后拆分读写端，控制接收与画面推送并行。

use crate::clip_sync::{send_parts, ClipboardSync};
use crate::device::{self, Direction};
use crate::telemetry::HostTimings;
use crate::transfer::{self, Reply, DOWNLOAD_FLAG};
use rcremote::codec;
use rcremote::input::{vk_to_scancode, InputInjector, KeyMsg, MouseMsg};
use rcremote::net::{Conn, ConnWriter};
use rcremote::peer::PeerInfo;
use rcremote::proto::*;
use rcremote::rate::adaptive::{Policy as MediaPolicy, Profile};
use rcremote::quic::{self, Admission};
use rcremote::transport::{ConnectAttempt, Transport, TransportKind};
use rcremote::util;
use rcremote::{info, warn2};
use std::cell::Cell;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod caret;

#[derive(Clone)]
pub struct ServerConfig {
    pub port: u16,
    pub token: Arc<Mutex<String>>,
    pub fps: u32,
    pub quality: u32,
    /// 码率上限（千比特/秒），0 = 不限
    pub bitrate_kbps: u32,
    pub max_bitrate_kbps: Option<u32>,
    pub media_policy: Option<MediaPolicy>,
    pub encrypt: bool,
    pub chunk_size: usize,
    pub max_clients: usize,
    /// 强制使用 GDI 采集（默认优先 DXGI）
    pub force_gdi: bool,
    /// 中继服务器地址（可选）：设置后主动连中继并登记房间，而非监听本地端口
    pub relay_addr: Option<String>,
    /// 中继房间号
    pub relay_room: Option<String>,
    pub controllers: Option<Arc<ActiveControllers>>,
    pub organization_grants: Option<Arc<crate::hub::DirectGrants>>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        ServerConfig {
            port: 9000,
            token: Default::default(),
            // 默认 30fps：绝大多数场景够用且省 CPU/带宽，用户可随时拉到 60
            fps: 30,
            quality: 78,
            // 默认限 20 Mbps：4K30 的合理上限，同时不会打爆家用上行
            bitrate_kbps: 20_000,
            max_bitrate_kbps: None,
            media_policy: None,
            encrypt: true,
            chunk_size: 96 * 1024,
            max_clients: 4,
            force_gdi: false,
            relay_addr: None,
            relay_room: None,
            controllers: None,
            organization_grants: None,
        }
    }
}

#[derive(Default)]
pub struct ActiveControllers(Mutex<Vec<(u64, PeerInfo)>>);

impl ActiveControllers {
    pub fn status(&self) -> Option<String> {
        let peers = self.0.lock().unwrap();
        let (_, latest) = peers.last()?;
        let label = crate::connection::peer_line("主控端", latest, true);
        Some(if peers.len() == 1 { label } else { format!("{label} / {} 台在线", peers.len()) })
    }

    fn connected(&self, session: u64, peer: PeerInfo) -> ActiveController<'_> {
        self.0.lock().unwrap().push((session, peer));
        crate::gui::wake();
        ActiveController { controllers: self, session }
    }
}

struct ActiveController<'a> {
    controllers: &'a ActiveControllers,
    session: u64,
}

impl Drop for ActiveController<'_> {
    fn drop(&mut self) {
        self.controllers.0.lock().unwrap().retain(|(session, _)| *session != self.session);
        crate::gui::wake();
    }
}

#[derive(Default)]
pub struct Stats {
    pub frames: AtomicU64,
    pub bytes: AtomicU64,
    /// 实测帧率（每秒刷新）
    pub real_fps: AtomicU64,
    /// 实测码率 kbps
    pub real_kbps: AtomicU64,
    /// 是否正被码率限制（1=是）
    pub limited: AtomicU64,
    host_timings: Mutex<HostTimings>,
}

impl Stats {
    pub fn set_host_timings(&self, timings: HostTimings) {
        *self.host_timings.lock().unwrap() = timings;
    }
}

pub struct SessionState {
    pub quality: u32,
    pub fps: u32,
    /// 码率上限 kbps，0 = 不限
    pub bitrate_kbps: u32,
    max_bitrate_kbps: Option<u32>,
    pub monitor: usize,
    pub display_request: Option<(u8, crate::display::Resolution)>,
    pub true_color: bool,
    pub hardware_video: bool,
    pub stream_profile: Option<Profile>,
    lock_after_disconnect: bool,
    pub want_keyframe: bool,
    pub paused: bool,
    pub injector: InputInjector,
    desktop_input_blocked: bool,
    keys_down: BTreeSet<u16>,
    buttons_down: BTreeSet<u8>,
    pub origin: (i32, i32),
    pub size: (i32, i32),
    pub alive: Arc<AtomicBool>,
    /// 接收文件落地目录
    pub recv: rcremote::filetx::RecvState,
    receiving_file: Option<u32>,
}

impl SessionState {
    pub(crate) fn block_desktop_input(&mut self) {
        self.desktop_input_blocked = true;
    }

    pub(crate) fn resume_desktop_input(&mut self) -> bool {
        if !crate::capture::is_input_desktop().unwrap_or(false) {
            return false;
        }
        self.release_desktop_input();
        self.desktop_input_blocked = false;
        true
    }

    fn accepts_desktop_input(&self) -> bool {
        !self.desktop_input_blocked && crate::capture::is_input_desktop().unwrap_or(false)
    }

    fn release_desktop_input(&mut self) {
        for vk in std::mem::take(&mut self.keys_down) {
            let (scancode, extended) = vk_to_scancode(vk);
            self.injector.inject_key(KeyMsg::Up { vk, scancode, extended });
        }
        for button in std::mem::take(&mut self.buttons_down) {
            self.injector.inject_mouse(MouseMsg::Button { button, down: false });
        }
    }
}

struct Download {
    id: u32,
    cancelled: Arc<AtomicBool>,
    replies: Sender<Reply>,
}

pub fn run(cfg: Arc<ServerConfig>) -> Result<(), String> {
    // ---- 中继模式：主动连中继并登记房间 ----
    if let (Some(relay_addr), Some(room)) = (&cfg.relay_addr, &cfg.relay_room) {
        info!("中继模式：连接 {relay_addr}");
        let mut attempt = 0u32;
        loop {
            match quic::relay::connect(
                relay_addr,
                room,
                None,
                true,
                &ConnectAttempt::default(),
                Duration::from_secs(15),
                |_| {},
            ) {
                Ok(t) => {
                    info!("已在中继登记，等待主控端接入…");
                    return handle_client(Box::new(t), "<relay>", cfg, |_| {});
                }
                Err(e) => {
                    attempt += 1;
                    if attempt > 10 {
                        return Err(format!("中继连接失败 {attempt} 次: {e}"));
                    }
                    warn2!("中继连接失败({attempt}): {e}，重试中…");
                    std::thread::sleep(Duration::from_millis(util::backoff_ms(attempt)));
                }
            }
        }
    }

    let listener = quic::Listener::bind(("0.0.0.0", cfg.port))
        .map_err(|e| format!("监听 0.0.0.0:{} 失败: {e}", cfg.port))?;
    run_listener(cfg, listener)
}

pub fn run_listener(cfg: Arc<ServerConfig>, listener: quic::Listener) -> Result<(), String> {
    let addr = listener.local_addr().map_err(|error| error.to_string())?;
    info!("正在监听 UDP / QUIC {addr}");
    let active = Arc::new(AtomicU64::new(0));
    while !util::is_shutdown() {
        let Some(incoming) = listener.accept(Duration::from_millis(150)) else { continue };
        if active.load(Ordering::Acquire) as usize >= cfg.max_clients {
            incoming.refuse();
            continue;
        }
        let config = cfg.clone();
        let active = active.clone();
        active.fetch_add(1, Ordering::AcqRel);
        std::thread::spawn(move || {
            if let Ok((transport, admission)) = incoming.establish(TransportKind::Direct) {
                match admission {
                    Admission::Code => {
                        let peer = transport.peer().map(|address| address.to_string()).unwrap_or_default();
                        if let Err(error) = handle_client(Box::new(transport), &peer, config, |_| {}) {
                            warn2!("QUIC 会话 {peer} 结束：{error}");
                        }
                    }
                    Admission::Organization { id, proof } => {
                        if let Some(grants) = &config.organization_grants {
                            let _ = grants.serve_direct(transport, &id, &proof);
                        }
                    }
                }
            }
            active.fetch_sub(1, Ordering::AcqRel);
        });
    }
    Ok(())
}

pub(crate) fn handle_client(
    transport: Box<dyn Transport>,
    peer_desc: &str,
    cfg: Arc<ServerConfig>,
    on_authenticated: impl FnOnce(&PeerInfo),
) -> Result<(), String> {
    let mut conn = Conn::new(transport).map_err(|e| e.to_string())?;
    let _ = peer_desc;

    let started = Instant::now();
    let Some((peer, _lease)) = rcremote::session::authenticate_host_with_identity(
        &mut conn,
        &cfg.token,
        cfg.encrypt,
        device::key,
        |peer| device::register(peer, Direction::Inbound),
    )? else {
        return Ok(());
    };
    on_authenticated(&peer);
    let session = conn.session_id;
    let relay = conn.kind == rcremote::transport::TransportKind::Relay;
    let peer_version = peer.version.as_deref().unwrap_or("unknown");
    info!("[host:{session:016x}] controller_version={peer_version} protocol={}", peer.protocol);
    let _controller = cfg.controllers.as_ref().map(|controllers| controllers.connected(session, peer));
    conn.send(&Frame::new(
        MsgType::DisplaySettingsAvailable,
        0,
        Vec::new(),
    ))
    .map_err(|error| error.to_string())?;
    if crate::hardware_video::available() {
        conn.send(&Frame::new(MsgType::VideoCodec, 0, vec![VIDEO_CODEC_H264]))
            .map_err(|error| error.to_string())?;
    }
    info!("[host:{session:016x}] connected transport={:?} encrypted={} auth_ms={} fps={} bitrate_kbps={}",
        conn.kind, cfg.encrypt, started.elapsed().as_millis(), cfg.fps, cfg.bitrate_kbps);

    // ---- 会话状态 ----
    let alive = Arc::new(AtomicBool::new(true));
    let recv_dir = crate::paths::received_dir();
    let _ = std::fs::create_dir_all(&recv_dir);
    let state = Arc::new(Mutex::new(SessionState {
        quality: cfg.quality,
        fps: cfg.fps,
        bitrate_kbps: if relay { cfg.bitrate_kbps } else { 0 },
        max_bitrate_kbps: if relay { cfg.max_bitrate_kbps } else { Some(0) },
        monitor: 0,
        display_request: None,
        true_color: false,
        hardware_video: false,
        stream_profile: conn.adaptive_viewport.then_some(Profile::Balanced),
        lock_after_disconnect: false,
        want_keyframe: true,
        paused: false,
        injector: InputInjector::new(),
        desktop_input_blocked: false,
        keys_down: BTreeSet::new(),
        buttons_down: BTreeSet::new(),
        origin: (0, 0),
        size: crate::capture::GdiCapturer::virtual_desktop(),
        alive: alive.clone(),
        recv: rcremote::filetx::RecvState::new(recv_dir),
        receiving_file: None,
    }));

    let (mut reader, writer) = conn.into_split();
    let writer = Arc::new(Mutex::new(writer));
    let stats = Arc::new(Stats::default());

    let push_ctx = crate::push::PushCtx {
        cfg: cfg.clone(),
        state: state.clone(),
        writer: writer.clone(),
        stats: stats.clone(),
        session,
        relayed: relay,
    };
    let capture_alive = alive.clone();
    let cap_thread = std::thread::spawn(move || {
        let result = crate::push::run(push_ctx);
        capture_alive.store(false, Ordering::Release);
        result
    });

    // ---- 控制接收主循环 ----
    let mut last_rx = Instant::now();
    let mut last_stat = Instant::now();
    let mut controls = 0;
    let mut caret = caret::Tracker::default();
    let mut clipboard = ClipboardSync::new(false).for_host(session);
    let mut clipboard_mode = None;
    let download = Arc::new(Mutex::new(None::<Download>));
    let mut progress_request = None;
    let mut audio = None;
    let mut dispatch = crate::telemetry::Timing::default();
    let reason = loop {
        if util::is_shutdown() {
            break "程序退出".to_string();
        }
        if !alive.load(Ordering::Acquire) {
            break "采集结束".to_string();
        }
        if let Err(error) = caret.poll(&writer) {
            break error.to_string();
        }
        if let Some((kind, payload)) = clipboard.poll(false) {
            if let Err(error) = send_parts(kind, payload, |part, bytes| {
                writer.lock().unwrap().send(&Frame::new(kind, part, bytes))
            }) {
                break error.to_string();
            }
        }
        match reader.recv() {
            Ok(Some(frame)) => {
                last_rx = Instant::now();
                let input = matches!(
                    MsgType::from_u16(frame.msg_type),
                    Some(
                        MsgType::MouseMove
                            | MsgType::MouseButton
                            | MsgType::MouseWheel
                            | MsgType::KeyEvent
                    )
                );
                if input && !state.lock().unwrap().accepts_desktop_input() {
                    continue;
                }
                let started = Instant::now();
                match MsgType::from_u16(frame.msg_type) {
                    Some(MsgType::ImeCaret) => {
                        caret.subscribe(&frame);
                        continue;
                    }
                    Some(MsgType::ClipboardMode) => {
                        if let [mode @ 0..=1] = frame.payload.as_slice() {
                            let enabled = *mode == 1;
                            clipboard_mode = Some(enabled);
                            clipboard.set_enabled(enabled);
                        }
                        continue;
                    }
                    Some(MsgType::ClipboardImageCapability) => {
                        if clipboard.accept_image_capability(&frame.payload) {
                            if let Err(error) = writer.lock().unwrap().send(&frame) {
                                break error.to_string();
                            }
                        }
                        continue;
                    }
                    Some(kind @ (MsgType::ClipboardSync | MsgType::ClipboardImage))
                        if clipboard_mode.is_some() =>
                    {
                        clipboard.receive_part(kind, frame.seq, &frame.payload);
                        continue;
                    }
                    Some(MsgType::ClipboardRequest) if clipboard_mode.is_some() => continue,
                    Some(MsgType::KeyEvent)
                        if matches!(frame.payload.as_slice(), [0, 0x56 | 0x2D, 0, 1]) =>
                    {
                        let modifier = if frame.payload[1] == 0x56 {
                            0x11 // Ctrl+V
                        } else {
                            0x10 // Shift+Insert
                        };
                        let paste = state.lock().unwrap().keys_down.contains(&modifier);
                        if paste || frame.seq != 0 {
                            let result = if paste {
                                clipboard.ready_to_paste(frame.seq)
                            } else {
                                Err("粘贴已取消：快捷键状态已更改。")
                            };
                            if let Err(reason) = result {
                                let mut message = Writer::new();
                                message.str(reason);
                                if let Err(error) = writer.lock().unwrap().send(
                                    &Frame::new(MsgType::Error, frame.seq, message.finish())
                                ) {
                                    break error.to_string();
                                }
                                continue;
                            }
                        }
                    }
                    Some(MsgType::AudioMode) => {
                        if let [mode @ 0..=1] = frame.payload.as_slice() {
                            if let Some(previous) = audio.take() {
                                let previous: Arc<AtomicBool> = previous;
                                previous.store(false, Ordering::Release);
                            }
                            if *mode == 1 {
                                audio = Some(start_audio(writer.clone(), frame.seq, session));
                            }
                        }
                        continue;
                    }
                    Some(MsgType::FileQuery) if frame.payload.is_empty() => {
                        let files = transfer::list_shared(&crate::paths::shared_dir());
                        let list =
                            Frame::new(MsgType::FileList, frame.seq, transfer::encode_list(&files));
                        if let Err(error) = writer.lock().unwrap().send(&list) {
                            break error.to_string();
                        }
                        continue;
                    }
                    Some(MsgType::FileQuery)
                        if frame.seq & DOWNLOAD_FLAG != 0
                            && frame.payload == DOWNLOAD_PROGRESS_QUERY =>
                    {
                        // One pending opt-in per session, consumed by the next download request.
                        progress_request = Some(frame.seq);
                        continue;
                    }
                    Some(MsgType::FileRequest) if frame.seq & DOWNLOAD_FLAG != 0 => {
                        let report_preparation = progress_request.take() == Some(frame.seq);
                        start_download(frame, &download, &writer, report_preparation);
                        continue;
                    }
                    Some(
                        kind @ (MsgType::FileAccept | MsgType::FileResult | MsgType::FileCancel),
                    ) if frame.seq & DOWNLOAD_FLAG != 0 => {
                        if kind == MsgType::FileCancel && progress_request == Some(frame.seq) {
                            progress_request = None;
                        }
                        let mut active = download.lock().unwrap();
                        if let Some(job) = active.as_ref().filter(|job| job.id == frame.seq) {
                            let accepted = if kind == MsgType::FileCancel {
                                false
                            } else {
                                let reply = transfer::reply(kind, &frame.payload);
                                let accepted = matches!(reply, transfer::Reply::Accepted { .. });
                                let _ = job.replies.send(reply);
                                accepted
                            };
                            if !accepted {
                                // Cancellation, a rejected offer, and the final result release the slot.
                                job.cancelled.store(true, Ordering::Release);
                                active.take();
                            }
                        }
                        continue;
                    }
                    _ => {}
                }
                if let Err(reason) = handle_control(frame, &state, &writer, session) {
                    break reason;
                }
                if input {
                    controls += 1;
                    dispatch.record(started.elapsed());
                }
            }
            Ok(None) => {
                if last_rx.elapsed() > Duration::from_secs(20) {
                    break "心跳超时".to_string();
                }
            }
            Err(e) => break e.to_string(),
        }

        if last_stat.elapsed() >= Duration::from_secs(1) {
            if let Ok(mut tx) = writer.try_lock() {
                last_stat = Instant::now();
                let mut w = Writer::new();
                w.u64(stats.frames.load(Ordering::Relaxed));
                w.u64(stats.bytes.load(Ordering::Relaxed));
                w.u32(stats.real_fps.load(Ordering::Relaxed) as u32);
                w.u32(stats.real_kbps.load(Ordering::Relaxed) as u32);
                w.u8(stats.limited.load(Ordering::Relaxed) as u8);
                w.u64(0); // The legacy deferred-tile counter is always zero.
                w.u32(state.lock().unwrap().bitrate_kbps);
                let timings = *stats.host_timings.lock().unwrap();
                timings.write_stat_tail(&mut w);
                let _ = tx.send(&Frame::new(MsgType::Stat, 0, w.finish()));
            }
        }
    };

    alive.store(false, Ordering::Release);
    if let Some(playing) = audio {
        playing.store(false, Ordering::Release);
    }
    if let Some(job) = download.lock().unwrap().take() {
        job.cancelled.store(true, Ordering::Release);
    }
    reader.shutdown();
    if crate::capture::is_input_desktop().unwrap_or(false) {
        state.lock().unwrap().release_desktop_input();
    }
    if state.lock().unwrap().lock_after_disconnect {
        let locked = unsafe { windows::Win32::System::Shutdown::LockWorkStation() }.is_ok();
        info!("[host:{session:016x}] lock_requested submitted={locked}");
    }
    if let Ok(Err(e)) = cap_thread.join() {
        warn2!("[host:{session:016x}] stream_ended error={e}");
    }
    info!("[host:{session:016x}] disconnected seconds={:.1} frames={} controls={controls} input_dispatch_ms={dispatch} reason={reason}",
        started.elapsed().as_secs_f64(), stats.frames.load(Ordering::Relaxed));
    Ok(())
}

fn handle_control(
    f: Frame,
    state: &Arc<Mutex<SessionState>>,
    writer: &Mutex<ConnWriter>,
    session: u64,
) -> Result<(), String> {
    let mt = match MsgType::from_u16(f.msg_type) {
        Some(m) => m,
        None => return Ok(()),
    };
    match mt {
        MsgType::Ping => {
            let mut w = Writer::new();
            w.u64(util::now_ms());
            let _ = writer
                .lock()
                .unwrap()
                .send(&Frame::new(MsgType::Pong, f.seq, w.finish()));
        }
        MsgType::Pong => {}
        MsgType::OpenDisplaySettings if f.payload.is_empty() => {
            use windows::core::{w, PCWSTR};
            use windows::Win32::UI::Shell::ShellExecuteW;
            use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

            let result = unsafe {
                ShellExecuteW(
                    None,
                    w!("open"),
                    w!("ms-settings:display"),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    SW_SHOWNORMAL,
                )
            };
            if result.0 as isize <= 32 {
                warn2!(
                    "[host:{session:016x}] display_settings_failed code={}",
                    result.0 as isize
                );
                let mut message = Writer::new();
                message.str("无法打开远端 Windows 显示设置");
                writer
                    .lock()
                    .unwrap()
                    .send(&Frame::new(MsgType::Error, f.seq, message.finish()))
                    .map_err(|error| error.to_string())?;
            }
        }
        MsgType::MouseMove => {
            let mut r = Reader::new(&f.payload);
            let x = r.i32()?;
            let y = r.i32()?;
            let mut s = state.lock().unwrap();
            let (width, height) = s.size;
            let (origin_x, origin_y) = s.origin;
            let (virtual_x, virtual_y, w, h) = crate::capture::virtual_bounds();
            let x = origin_x - virtual_x + x.clamp(0, width.saturating_sub(1).max(0));
            let y = origin_y - virtual_y + y.clamp(0, height.saturating_sub(1).max(0));
            s.injector.inject_mouse(MouseMsg::Move {
                x,
                y,
                abs: true,
                w,
                h,
            });
        }
        MsgType::MouseButton => {
            let mut r = Reader::new(&f.payload);
            let button = r.u8()?;
            let down = r.u8()? == 1;
            let mut s = state.lock().unwrap();
            if down {
                s.buttons_down.insert(button);
            } else {
                s.buttons_down.remove(&button);
            }
            s.injector.inject_mouse(MouseMsg::Button { button, down });
        }
        MsgType::MouseWheel => {
            let mut r = Reader::new(&f.payload);
            let delta = r.i16()?;
            let horizontal = r.u8().unwrap_or(0) == 1;
            let mut s = state.lock().unwrap();
            s.injector
                .inject_mouse(MouseMsg::Wheel { delta, horizontal });
        }
        MsgType::KeyEvent => {
            let mut r = Reader::new(&f.payload);
            let kind = r.u8()?;
            let mut s = state.lock().unwrap();
            if kind == 0 {
                let vk = r.u16()?;
                let down = r.u8()? == 1;
                let (sc, ext) = vk_to_scancode(vk);
                if down {
                    s.keys_down.insert(vk);
                    s.injector.inject_key(KeyMsg::Down {
                        vk,
                        scancode: sc,
                        extended: ext,
                    });
                } else {
                    s.keys_down.remove(&vk);
                    s.injector.inject_key(KeyMsg::Up {
                        vk,
                        scancode: sc,
                        extended: ext,
                    });
                }
            } else {
                let n = r.u32()? as usize;
                let bytes = r.take(n)?;
                let units: Vec<u16> = bytes
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                s.injector.inject_key(KeyMsg::Unicode(units));
            }
        }
        MsgType::SetQuality => {
            let mut r = Reader::new(&f.payload);
            let q = r.u32()?.clamp(10, 100);
            let fps = r.u32().unwrap_or(30).clamp(1, 240);
            // 第三个字段是码率上限，旧客户端不发 —— 读不到就保持原值不动，
            // 这样 v1.0 的主控端连上来也不会把用户的限速设置清零。
            let bitrate = r.u32().ok().map(|v| v.min(1_000_000));
            let true_color = r.u8().ok().map(|mode| mode == 1);
            let lock_after_disconnect = r.u8().ok().map(|mode| mode == 1);
            let profile = r.u8().ok().and_then(Profile::from_wire);
            let mut s = state.lock().unwrap();
            if let Some(true_color) = true_color {
                s.want_keyframe |= s.true_color != true_color;
                s.true_color = true_color;
            }
            if let Some(lock) = lock_after_disconnect {
                s.lock_after_disconnect = lock;
            }
            if let Some(profile) = profile {
                s.stream_profile = Some(profile);
            }
            s.want_keyframe |= s.quality != q;
            s.quality = q;
            s.fps = fps;
            if let Some(b) = bitrate {
                s.bitrate_kbps = s.max_bitrate_kbps.map_or(b, |cap| if b == 0 { cap } else { b.min(cap) });
            }
            info!(
                "[host:{session:016x}] settings quality={q} fps={fps} bitrate={}",
                if s.bitrate_kbps == 0 {
                    "不限".to_string()
                } else {
                    format!("{}kbps", s.bitrate_kbps)
                }
            );
        }
        MsgType::RequestKeyFrame => {
            state.lock().unwrap().want_keyframe = true;
        }
        MsgType::VideoCodec => {
            if let [mode @ (VIDEO_CODEC_DESKTOP | VIDEO_CODEC_H264)] = f.payload.as_slice() {
                let mut state = state.lock().unwrap();
                let enabled = *mode == VIDEO_CODEC_H264;
                state.want_keyframe |= enabled != state.hardware_video;
                state.hardware_video = enabled;
            }
        }
        MsgType::SetDisplayMode if f.payload.len() == 5 => {
            let mut reader = Reader::new(&f.payload);
            let monitor = reader.u8()?;
            if let Ok(resolution) = crate::display::Resolution::read(&mut reader) {
                state.lock().unwrap().display_request = Some((monitor, resolution));
            }
        }
        MsgType::SelectMonitor => {
            let mut r = Reader::new(&f.payload);
            let idx = r.u8()? as usize;
            let mut s = state.lock().unwrap();
            s.monitor = idx;
            s.want_keyframe = true;
            info!("[host:{session:016x}] switch_monitor index={idx}");
        }
        MsgType::Disconnect => {
            let s = state.lock().unwrap();
            s.alive.store(false, Ordering::SeqCst);
            return Err("主控端主动断开".into());
        }
        MsgType::ClipboardSync => {
            if let Some(text) = crate::clip_sync::decode_text(&f.payload) {
                rcremote::clipboard::set_synchronized_text(&text, rcremote::clipboard::sequence_number());
            }
        }
        MsgType::ClipboardRequest => {
            let Some(text) = rcremote::clipboard::get_text() else {
                return Ok(());
            };
            let mut w = Writer::new();
            w.str(&text);
            let _ =
                writer
                    .lock()
                    .unwrap()
                    .send(&Frame::new(MsgType::ClipboardSync, f.seq, w.finish()));
        }
        MsgType::FileOffer => {
            let result = {
                let mut state = state.lock().unwrap();
                let result = state.recv.begin(&f.payload);
                if result.is_ok() {
                    state.receiving_file = Some(f.seq);
                }
                result
            };
            let mut w = Writer::new();
            match result {
                Ok((name, size)) => {
                    info!("[host:{session:016x}] file_accepted bytes={size}");
                    w.u8(1).str(&name).u8(1);
                }
                Err(e) => {
                    warn2!("[host:{session:016x}] file_offer_rejected");
                    let _ = e;
                    w.u8(0).str("远端无法接收文件，可能存在同名文件");
                }
            }
            let _ =
                writer
                    .lock()
                    .unwrap()
                    .send(&Frame::new(MsgType::FileAccept, f.seq, w.finish()));
        }
        MsgType::FileChunk => {
            let error = {
                let mut state = state.lock().unwrap();
                if !accepts_file_frame(state.receiving_file, f.seq) {
                    return Ok(());
                }
                let failed = state.recv.write_chunk(&f.payload).err();
                if failed.is_some() {
                    state.receiving_file = None;
                    state.recv.cancel();
                }
                failed
            };
            if error.is_some() {
                warn2!("[host:{session:016x}] file_chunk_rejected");
                send_file_result(writer, f.seq, false, "写入远端文件失败")?;
            }
        }
        MsgType::FileDone => {
            let saved = {
                let mut state = state.lock().unwrap();
                if !accepts_file_frame(state.receiving_file, f.seq) {
                    return Ok(());
                }
                state.receiving_file = None;
                state.recv.finish(&f.payload).is_ok()
            };
            if saved {
                info!("[host:{session:016x}] file_saved");
            } else {
                warn2!("[host:{session:016x}] file_integrity_check_failed");
            }
            send_file_result(
                writer,
                f.seq,
                saved,
                if saved { "" } else { "远端校验失败" },
            )?;
        }
        MsgType::FileCancel => {
            let mut state = state.lock().unwrap();
            if accepts_file_frame(state.receiving_file, f.seq) {
                state.receiving_file = None;
                state.recv.cancel();
                info!("对端取消了文件传输");
            }
        }
        MsgType::Stat => {}
        other => {
            rcremote::dbg2!("忽略消息 {:?}", other);
        }
    }
    Ok(())
}

#[allow(dead_code)]
fn _unused(_: codec::FrameBegin) {}

fn send_file_result(
    writer: &Mutex<ConnWriter>,
    seq: u32,
    saved: bool,
    message: &str,
) -> Result<(), String> {
    writer
        .lock()
        .unwrap()
        .send(&Frame::new(
            MsgType::FileResult,
            seq,
            transfer::response(saved, message, false),
        ))
        .map_err(|error| error.to_string())
}

fn accepts_file_frame(active: Option<u32>, id: u32) -> bool {
    // The original sender put chunk numbers in the frame header after an offer with seq 0.
    matches!(active, Some(0)) || active == Some(id)
}

fn start_audio(writer: Arc<Mutex<ConnWriter>>, id: u32, session: u64) -> Arc<AtomicBool> {
    let running = Arc::new(AtomicBool::new(true));
    let worker = running.clone();
    std::thread::spawn(move || {
        info!("[host:{session:016x}] audio_capture_requested");
        let result = crate::audio::capture(&worker, |payload| {
            if let Ok(mut writer) = writer.try_lock() {
                if writer
                    .send(&Frame::new(MsgType::AudioData, id, payload))
                    .is_err()
                {
                    worker.store(false, Ordering::Release);
                }
            }
        });
        if let Err(error) = result {
            warn2!("[host:{session:016x}] audio_capture_error {error}");
            if worker.load(Ordering::Acquire) {
                let _ = writer
                    .lock()
                    .unwrap()
                    .send(&Frame::new(MsgType::AudioMode, id, vec![0]));
            }
        }
    });
    running
}

fn start_download(
    frame: Frame,
    active: &Arc<Mutex<Option<Download>>>,
    writer: &Arc<Mutex<ConnWriter>>,
    report_preparation: bool,
) {
    let path = std::str::from_utf8(&frame.payload)
        .ok()
        .and_then(|name| transfer::shared_file(&crate::paths::shared_dir(), name));
    let mut active_job = active.lock().unwrap();
    if active_job.is_some() {
        drop(active_job);
        let _ = send_file_result(writer, frame.seq, false, "远端正在准备另一个文件");
        return;
    }
    let Some(path) = path else {
        drop(active_job);
        let _ = send_file_result(writer, frame.seq, false, "远端共享文件已移除");
        return;
    };
    let id = frame.seq;
    let (tx, rx) = mpsc::channel();
    let cancelled = Arc::new(AtomicBool::new(false));
    *active_job = Some(Download {
        id,
        cancelled: cancelled.clone(),
        replies: tx,
    });
    let active = active.clone();
    let writer = writer.clone();
    std::thread::spawn(move || {
        run_download(
            &path,
            id,
            &active,
            &writer,
            &rx,
            &cancelled,
            report_preparation,
        );
    });
}

fn run_download(
    path: &Path,
    id: u32,
    active: &Mutex<Option<Download>>,
    writer: &Mutex<ConnWriter>,
    replies: &Receiver<Reply>,
    cancelled: &Arc<AtomicBool>,
    report_preparation: bool,
) {
    let control_write_failed = Cell::new(false);
    let send_frame = |writer: &mut ConnWriter, kind, data| {
        writer.send(&Frame::new(kind, id, data)).inspect_err(|_| {
            control_write_failed.set(true);
            // A failed write can leave a partial frame. Close before releasing the shared writer.
            writer.shutdown();
        })
    };
    let result = transfer::send_one_with_preparation(
        path,
        &|kind, data| {
            let mut writer = writer.lock().unwrap();
            if cancelled.load(Ordering::Acquire) {
                return Err("文件传输已取消".into());
            }
            send_frame(&mut writer, kind, data).map_err(|error| error.to_string())
        },
        replies,
        cancelled,
        report_preparation,
        |_, _| {},
    );
    // Order a failure frame ahead of any new worker using the released slot.
    let failure_writer = (result.is_err()
        && !control_write_failed.get()
        && !cancelled.load(Ordering::Acquire))
    .then(|| writer.lock().unwrap());
    let mut active = active.lock().unwrap();
    if active
        .as_ref()
        .is_some_and(|job| Arc::ptr_eq(&job.cancelled, cancelled))
    {
        active.take();
        drop(active);
        if let Some(mut writer) = failure_writer {
            let _ = send_frame(
                &mut writer,
                MsgType::FileResult,
                transfer::response(false, "远端文件发送失败", false),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::net::SocketAddr;
    use std::path::PathBuf;

    const DOWNLOAD_ID: u32 = DOWNLOAD_FLAG | 1;

    #[derive(Clone)]
    struct TestControlStream {
        state: Arc<Mutex<ControlStreamState>>,
        fail_first_write: bool,
    }

    #[derive(Default)]
    struct ControlStreamState {
        writes: Vec<Frame>,
        bytes_written: usize,
        closed: bool,
    }

    impl Transport for TestControlStream {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            unreachable!("the download worker only uses the writer")
        }

        fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
            let (frame, len) = decode(&buf[4..]).unwrap().unwrap();
            assert_eq!(len, u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize);
            let mut state = self.state.lock().unwrap();
            state.writes.push(frame);
            if state.closed {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            if self.fail_first_write && state.writes.len() == 1 {
                state.bytes_written += 4; // The length prefix was written before the timeout.
                return Err(io::ErrorKind::TimedOut.into());
            }
            state.bytes_written += buf.len();
            Ok(())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }

        fn set_read_timeout(&mut self, _: Option<Duration>) -> io::Result<()> {
            Ok(())
        }

        fn peer(&self) -> Option<SocketAddr> {
            None
        }

        fn local(&self) -> Option<SocketAddr> {
            None
        }

        fn shutdown(&self) {
            self.state.lock().unwrap().closed = true;
        }

        fn kind(&self) -> TransportKind {
            TransportKind::Direct
        }

        fn try_clone_write(&self) -> io::Result<Box<dyn Transport>> {
            Ok(Box::new(self.clone()))
        }
    }

    fn test_file() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "rcr-server-download-{}",
            rcremote::crypto::gen_token()
        ));
        std::fs::write(&path, b"download test").unwrap();
        path
    }

    fn download_with_test_stream(path: &Path, fail_first_write: bool) -> ControlStreamState {
        let state = Arc::new(Mutex::new(ControlStreamState::default()));
        let conn = Conn::new(Box::new(TestControlStream {
            state: state.clone(),
            fail_first_write,
        }))
        .unwrap();
        let (_, writer) = conn.into_split();
        let cancelled = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let active = Mutex::new(Some(Download {
            id: DOWNLOAD_ID,
            cancelled: cancelled.clone(),
            replies: tx,
        }));
        run_download(
            path,
            DOWNLOAD_ID,
            &active,
            &Mutex::new(writer),
            &rx,
            &cancelled,
            true,
        );
        assert!(active.into_inner().unwrap().is_none());
        Arc::into_inner(state).unwrap().into_inner().unwrap()
    }

    #[test]
    fn download_preparation_partial_write_shuts_down_without_file_result() {
        let path = test_file();
        let state = download_with_test_stream(&path, true);
        std::fs::remove_file(path).unwrap();

        let kinds: Vec<_> = state.writes.iter().map(|f| f.msg_type).collect();
        assert_eq!(kinds, [MsgType::FilePreparing as u16]);
        assert_eq!(state.bytes_written, 4);
        assert!(state.closed);
    }

    #[test]
    fn download_checksum_read_error_reports_file_result() {
        let path = test_file();
        // Windows permits opening the file but fails reads through another handle.
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        lock.lock().unwrap();
        let state = download_with_test_stream(&path, false);
        drop(lock);
        std::fs::remove_file(path).unwrap();

        let [preparing, result] = state.writes.as_slice() else {
            panic!(
                "expected preparation and failure frames, got {:?}",
                state.writes
            );
        };
        assert_eq!(preparing.msg_type, MsgType::FilePreparing as u16);
        assert_eq!(result.msg_type, MsgType::FileResult as u16);
        assert_eq!(result.seq, DOWNLOAD_ID);
        assert!(matches!(
            transfer::reply(MsgType::FileResult, &result.payload),
            Reply::Failed(_)
        ));
        assert!(!state.closed);
    }
}
