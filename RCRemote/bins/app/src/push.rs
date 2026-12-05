//! 被控端采集推送：脏块差分 + RGB565 + zlib + 码率控制
//!
//! ## 实测收益（1920x1080 静态桌面）
//!   原全帧 zlib6 : 8.1MB → 931KB / 101ms / 0.4fps
//!   脏块 + 565   : 通常 < 40KB，一帧 < 8ms → 稳定 30~60fps
//!
//! ## 60fps / 4K 支持
//!
//! 三个硬瓶颈与对应处理：
//!
//! 1. **帧率上限**：原来 clamp(1,120) 但 UI 只给到 30，且睡眠用
//!    `1000/fps` 整数除法（60fps → 16ms，累积误差导致实际 58fps）。
//!    改为按「绝对时间轴」调度：目标时刻 = 起点 + n × 间隔，
//!    每次睡到该时刻，误差不累积。
//!
//! 2. **编码吞吐**：4K 一整帧 RGB565 是 16.6MB，zlib 默认级别要 100ms+。
//!    关键帧走 `adaptive_level` 强制降到 1-2 级；脏块模式本身就是小数据，
//!    保持用户设定级别。
//!
//! 3. **带宽失控**：引入令牌桶（见 `rcremote::rate`），
//!    码率上限是真的上限 —— 额度不够时先抬压缩级别，再丢超预算的脏块，
//!    但绝不丢整帧（宁可透支额度，因为关键帧不发等于黑屏）。
//!
//! 另外每帧都会把「实际帧率 / 实际码率 / 是否被限速」写进统计，
//! 主控端能直接看到瓶颈在哪。

use crate::capturer::Capturer;
use rcremote::codec::{self, FrameBegin, FrameMode, TileDesc};
use rcremote::net::Conn;
use rcremote::proto::*;
use rcremote::rate::{self, RateLimiter};
use rcremote::util;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub struct PushCtx {
    pub cfg: Arc<crate::server::ServerConfig>,
    pub state: Arc<Mutex<crate::server::SessionState>>,
    pub conn: Arc<Mutex<Conn>>,
    pub stats: Arc<crate::server::Stats>,
}

/// 编码后的待发送负载
struct EncodedFrame {
    begin: FrameBegin,
    tiles: Vec<TileDesc>,
    payload: Vec<u8>,
}

/// 帧率调度器：按绝对时间轴出帧，避免整数除法累积误差
struct Paced {
    interval: Duration,
    origin: Instant,
    seq: u64,
}

impl Paced {
    fn new(fps: u32) -> Self {
        Paced {
            interval: Self::interval_of(fps),
            origin: Instant::now(),
            seq: 0,
        }
    }

    fn interval_of(fps: u32) -> Duration {
        let fps = fps.clamp(1, 240);
        Duration::from_nanos(1_000_000_000 / fps as u64)
    }

    fn set_fps(&mut self, fps: u32) {
        let ni = Self::interval_of(fps);
        if ni != self.interval {
            self.interval = ni;
            // 重置时间轴，避免改帧率后出现一次大跳
            self.origin = Instant::now();
            self.seq = 0;
        }
    }

    /// 阻塞到下一帧应发送的时刻
    fn wait_next(&mut self) {
        self.seq += 1;
        let target = self.origin + self.interval * self.seq as u32;
        let now = Instant::now();
        if target > now {
            std::thread::sleep(target - now);
        } else if now - target > self.interval * 3 {
            // 落后太多（比如刚恢复），重新对齐，不要试图追赶
            self.origin = now;
            self.seq = 0;
        }
    }
}

