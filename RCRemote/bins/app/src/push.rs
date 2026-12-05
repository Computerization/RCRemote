//! 采集、差分、限速和推送。

use crate::capturer::Capturer;
use crate::telemetry::Timing;
use rcremote::codec::{self, FrameBegin, FrameMode, TileDesc};
use rcremote::net::ConnWriter;
use rcremote::proto::*;
use rcremote::rate::RateLimiter;
use rcremote::util;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub struct PushCtx {
    pub cfg: Arc<crate::server::ServerConfig>,
    pub state: Arc<Mutex<crate::server::SessionState>>,
    pub writer: Arc<Mutex<ConnWriter>>,
    pub stats: Arc<crate::server::Stats>,
    pub session: u64,
}

#[derive(Default)]
struct StreamWindow {
    capture: Timing,
    encode: Timing,
    send: Timing,
    idle: u64,
    unchanged: u64,
    faults: u64,
    full: u64,
    deferred: u64,
    bytes: u64,
}

impl StreamWindow {
    fn report(self, ctx: &PushCtx, elapsed: Duration, backend: &str) {
        let frames = self.send.count();
        let fps = (frames as f64 / elapsed.as_secs_f64()).round() as u64;
        let kbps = (self.bytes as f64 * 0.008 / elapsed.as_secs_f64()).round() as u64;
        ctx.stats.real_fps.store(fps, Ordering::Relaxed);
        ctx.stats.real_kbps.store(kbps, Ordering::Relaxed);
        ctx.stats
            .limited
            .store(u64::from(self.deferred > 0), Ordering::Relaxed);
        ctx.stats
            .dropped
            .fetch_add(self.deferred, Ordering::Relaxed);
        let target_fps = ctx.state.lock().unwrap().fps;
        rcremote::info!(
            "[host:{:016x}] stream window_ms={} backend={backend} target_fps={target_fps} capture_ticks={} idle={} unchanged={} failures={} sent={} fps={fps} kbps={kbps} full={} deferred_tiles={} capture_ms={} encode_ms={} send_ms={}",
            ctx.session, elapsed.as_millis(), self.capture.count(), self.idle, self.unchanged,
            self.faults, frames, self.full, self.deferred, self.capture, self.encode, self.send
        );
    }
}

