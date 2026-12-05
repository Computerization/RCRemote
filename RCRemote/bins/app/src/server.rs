//! 被控端服务：TCP 监听、握手鉴权、会话管理、输入/剪贴板/文件传输
//!
//! 线程模型：
//!   accept 线程 → 每会话 2 线程（采集推送 push / 控制接收）
//!   读写分离：Conn 内部 reader 独占、writer 加锁，避免阻塞读拖慢发送

use rcremote::codec;
use rcremote::input::{vk_to_scancode, InputInjector, KeyMsg, MouseMsg};
use rcremote::net::Conn;
use rcremote::transport::{DirectTransport, Transport};
use rcremote::proto::*;
use rcremote::util;
use rcremote::{info, warn2};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct ServerConfig {
    pub port: u16,
    pub token: Arc<Mutex<String>>,
    pub fps: u32,
    pub quality: u32,
    /// 码率上限（千比特/秒），0 = 不限
    pub bitrate_kbps: u32,
    pub encrypt: bool,
    pub chunk_size: usize,
    pub max_clients: usize,
    /// 强制使用 GDI 采集（默认优先 DXGI）
    pub force_gdi: bool,
    /// 中继服务器地址（可选）：设置后主动连中继并登记房间，而非监听本地端口
    pub relay_addr: Option<String>,
    /// 中继房间号
    pub relay_room: Option<String>,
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
            encrypt: true,
            chunk_size: 96 * 1024,
            max_clients: 4,
            force_gdi: false,
            relay_addr: None,
            relay_room: None,
        }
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
    /// 累计因预算丢弃的脏块数
    pub dropped: AtomicU64,
}

pub struct SessionState {
    pub quality: u32,
    pub fps: u32,
    /// 码率上限 kbps，0 = 不限
    pub bitrate_kbps: u32,
    pub monitor: usize,
    pub want_keyframe: bool,
    pub paused: bool,
    pub injector: InputInjector,
    pub origin: (i32, i32),
    pub size: (i32, i32),
    pub alive: Arc<AtomicBool>,
    /// 接收文件落地目录
    pub recv: rcremote::filetx::RecvState,
}