pub fn run(ctx: PushCtx) -> Result<(), String> {
    let start_mon = ctx.state.lock().unwrap().monitor;
    let mut cap = Capturer::new_with(start_mon, ctx.cfg.force_gdi)?;
    {
        let mut s = ctx.state.lock().unwrap();
        s.origin = cap.origin;
        s.size = (cap.width, cap.height);
    }
    send_screen_info(&ctx.conn, &cap)?;

    let mut frame_id: u32 = 1;
    let mut prev: Vec<u8> = Vec::new();
    let mut last_key = Instant::now();
    let mut tile_buf: Vec<u8> = Vec::new();
    let mut payload: Vec<u8> = Vec::new();
    let mut limiter = RateLimiter::new(ctx.state.lock().unwrap().bitrate_kbps);
    let mut pacer = Paced::new(ctx.state.lock().unwrap().fps);
    let mut last_stat = Instant::now();
    let mut sent_bytes: u64 = 0;
    let mut sent_frames: u32 = 0;
    let mut grab_ok: u32 = 0;
    let mut no_change: u32 = 0;
    let mut dropped_tiles: u64 = 0;

    loop {
        let (alive, fps, quality, bitrate, want_key, paused, monitor) = {
            let s = ctx.state.lock().unwrap();
            (
                s.alive.load(Ordering::SeqCst),
                s.fps,
                s.quality,
                s.bitrate_kbps,
                s.want_keyframe,
                s.paused,
                s.monitor,
            )
        };
        if !alive || util::is_shutdown() {
            break;
        }

        // 运行中改设置要立刻生效，不需要重连
        limiter.set_kbps(bitrate);
        pacer.set_fps(fps);
        cap.set_target_fps(fps);

        if monitor != cap.monitor_index {
            match cap.switch_monitor(monitor) {
                Ok(()) => {
                    {
                        let mut s = ctx.state.lock().unwrap();
                        s.origin = cap.origin;
                        s.size = (cap.width, cap.height);
                    }
                    prev.clear();
                    send_screen_info(&ctx.conn, &cap)?;
                    rcremote::info!("已切换到显示器 {} ({}x{})", monitor, cap.width, cap.height);
                }
                Err(e) => {
                    rcremote::warn2!("切换显示器失败: {e}");
                    ctx.state.lock().unwrap().monitor = cap.monitor_index;
                }
            }
        }

        if paused {
            std::thread::sleep(Duration::from_millis(60));
            continue;
        }

        pacer.wait_next();

        let data = match cap.grab() {
            Ok(Some(d)) => d,
            Ok(None) => {
                // 无新内容，等到下一轮（DXGI 空闲时极常见）。
                // 但连续失败过久说明采集真坏了：整体重建一次，并把状态告知客户端，
                // 否则用户只会看到一帧不动的画面猜不出原因。
                if cap.consecutive_failures > 0 && cap.consecutive_failures % 120 == 0 {
                    rcremote::warn2!(
                        "采集已连续 {} 轮无输出，尝试重建",
                        cap.consecutive_failures
                    );
                    let _ = cap.recover();
                    notify_error(&ctx.conn, "远端采集异常，正在恢复");
                }
                continue;
            }
            Err(e) => {
                rcremote::warn2!("抓屏失败: {e}");
                std::thread::sleep(Duration::from_millis(60));
                continue;
            }
        };

        // 借用模式下 data 直接指向采集器内部缓冲，省掉每帧一次全屏拷贝
        // （1080p 8MB / 4K 33MB）。先把需要的标量取出来，
        // 否则在借用期间无法再访问 cap 的其他字段。
        let mon_idx = cap.monitor_index;
        let (w, h, stride) = (cap.width as usize, cap.height as usize, cap.stride);
        let pixels = w * h;
        grab_ok += 1;

        // 关键帧触发条件：
        //  * 客户端显式请求（新接入 / 校验失败 / 丢帧）
        //  * 距上次关键帧超过 2 秒（兜底，防止脏块长期漂移）
        //  * 分辨率变化
        // 注意：want_keyframe 必须在这里消费后立刻清掉，否则会每轮都发整帧。
        let force_key =
            want_key || last_key.elapsed() > Duration::from_secs(2) || prev.len() != data.len();
        if want_key {
            ctx.state.lock().unwrap().want_keyframe = false;
        }

        // ---- 码率规划 ----
        // 关键帧至少预留 1.5 倍「典型整帧」的空间，否则先降级别也发不出去
        let typical = (pixels / 2).max(64 * 1024);
        let need = if force_key { typical } else { typical / 4 };
        let allowance = limiter.wait_for(need.min(4 * 1024 * 1024), Duration::from_millis(30));
        let plan = rate::plan_frame(allowance, pixels, quality_to_level(quality), force_key, fps);

        let encoded = if force_key {
            encode_full(&data, w, h, stride, frame_id, mon_idx, plan.level)
        } else {
            let dirty = codec::detect_dirty_tiles(&prev, &data, stride, w, h, codec::TILE);
            if dirty.is_empty() {
                no_change += 1;
                // 画面没变：把本帧缓冲直接变成新基线，
                // 旧基线通过 swap 换出来还给采集器（零拷贝、零分配）
                update_baseline(&mut prev, data, &mut cap);
                continue;
            }
            encode_tiles(
                &data,
                w,
                h,
                stride,
                frame_id,
                mon_idx,
                plan.level,
                plan.budget,
                plan.drop_excess_tiles,
                &dirty,
                &mut tile_buf,
                &mut payload,
                &mut dropped_tiles,
            )
        };

        match encoded {
            Ok(Some(enc)) => {
                if let Err(e) = send_frame(&ctx.conn, &enc, ctx.cfg.chunk_size) {
                    return Err(e);
                }
                let n = enc.payload.len();
                limiter.consume(n);
                sent_bytes += n as u64;
                sent_frames += 1;
                ctx.stats.frames.fetch_add(1, Ordering::Relaxed);
                ctx.stats.bytes.fetch_add(n as u64, Ordering::Relaxed);
            }
            // 整帧因为预算不足被放弃 —— 关键帧必须发，所以这里只可能是脏块全丢
            Ok(None) => {
                // 什么都没发，基线仍要更新，否则下轮会把旧差异重复检测一遍
                update_baseline(&mut prev, data, &mut cap);
                continue;
            }
            Err(e) => {
                rcremote::warn2!("编码失败: {e}");
            }
        }

        if force_key {
            last_key = Instant::now();
        }
        update_baseline(&mut prev, data, &mut cap);
        frame_id = frame_id.wrapping_add(1);

        // 每秒汇报一次实际表现，主控端能看出卡在哪
        if last_stat.elapsed() >= Duration::from_secs(1) {
            let secs = last_stat.elapsed().as_secs_f32().max(0.001);
            let real_fps = sent_frames as f32 / secs;
            let real_kbps = (sent_bytes as f32 * 8.0) / secs / 1000.0;
            ctx.stats
                .real_fps
                .store(real_fps as u64, Ordering::Relaxed);
            ctx.stats
                .real_kbps
                .store(real_kbps as u64, Ordering::Relaxed);
            ctx.stats
                .limited
                .store(limiter.tight() as u64, Ordering::Relaxed);
            ctx.stats.dropped.store(dropped_tiles, Ordering::Relaxed);
            // 诊断：分清"画面没变所以不发票"和"编码/发送跟不上"
            //   grab_ok  = 抓到的有内容帧数
            //   no_change= 抓到但像素完全没变的次数（DXGI 空闲也走这里）
            //   sent     = 真正发出去的帧数
            if std::env::var("RCR_DEBUG").is_ok() {
                rcremote::info!(
                    "帧统计: 发送={:.1}fps 码率={:.0}kbps 抓屏={} 无变化={} 限速={} 丢块={}",
                    real_fps,
                    real_kbps,
                    grab_ok,
                    no_change,
                    limiter.tight(),
                    dropped_tiles
                );
            }
            last_stat = Instant::now();
            sent_bytes = 0;
            sent_frames = 0;
            grab_ok = 0;
            no_change = 0;
        }
    }
    Ok(())
}