pub fn run(ctx: PushCtx) -> Result<(), String> {
    let monitor = ctx.state.lock().unwrap().monitor;
    let mut cap = Capturer::new_with(monitor, ctx.cfg.force_gdi)?;
    let workers = std::thread::available_parallelism()
        .map(|n| (n.get() / 2).clamp(1, 8))
        .unwrap_or(2);
    let mut frame_id = 1u32;
    let mut previous = Vec::new();
    // DXGI 静止时也能用最后一次抓屏补齐未发出的块。
    let mut pending = Vec::new();
    let mut cursor = (0, 0);
    let mut last_format = codec::FMT_RGB565;
    let mut limiter = RateLimiter::new(ctx.cfg.bitrate_kbps);
    let mut next_frame = Instant::now();
    let mut last_report = Instant::now();
    let mut window = StreamWindow::default();
    let mut last_fps = 0;

    loop {
        let (alive, fps, quality, bitrate, paused, monitor, true_color) = {
            let s = ctx.state.lock().unwrap();
            (
                s.alive.load(Ordering::Acquire),
                s.fps,
                s.quality,
                s.bitrate_kbps,
                s.paused,
                s.monitor,
                s.true_color,
            )
        };
        if !alive || util::is_shutdown() {
            break;
        }
        if last_report.elapsed() >= Duration::from_secs(2) {
            std::mem::take(&mut window).report(&ctx, last_report.elapsed(), cap.backend_name());
            last_report = Instant::now();
        }
        limiter.set_kbps(bitrate);
        cap.set_target_fps(fps);
        if last_fps != fps {
            next_frame = Instant::now();
            last_fps = fps;
        }
        if monitor != cap.monitor_index {
            if let Err(e) = cap.switch_monitor(monitor) {
                rcremote::warn2!(
                    "[host:{:016x}] switch_monitor_failed index={monitor} error={e}",
                    ctx.session
                );
                let mut state = ctx.state.lock().unwrap();
                if state.monitor == monitor {
                    state.monitor = cap.monitor_index;
                }
                drop(state);
                let mut message = Writer::new();
                message.str(&format!("无法切换屏幕  /  {e}"));
                ctx.writer
                    .lock()
                    .unwrap()
                    .send(&Frame::new(MsgType::Error, 0, message.finish()))
                    .map_err(|error| error.to_string())?;
            }
        }
        if paused {
            std::thread::sleep(Duration::from_millis(60));
            continue;
        }

        std::thread::sleep(next_frame.saturating_duration_since(Instant::now()));
        let start = Instant::now();
        let interval = Duration::from_secs_f64(1.0 / f64::from(fps));
        next_frame = (next_frame + interval).max(start + interval / 2);
        let grabbed = cap.grab();
        window.capture.record(start.elapsed());
        if cap.needs_keyframe {
            previous.clear();
            pending.clear();
            cursor = (0, 0);
            cap.needs_keyframe = false;
            {
                let mut state = ctx.state.lock().unwrap();
                state.origin = cap.origin;
                state.size = (cap.width, cap.height);
            }
            send_screen_info(&ctx.writer, &cap)?;
            rcremote::info!(
                "[host:{:016x}] screen backend={} monitor={} size={}x{}",
                ctx.session,
                cap.backend_name(),
                cap.monitor_index,
                cap.width,
                cap.height
            );
        }

        let width = cap.width as usize;
        let height = cap.height as usize;
        let stride = cap.stride;
        let format = if true_color && width * height * 4 <= rcremote::assembler::MAX_FRAME_BYTES {
            codec::FMT_BGRA
        } else {
            codec::FMT_RGB565
        };
        let requested = ctx.state.lock().unwrap().want_keyframe || format != last_format;
        let data = match grabbed {
            Ok(Some(data)) => {
                cap.recycle(std::mem::take(&mut pending));
                data
            }
            Ok(None) => {
                if cap.consecutive_failures == 0 {
                    window.idle += 1;
                } else {
                    window.faults += 1;
                }
                if !pending.is_empty() {
                    std::mem::take(&mut pending)
                } else if requested && !previous.is_empty() {
                    previous.clone()
                } else {
                    continue;
                }
            }
            Err(e) => return Err(format!("采集失败: {e}")),
        };

        let full = {
            let mut state = ctx.state.lock().unwrap();
            std::mem::take(&mut state.want_keyframe)
                || previous.len() != data.len()
                || format != last_format
        };
        let start = Instant::now();
        let (tiles, payload, dirty_count) = if full {
            let level = (quality * 8 / 100 + 1).min(3);
            let level = codec::adaptive_level(level, width * height);
            let mut rgb = Vec::new();
            let source = if format == codec::FMT_BGRA {
                data.as_slice()
            } else {
                codec::bgra_to_rgb565(&data, width * height, &mut rgb);
                &rgb
            };
            let comp = codec::compress(source, level);
            let payload = if comp.len() + 128 < source.len() {
                comp
            } else {
                source.to_vec()
            };
            (Vec::new(), payload, 0)
        } else {
            let mut dirty =
                codec::detect_dirty_tiles(&previous, &data, stride, width, height, codec::TILE);
            let count = dirty.len();
            if count == 0 {
                window.unchanged += 1;
                window.encode.record(start.elapsed());
                cap.recycle(data);
                continue;
            }
            let first = dirty.partition_point(|&(x, y, _, _)| (y, x) < cursor);
            dirty.rotate_left(first);
            let (tiles, payload) =
                encode_tiles(&data, stride, &dirty, limiter.allowance(), workers, format);
            (tiles, payload, count)
        };

        let deferred = dirty_count - tiles.len();
        window.deferred += deferred as u64;
        if payload.is_empty() {
            window.encode.record(start.elapsed());
            pending = data;
            continue;
        }

        let begin = FrameBegin {
            frame_id,
            width: width as u16,
            height: height as u16,
            stride: stride as u32,
            fmt: format,
            chunks: payload.len().div_ceil(ctx.cfg.chunk_size) as u16,
            comp: 1,
            crc: util::crc32(&payload),
            monitor: cap.monitor_index as u8,
            ts_ms: util::now_ms(),
            mode: if full {
                FrameMode::Full
            } else {
                FrameMode::Tiles
            } as u8,
            tile: codec::TILE as u16,
            tile_count: tiles.len() as u16,
        };
        window.encode.record(start.elapsed());
        if !ctx.state.lock().unwrap().alive.load(Ordering::Acquire) {
            break;
        }
        let sent = Instant::now();
        if let Err(error) = send_frame(&ctx.writer, begin, &tiles, &payload, ctx.cfg.chunk_size) {
            if !ctx.state.lock().unwrap().alive.load(Ordering::Acquire) || util::is_shutdown() {
                break;
            }
            window.report(&ctx, last_report.elapsed(), cap.backend_name());
            return Err(error);
        }
        window.send.record(sent.elapsed());
        last_format = format;
        window.full += u64::from(full);
        window.bytes += payload.len() as u64;
        limiter.consume(payload.len());
        ctx.stats.frames.fetch_add(1, Ordering::Relaxed);
        ctx.stats
            .bytes
            .fetch_add(payload.len() as u64, Ordering::Relaxed);
        frame_id = frame_id.wrapping_add(1);

        if let Some(last) = tiles.last() {
            cursor = (last.y as usize, last.x as usize + 1);
        }
        if deferred == 0 {
            cap.recycle(std::mem::replace(&mut previous, data));
        } else {
            update_sent_tiles(&mut previous, &data, stride, &tiles);
            pending = data;
        }
    }
    if window.capture.count() != 0 {
        window.report(&ctx, last_report.elapsed(), cap.backend_name());
    }
    Ok(())
}