pub fn run(cfg: Arc<ServerConfig>) -> Result<(), String> {
    // ---- 中继模式：主动连中继并登记房间 ----
    if let (Some(relay_addr), Some(room)) = (&cfg.relay_addr, &cfg.relay_room) {
        info!("中继模式：连接 {relay_addr}，房间 {room}");
        let mut attempt = 0u32;
        loop {
            match rcremote::transport::RelayTransport::connect(
                relay_addr,
                room,
                0,
                Duration::from_secs(15),
            ) {
                Ok(t) => {
                    info!("已在中继登记房间 {room}，等待主控端接入…");
                    return handle_client(Box::new(t), "<relay>", cfg);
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

    let listener = TcpListener::bind(("0.0.0.0", cfg.port))
        .map_err(|e| format!("监听 0.0.0.0:{} 失败: {e}", cfg.port))?;
    run_listener(cfg, listener)
}

pub fn run_listener(cfg: Arc<ServerConfig>, listener: TcpListener) -> Result<(), String> {
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    info!("正在监听 {addr}");

    let active = Arc::new(AtomicU64::new(0));
    for stream in listener.incoming() {
        if util::is_shutdown() {
            break;
        }
        match stream {
            Ok(s) => {
                if active.load(Ordering::SeqCst) as usize >= cfg.max_clients {
                    warn2!("拒绝连接：已达最大会话数 {}", cfg.max_clients);
                    let _ = s.shutdown(std::net::Shutdown::Both);
                    continue;
                }
                let peer = match s.peer_addr() {
                    Ok(p) => p,
                    Err(_) => continue,
                };
                info!("收到来自 {} 的连接", peer);
                let cfg2 = cfg.clone();
                let active2 = active.clone();
                active2.fetch_add(1, Ordering::SeqCst);
                std::thread::spawn(move || {
                    let t: Result<Box<dyn Transport>, String> = DirectTransport::from_stream(s, peer)
                        .map(|d| Box::new(d) as Box<dyn Transport>)
                        .map_err(|e| e.to_string());
                    match t {
                        Ok(t) => match handle_client(t, &peer.to_string(), cfg2) {
                            Ok(()) => info!("会话 {} 正常结束", peer),
                            Err(e) => warn2!("会话 {} 结束: {}", peer, e),
                        },
                        Err(e) => warn2!("建立传输失败: {e}"),
                    }
                    active2.fetch_sub(1, Ordering::SeqCst);
                });
            }
            Err(e) => {
                warn2!("accept 失败: {e}");
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
    Ok(())
}

fn handle_client(
    transport: Box<dyn Transport>,
    peer_desc: &str,
    cfg: Arc<ServerConfig>,
) -> Result<(), String> {
    let mut conn = Conn::new(transport).map_err(|e| e.to_string())?;
    let peer = peer_desc.to_string();

    rcremote::session::authenticate_host(&mut conn, &cfg.token, cfg.encrypt)?;
    info!("{} 鉴权通过，开始会话", peer);

    // ---- 会话状态 ----
    let alive = Arc::new(AtomicBool::new(true));
    let recv_dir = crate::paths::received_dir();
    let _ = std::fs::create_dir_all(&recv_dir);
    let state = Arc::new(Mutex::new(SessionState {
        quality: cfg.quality,
        fps: cfg.fps,
        bitrate_kbps: cfg.bitrate_kbps,
        monitor: 0,
        want_keyframe: true,
        paused: false,
        injector: InputInjector::new(),
        origin: (0, 0),
        size: crate::capture::GdiCapturer::virtual_desktop(),
        alive: alive.clone(),
        recv: rcremote::filetx::RecvState::new(recv_dir),
    }));

    let conn = Arc::new(Mutex::new(conn));
    let stats = Arc::new(Stats::default());

    let push_ctx = crate::push::PushCtx {
        cfg: cfg.clone(),
        state: state.clone(),
        conn: conn.clone(),
        stats: stats.clone(),
    };
    let cap_thread = std::thread::spawn(move || {
        if let Err(e) = crate::push::run(push_ctx) {
            warn2!("采集线程退出: {e}");
        }
    });

    // ---- 控制接收主循环 ----
    let mut last_rx = Instant::now();
    let mut last_stat = Instant::now();
    loop {
        if !alive.load(Ordering::SeqCst) || util::is_shutdown() {
            break;
        }
        let got = {
            let mut c = conn.lock().unwrap();
            match c.recv() {
                Ok(v) => Ok(v),
                Err(e) => Err(e.to_string()),
            }
        };
        match got {
            Ok(Some(frame)) => {
                last_rx = Instant::now();
                if handle_control(frame, &state, &conn, &cfg).is_err() {
                    break;
                }
            }
            Ok(None) => {
                if last_rx.elapsed() > Duration::from_secs(20) {
                    warn2!("心跳超时，断开 {}", peer);
                    break;
                }
                if last_stat.elapsed() > Duration::from_millis(1000) {
                    last_stat = Instant::now();
                    let mut w = Writer::new();
                    w.u64(stats.frames.load(Ordering::Relaxed));
                    w.u64(stats.bytes.load(Ordering::Relaxed));
                    // 追加段（v1.1）：实测帧率 / 实测码率 / 限速标志 / 丢弃块数。
                    // 老客户端把 payload 读到 u64,u64 就停了，多余字节会被忽略，
                    // 所以这个扩展是向前兼容的。
                    w.u32(stats.real_fps.load(Ordering::Relaxed) as u32);
                    w.u32(stats.real_kbps.load(Ordering::Relaxed) as u32);
                    w.u8(stats.limited.load(Ordering::Relaxed) as u8);
                    w.u64(stats.dropped.load(Ordering::Relaxed));
                    let _ = conn
                        .lock()
                        .unwrap()
                        .send(&Frame::new(MsgType::Stat, 0, w.finish()));
                }
            }
            Err(e) => {
                info!("连接断开: {e}");
                break;
            }
        }
    }

    alive.store(false, Ordering::SeqCst);
    let _ = cap_thread.join();
    Ok(())
}

fn handle_control(
    f: Frame,
    state: &Arc<Mutex<SessionState>>,
    conn: &Arc<Mutex<Conn>>,
    _cfg: &Arc<ServerConfig>,
) -> Result<(), String> {
    let mt = match MsgType::from_u16(f.msg_type) {
        Some(m) => m,
        None => return Ok(()),
    };
    match mt {
        MsgType::Ping => {
            let mut w = Writer::new();
            w.u64(util::now_ms());
            let _ = conn
                .lock()
                .unwrap()
                .send(&Frame::new(MsgType::Pong, f.seq, w.finish()));
        }
        MsgType::Pong => {}
        MsgType::MouseMove => {
            let mut r = Reader::new(&f.payload);
            let x = r.i32()?;
            let y = r.i32()?;
            let mut s = state.lock().unwrap();
            let (w, h) = s.size;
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
                    s.injector
                        .inject_key(KeyMsg::Down { vk, scancode: sc, extended: ext });
                } else {
                    s.injector
                        .inject_key(KeyMsg::Up { vk, scancode: sc, extended: ext });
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
            let mut s = state.lock().unwrap();
            s.quality = q;
            s.fps = fps;
            if let Some(b) = bitrate {
                s.bitrate_kbps = b;
            }
            s.want_keyframe = true;
            info!(
                "画质={q} 帧率={fps} 码率={}",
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
        MsgType::SelectMonitor => {
            let mut r = Reader::new(&f.payload);
            let idx = r.u8()? as usize;
            let mut s = state.lock().unwrap();
            s.monitor = idx;
            s.want_keyframe = true;
            info!("切换显示器 -> {idx}");
        }
        MsgType::CtrlAltDel => {
            #[cfg(windows)]
            unsafe {
                use windows::core::{s, w};
                use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
                if let Ok(h) = LoadLibraryW(w!("sas.dll")) {
                    if let Some(p) = GetProcAddress(h, s!("SendSAS")) {
                        let f: unsafe extern "system" fn(i32) = std::mem::transmute(p);
                        f(0);
                        info!("已发送 Ctrl+Alt+Del");
                    }
                }
            }
        }
        MsgType::Disconnect => {
            let s = state.lock().unwrap();
            s.alive.store(false, Ordering::SeqCst);
            return Err("主控端主动断开".into());
        }
        MsgType::ClipboardSync => {
            let mut r = Reader::new(&f.payload);
            if let Ok(text) = r.str() {
                crate::clipboard::set_text(&text);
            }
        }
        MsgType::ClipboardRequest => {
            let Some(text) = crate::clipboard::get_text() else { return Ok(()); };
            let mut w = Writer::new();
            w.str(&text);
            let _ = conn
                .lock()
                .unwrap()
                .send(&Frame::new(MsgType::ClipboardSync, f.seq, w.finish()));
        }
        MsgType::FileOffer => {
            let result = state.lock().unwrap().recv.begin(&f.payload);
            let mut w = Writer::new();
            match result {
                Ok((name, size)) => {
                    info!("接收文件: {} ({} 字节)", name, size);
                    w.u8(1).str(&name);
                }
                Err(e) => {
                    warn2!("拒绝接收文件: {e}");
                    w.u8(0).str(&e);
                }
            }
            let _ = conn.lock().unwrap().send(&Frame::new(MsgType::FileAccept, f.seq, w.finish()));
        }
        MsgType::FileChunk => {
            let mut s = state.lock().unwrap();
            if let Err(e) = s.recv.write_chunk(&f.payload) {
                s.recv.cancel();
                warn2!("写入文件块失败: {e}");
            }
        }
        MsgType::FileDone => {
            match state.lock().unwrap().recv.finish(&f.payload) {
                Ok(p) => info!("文件已保存: {}", p.display()),
                Err(e) => warn2!("文件接收不完整: {e}"),
            }
        }
        MsgType::FileCancel => {
            state.lock().unwrap().recv.cancel();
            info!("对端取消了文件传输");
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