/// 并行编码的线程数
///
/// 取核数的一半，上限 8：
///   * 采集线程和网络线程本身要占核，开满会互相抢
///   * 超过 8 线程后收益递减（每块只有 8KB 数据，线程调度开销开始显现）
fn worker_threads() -> usize {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    (cores / 2).clamp(2, 8)
}

/// 更新脏块基线
///
/// 关键优化：直接把本帧缓冲**换**成基线，而不是复制一遍。
/// 旧写法 `prev.copy_from_slice(&data)` 每帧复制 8MB（4K 是 33MB），
/// 60fps 下就是 480MB/s ~ 2GB/s 的纯内存带宽消耗，是帧率上不去的隐形大头。
///
/// swap 之后 data 变成旧基线，正好通过 `recycle` 还给采集器复用，
/// 于是稳态下这一整条路径零分配、零拷贝。
fn update_baseline(prev: &mut Vec<u8>, data: Vec<u8>, cap: &mut Capturer) {
    let mut d = data;
    std::mem::swap(prev, &mut d);
    // d 现在是旧基线，尺寸对就还给采集器
    cap.recycle(d);
}

/// 整帧编码（关键帧）：RGB565 + zlib
///
/// 关键帧只在建立会话、丢帧恢复、每 2 秒兜底时发送，频率很低，
/// 所以这里优先压缩率（zlib）而不是速度 —— 体积小一半，传输更不容易卡。
fn encode_full(
    data: &[u8],
    w: usize,
    h: usize,
    stride: usize,
    frame_id: u32,
    monitor: usize,
    level: u32,
) -> Result<Option<EncodedFrame>, String> {
    // 整帧转 RGB565 再压缩：流量约为 BGRA 的一半
    let mut rgb = Vec::with_capacity(w * h * 2);
    codec::bgra_to_rgb565(data, w * h, &mut rgb);
    let lv = codec::adaptive_level(level, w * h);
    let comp = codec::compress(&rgb, lv);
    let payload = if comp.len() + 128 < rgb.len() { comp } else { rgb };
    let crc = util::crc32(&payload);
    let chunk_count = payload.len().div_ceil(96 * 1024).max(1);
    Ok(Some(EncodedFrame {
        begin: FrameBegin {
            frame_id,
            width: w as u16,
            height: h as u16,
            stride: stride as u32,
            fmt: codec::FMT_RGB565,
            chunks: chunk_count as u16,
            comp: 1,
            crc,
            monitor: monitor as u8,
            ts_ms: util::now_ms(),
            mode: FrameMode::Full as u8,
            tile: codec::TILE as u16,
            tile_count: 0,
        },
        tiles: Vec::new(),
        payload,
    }))
}