fn encode_tiles(
    data: &[u8],
    stride: usize,
    dirty: &[(usize, usize, usize, usize)],
    budget: usize,
    workers: usize,
    format: u8,
) -> (Vec<TileDesc>, Vec<u8>) {
    let mut tiles = Vec::new();
    let mut payload = Vec::new();
    if budget == 0 {
        return (tiles, payload);
    }
    // Limit speculative work on a constrained link and start workers once per frame.
    let planned = if budget == usize::MAX {
        dirty.len()
    } else {
        dirty.len().min((budget / 128).max(workers * 8))
    };
    let batch = &dirty[..planned];
    let strips: Vec<_> = batch
        .iter()
        .map(|&(x, y, w, h)| {
            let mut rgb = Vec::new();
            if format == codec::FMT_BGRA {
                rgb.reserve(w * h * 4);
                for row in y..y + h {
                    let start = row * stride + x * 4;
                    rgb.extend_from_slice(&data[start..start + w * 4]);
                }
            } else {
                codec::extract_tile_rgb565(data, stride, x, y, w, h, &mut rgb);
            }
            rgb
        })
        .collect();
    let refs: Vec<_> = strips
        .iter()
        .zip(batch)
        .map(|(rgb, geometry)| (rgb.as_slice(), *geometry))
        .collect();
    for (body, &(x, y, w, h)) in codec::compress_tiles_parallel(&refs, workers)
        .into_iter()
        .zip(batch)
    {
        if payload.len() + body.len() > budget {
            break;
        }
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
    (tiles, payload)
}

fn update_sent_tiles(previous: &mut [u8], current: &[u8], stride: usize, tiles: &[TileDesc]) {
    for tile in tiles {
        for y in tile.y as usize..tile.y as usize + tile.h as usize {
            let start = y * stride + tile.x as usize * 4;
            let range = start..start + tile.w as usize * 4;
            previous[range.clone()].copy_from_slice(&current[range]);
        }
    }
}

fn send_frame(
    writer: &Mutex<ConnWriter>,
    begin: FrameBegin,
    tiles: &[TileDesc],
    payload: &[u8],
    chunk_size: usize,
) -> Result<(), String> {
    let send = |kind, payload| {
        writer
            .lock()
            .unwrap()
            .send(&Frame::new(kind, begin.frame_id, payload))
            .map_err(|e| format!("发送 {kind:?} 失败: {e}"))
    };
    send(MsgType::FrameBegin, begin.encode())?;
    for tile in tiles {
        send(MsgType::TileDesc, tile.encode())?;
    }
    for (idx, chunk) in payload.chunks(chunk_size).enumerate() {
        let mut w = Writer::new();
        w.u32(begin.frame_id).u16(idx as u16).bytes(chunk);
        send(MsgType::FrameChunk, w.finish())?;
    }
    send(MsgType::FrameEnd, Vec::new())
}

fn send_screen_info(writer: &Mutex<ConnWriter>, cap: &Capturer) -> Result<(), String> {
    let mut w = Writer::new();
    let monitors = crate::capture::enumerate_monitor_infos();
    w.u16(cap.width as u16)
        .u16(cap.height as u16)
        .u8(codec::FMT_RGB565)
        .u16(cap.monitor_index as u16)
        .u8(monitors.len() as u8);
    for m in &monitors {
        w.str(&m.name)
            .i32(m.x)
            .i32(m.y)
            .i32(m.width)
            .i32(m.height)
            .u8(u8::from(m.primary));
    }
    w.i32(cap.origin.0).i32(cap.origin.1);
    writer
        .lock()
        .unwrap()
        .send(&Frame::new(MsgType::ScreenInfo, 0, w.finish()))
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn true_color_preserves_pixels_and_switching_requires_a_keyframe() {
        let mut assembler = rcremote::assembler::FrameAssembler::new();
        let original = [12, 23, 34, 255, 45, 56, 67, 255];
        let updated = [12, 23, 34, 255, 96, 87, 78, 255];
        let mut begin = FrameBegin {
            frame_id: 1,
            width: 2,
            height: 1,
            stride: 8,
            fmt: codec::FMT_BGRA,
            chunks: 1,
            comp: 1,
            crc: 0,
            monitor: 0,
            ts_ms: 0,
            mode: FrameMode::Full as u8,
            tile: codec::TILE as u16,
            tile_count: 0,
        };
        let first = assembler.assemble(&begin, &[], &original).unwrap().unwrap();
        assert_eq!(first.as_slice(), original);
        let (tiles, payload) =
            encode_tiles(&updated, 8, &[(1, 0, 1, 1)], usize::MAX, 1, codec::FMT_BGRA);
        begin.frame_id += 1;
        begin.mode = FrameMode::Tiles as u8;
        begin.tile_count = 1;
        assert_eq!(
            assembler
                .assemble(&begin, &tiles, &payload)
                .unwrap()
                .unwrap()
                .as_slice(),
            updated
        );
        assert_eq!(first.as_slice(), original);
        begin.fmt = codec::FMT_RGB565;
        begin.frame_id += 1;
        assert!(assembler
            .assemble(&begin, &tiles, &payload)
            .unwrap()
            .is_none());
        begin.mode = FrameMode::Full as u8;
        begin.tile_count = 0;
        assert!(assembler.assemble(&begin, &[], &[0; 4]).unwrap().is_some());
    }

    #[test]
    fn deferred_pixels_remain_dirty() {
        let width = codec::TILE * 2;
        let stride = width * 4;
        let mut previous = vec![0; stride * 2];
        let current = vec![255; stride * 2];
        let dirty = codec::detect_dirty_tiles(&previous, &current, stride, width, 2, codec::TILE);
        let (_, bytes) = encode_tiles(
            &current,
            stride,
            &dirty[..1],
            usize::MAX,
            1,
            codec::FMT_RGB565,
        );
        let (limited, _) =
            encode_tiles(&current, stride, &dirty, bytes.len(), 1, codec::FMT_RGB565);
        assert_eq!(limited.len(), 1);
        update_sent_tiles(&mut previous, &current, stride, &limited);
        assert_eq!(
            codec::detect_dirty_tiles(&previous, &current, stride, width, 2, codec::TILE),
            dirty[1..]
        );
    }
}
