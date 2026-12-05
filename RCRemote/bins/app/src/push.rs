//! 采集、差分、限速和推送。

use crate::capturer::Capturer;
use crate::display::{DisplayChange, DisplayModes, Resolution};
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
    rate_waits: u64,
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
            .store(u64::from(self.rate_waits > 0), Ordering::Relaxed);
        let target_fps = ctx.state.lock().unwrap().fps;
        rcremote::info!(
            "[host:{:016x}] stream window_ms={} backend={backend} target_fps={target_fps} capture_ticks={} idle={} unchanged={} failures={} sent={} fps={fps} kbps={kbps} full={} rate_wait_ticks={} capture_ms={} encode_ms={} send_ms={}",
            ctx.session, elapsed.as_millis(), self.capture.count(), self.idle, self.unchanged,
            self.faults, frames, self.full, self.rate_waits, self.capture, self.encode, self.send
        );
    }
}

struct PreparedFrame {
    begin: FrameBegin,
    tiles: Vec<TileDesc>,
    payload: Vec<u8>,
    data: Vec<u8>,
    first_for_screen: bool,
}

pub fn run(ctx: PushCtx) -> Result<(), String> {
    let monitor = ctx.state.lock().unwrap().monitor;
    let mut cap = Capturer::new_with(monitor, ctx.cfg.force_gdi)?;
    let workers = std::thread::available_parallelism()
        .map(|n| (n.get() / 2).clamp(1, 8))
        .unwrap_or(2);
    let mut frame_id = 1u32;
    let mut previous = Vec::new();
    let mut pending: Option<PreparedFrame> = None;
    let mut display_change = None::<(DisplayChange, Instant)>;
    let mut last_format = codec::FMT_RGB565;
    let mut limiter = RateLimiter::new(ctx.cfg.bitrate_kbps);
    let mut next_frame = Instant::now();
    let mut last_report = Instant::now();
    let mut window = StreamWindow::default();
    let mut last_fps = 0;

    loop {
        let (alive, fps, quality, bitrate, paused, monitor, true_color, keyframe, display_request) = {
            let mut s = ctx.state.lock().unwrap();
            (
                s.alive.load(Ordering::Acquire),
                s.fps,
                s.quality,
                s.bitrate_kbps,
                s.paused,
                s.monitor,
                s.true_color,
                s.want_keyframe,
                s.display_request.take(),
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

        if let Some((index, resolution)) = display_request {
            if usize::from(index) != monitor || display_change.is_some() {
                send_error(&ctx.writer, "请选择当前的单个远端屏幕，等待上一次切换完成")?;
            } else {
                match DisplayChange::apply(index, resolution) {
                    Ok(Some(change)) => {
                        rcremote::info!(
                            "[host:{:016x}] display_mode monitor={index} size={}x{}",
                            ctx.session,
                            resolution.0,
                            resolution.1
                        );
                        display_change = Some((change, Instant::now() + Duration::from_secs(6)));
                        pending = None;
                        previous.clear();
                        cap.display_changed();
                    }
                    Ok(None) => {
                        pending = None;
                        previous.clear();
                        cap.needs_keyframe = true;
                    }
                    Err(error) => send_error(&ctx.writer, &error)?,
                }
            }
        }
        if display_change
            .as_ref()
            .is_some_and(|(_, deadline)| Instant::now() >= *deadline)
        {
            let (change, _) = display_change.take().unwrap();
            let restored = change.restore();
            pending = None;
            previous.clear();
            cap.display_changed();
            send_error(
                &ctx.writer,
                if restored {
                    "新分辨率暂时无法采集，已恢复原分辨率"
                } else {
                    "无法确认新分辨率的画面，请重新选择"
                },
            )?;
        }

        if monitor != cap.monitor_index {
            pending = None;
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
                send_error(&ctx.writer, &format!("无法切换屏幕  /  {e}"))?;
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

        if keyframe || cap.needs_keyframe {
            if let Some(frame) = pending.take() {
                cap.recycle(frame.data);
            }
        }
        if pending.is_none() {
            let grabbed = cap.grab();
            window.capture.record(start.elapsed());
            if cap.needs_keyframe {
                previous.clear();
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

            let size = Resolution(cap.width as u16, cap.height as u16);
            let width = usize::from(size.0);
            let height = usize::from(size.1);
            let stride = cap.stride;
            let format = if true_color && width * height * 4 <= rcremote::assembler::MAX_FRAME_BYTES
            {
                codec::FMT_BGRA
            } else {
                codec::FMT_RGB565
            };
            let data = match grabbed {
                Ok(Some(data)) => data,
                Ok(None) => {
                    if cap.consecutive_failures == 0 {
                        window.idle += 1;
                    } else {
                        window.faults += 1;
                    }
                    if (keyframe || format != last_format) && !previous.is_empty() {
                        previous.clone()
                    } else {
                        continue;
                    }
                }
                Err(_) if display_change.is_some() => {
                    window.faults += 1;
                    continue;
                }
                Err(e) => return Err(format!("采集失败: {e}")),
            };
            if display_change
                .as_ref()
                .is_some_and(|(change, _)| size != change.target)
            {
                cap.recycle(data);
                continue;
            }

            let requested = std::mem::take(&mut ctx.state.lock().unwrap().want_keyframe);
            let first_for_screen = previous.len() != data.len();
            let start = Instant::now();
            let mut full = first_for_screen || requested || format != last_format;
            let dirty = if full {
                Vec::new()
            } else {
                codec::detect_dirty_tiles(&previous, &data, stride, width, height, codec::TILE)
            };
            if !full && dirty.is_empty() {
                window.unchanged += 1;
                window.encode.record(start.elapsed());
                cap.recycle(data);
                continue;
            }
            let screen_tiles = width.div_ceil(codec::TILE) * height.div_ceil(codec::TILE);
            let dense = dirty.len() > screen_tiles / 2;
            full |= dense;
            let (tiles, payload) = if full {
                let level = if dense {
                    1
                } else {
                    (quality * 8 / 100 + 1).min(3)
                };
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
                (Vec::new(), payload)
            } else {
                encode_tiles(&data, stride, &dirty, workers, format)
            };

            let begin = FrameBegin {
                frame_id,
                width: size.0,
                height: size.1,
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
            pending = Some(PreparedFrame {
                begin,
                tiles,
                payload,
                data,
                first_for_screen,
            });
        }

        let prepared = pending.as_ref().unwrap();
        if !prepared.first_for_screen && !limiter.can_send_frame(prepared.payload.len()) {
            window.rate_waits += 1;
            continue;
        }
        if !ctx.state.lock().unwrap().alive.load(Ordering::Acquire) {
            break;
        }
        let PreparedFrame {
            begin,
            tiles,
            payload,
            data,
            ..
        } = pending.take().unwrap();
        let sent = Instant::now();
        if let Err(error) = send_frame(&ctx.writer, &begin, &tiles, &payload, ctx.cfg.chunk_size) {
            if !ctx.state.lock().unwrap().alive.load(Ordering::Acquire) || util::is_shutdown() {
                break;
            }
            window.report(&ctx, last_report.elapsed(), cap.backend_name());
            return Err(error);
        }
        if let Some((change, _)) = display_change.take() {
            change.confirm();
        }
        window.send.record(sent.elapsed());
        last_format = begin.fmt;
        window.full += u64::from(begin.mode == FrameMode::Full as u8);
        window.bytes += payload.len() as u64;
        limiter.consume(payload.len());
        ctx.stats.frames.fetch_add(1, Ordering::Relaxed);
        ctx.stats
            .bytes
            .fetch_add(payload.len() as u64, Ordering::Relaxed);
        frame_id = frame_id.wrapping_add(1);
        cap.recycle(std::mem::replace(&mut previous, data));
    }
    if window.capture.count() != 0 || window.rate_waits != 0 {
        window.report(&ctx, last_report.elapsed(), cap.backend_name());
    }
    Ok(())
}

fn send_error(writer: &Mutex<ConnWriter>, error: &str) -> Result<(), String> {
    let mut message = Writer::new();
    message.str(error);
    writer
        .lock()
        .unwrap()
        .send(&Frame::new(MsgType::Error, 0, message.finish()))
        .map_err(|error| error.to_string())
}

fn encode_tiles(
    data: &[u8],
    stride: usize,
    dirty: &[(usize, usize, usize, usize)],
    workers: usize,
    format: u8,
) -> (Vec<TileDesc>, Vec<u8>) {
    let mut tiles = Vec::with_capacity(dirty.len());
    let mut payload = Vec::new();
    let strips: Vec<_> = dirty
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
        .zip(dirty)
        .map(|(rgb, geometry)| (rgb.as_slice(), *geometry))
        .collect();
    for (body, &(x, y, w, h)) in codec::compress_tiles_parallel(&refs, workers)
        .into_iter()
        .zip(dirty)
    {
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

fn send_frame(
    writer: &Mutex<ConnWriter>,
    begin: &FrameBegin,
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
    let modes = DisplayModes::enumerate(cap.monitor_index as u8, &monitors);
    let mut tx = writer.lock().unwrap();
    tx.send(&Frame::new(MsgType::ScreenInfo, 0, w.finish()))
        .and_then(|_| tx.send(&Frame::new(MsgType::DisplayModes, 0, modes.encode())))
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
        let (tiles, payload) = encode_tiles(&updated, 8, &[(1, 0, 1, 1)], 1, codec::FMT_BGRA);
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
    fn complete_delta_contains_every_changed_row() {
        let width = codec::TILE * 2;
        let height = codec::TILE * 2;
        let stride = width * 4;
        let mut before = vec![0; stride * height];
        for pixel in before.chunks_exact_mut(4) {
            pixel[3] = 255;
        }
        let after = vec![255; stride * height];
        let dirty = codec::detect_dirty_tiles(&before, &after, stride, width, height, codec::TILE);
        let (tiles, payload) = encode_tiles(&after, stride, &dirty, 1, codec::FMT_BGRA);
        assert_eq!(tiles.len(), 4);
        let mut assembler = rcremote::assembler::FrameAssembler::new();
        let mut begin = FrameBegin {
            frame_id: 1,
            width: width as u16,
            height: height as u16,
            stride: stride as u32,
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
        assembler.assemble(&begin, &[], &before).unwrap().unwrap();
        begin.frame_id = 2;
        begin.mode = FrameMode::Tiles as u8;
        begin.tile_count = tiles.len() as u16;
        let assembled = assembler
            .assemble(&begin, &tiles, &payload)
            .unwrap()
            .unwrap();
        assert_eq!(assembled.as_slice(), after);
    }
}