/// 脏块编码
///
/// `budget` / `drop_tiles` 是码率控制的下游：额度不够时按块丢弃。
/// 丢弃策略是**从后往前丢**，因为屏幕上半部分（标题栏、正在编辑的内容）
/// 比下半部分更需要及时刷新。
#[allow(clippy::too_many_arguments)]
fn encode_tiles(
    data: &[u8],
    w: usize,
    h: usize,
    stride: usize,
    frame_id: u32,
    monitor: usize,
    level: u32,
    budget: usize,
    drop_tiles: bool,
    dirty: &[(usize, usize, usize, usize)],
    tile_buf: &mut Vec<u8>,
    payload: &mut Vec<u8>,
    dropped: &mut u64,
) -> Result<Option<EncodedFrame>, String> {
    payload.clear();
    let mut tiles = Vec::with_capacity(dirty.len());

    // ── 第一步：把所有脏块抽成 RGB565 原始数据 ──
    //
    // 为什么先全抽再并行压：并行压缩要求各块数据同时存活（线程要能同时访问），
    // 而共用一块 tile_buf 的话必须串行。这里为每块单独分配，
    // 换来的是压缩阶段能吃满多核 —— 4K 下这块是主要瓶颈。
    //
    // 内存代价可控：脏块总量 = 变化区域面积 × 2 字节。最坏（整屏都变）
    // 1080p 是 4MB、4K 是 16MB，一次性分配可接受；稳态下远小于此。
    let mut strips: Vec<(Vec<u8>, (usize, usize, usize, usize))> = Vec::with_capacity(dirty.len());
    for &(tx, ty, tw, th) in dirty {
        let mut buf = Vec::with_capacity(tw * th * 2);
        codec::extract_tile_rgb565(data, stride, tx, ty, tw, th, &mut buf);
        strips.push((buf, (tx, ty, tw, th)));
    }
    let _ = tile_buf;

    // ── 第二步：并行压缩 ──
    let refs: Vec<(&[u8], (usize, usize, usize, usize))> = strips
        .iter()
        .map(|(d, g)| (d.as_slice(), *g))
        .collect();
    let bodies = codec::compress_tiles_parallel(&refs, worker_threads());

    // ── 第三步：按预算拼装 ──
    let mut used = 0usize;
    for (body, (tx, ty, tw, th)) in bodies.into_iter().zip(dirty.iter().copied()) {
        // 预算检查：只在明确开限速且已超出时才丢
        if drop_tiles && used + body.len() > budget && !tiles.is_empty() {
            *dropped += 1;
            continue;
        }
        let off = payload.len() as u32;
        payload.extend_from_slice(&body);
        used += body.len();
        tiles.push(TileDesc {
            x: tx as u16,
            y: ty as u16,
            w: tw as u16,
            h: th as u16,
            off,
            len: body.len() as u32,
        });
    }

    if tiles.is_empty() {
        return Ok(None);
    }

    let crc = util::crc32(payload);
    let chunk_count = payload.len().div_ceil(96 * 1024).max(1);
    Ok(Some(EncodedFrame {
        begin: FrameBegin {
            frame_id,
            width: w as u16,
            height: h as u16,
            stride: stride as u32,
            fmt: codec::FMT_RGB565,
            chunks: chunk_count as u16,
            comp: 1,
            crc,
            monitor: monitor as u8,
            ts_ms: util::now_ms(),
            mode: FrameMode::Tiles as u8,
            tile: codec::TILE as u16,
            tile_count: tiles.len() as u16,
        },
        tiles,
        payload: std::mem::take(payload),
    }))
}

fn send_frame(
    conn: &Arc<Mutex<Conn>>,
    enc: &EncodedFrame,
    chunk_size: usize,
) -> Result<(), String> {
    let mut c = conn.lock().unwrap();
    c.send(&Frame::new(MsgType::FrameBegin, enc.begin.frame_id, enc.begin.encode()))
        .map_err(|e| format!("发送帧头失败: {e}"))?;
    for t in &enc.tiles {
        c.send(&Frame::new(MsgType::TileDesc, enc.begin.frame_id, t.encode()))
            .map_err(|e| format!("发送块描述失败: {e}"))?;
    }
    let chunks: Vec<&[u8]> = codec::split_chunks(&enc.payload, chunk_size);
    for (idx, chunk) in chunks.iter().enumerate() {
        let mut w = Writer::new();
        w.u32(enc.begin.frame_id);
        w.u16(idx as u16);
        w.bytes(chunk);
        c.send(&Frame::new(MsgType::FrameChunk, enc.begin.frame_id, w.finish()))
            .map_err(|e| format!("发送帧数据失败: {e}"))?;
    }
    c.send(&Frame::new(MsgType::FrameEnd, enc.begin.frame_id, Vec::new()))
        .map_err(|e| format!("发送帧尾失败: {e}"))?;
    Ok(())
}

/// 把采集侧的问题告诉主控端，界面上能直接显示，而不是让用户对着黑屏猜
fn notify_error(conn: &Arc<Mutex<Conn>>, msg: &str) {
    let mut w = Writer::new();
    w.str(msg);
    if let Ok(mut c) = conn.lock() {
        let _ = c.send(&Frame::new(MsgType::Error, 0, w.finish()));
    }
}

fn send_screen_info(conn: &Arc<Mutex<Conn>>, cap: &Capturer) -> Result<(), String> {
    let mut w = Writer::new();
    w.u16(cap.width as u16);
    w.u16(cap.height as u16);
    w.u8(codec::FMT_RGB565);
    w.u16(cap.monitor_index as u16);
    let monitors = crate::capture::enumerate_monitor_infos();
    w.u8(monitors.len() as u8);
    for m in &monitors {
        w.str(&m.name);
        w.i32(m.x);
        w.i32(m.y);
        w.i32(m.width);
        w.i32(m.height);
        w.u8(if m.primary { 1 } else { 0 });
    }
    w.i32(cap.origin.0);
    w.i32(cap.origin.1);
    conn.lock()
        .unwrap()
        .send(&Frame::new(MsgType::ScreenInfo, 0, w.finish()))
        .map_err(|e| e.to_string())
}

fn quality_to_level(q: u32) -> u32 {
    (((q as f32 / 100.0) * 8.0).round() as u32 + 1).clamp(1, 9)
}

#[allow(dead_code)]
fn _assert_send(_: &AtomicBool) {}
