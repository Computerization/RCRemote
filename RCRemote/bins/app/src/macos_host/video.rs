use super::{control::Controls, Desktop};
use crate::tr;
use rcremote::codec::{self, FrameBegin, FrameMode, TileDesc};
use rcremote::quic;
use rcremote::transport::ConnectAttempt;
use rcremote::util;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

const KEYFRAME_INTERVAL: Duration = Duration::from_secs(2);

pub(super) struct Encoder {
    width: u16,
    height: u16,
    frame_id: u32,
    previous: Vec<u8>,
    packed: Vec<u8>,
}

impl Encoder {
    pub(super) fn new(width: u16, height: u16) -> Self {
        Self {
            width,
            height,
            frame_id: 1,
            previous: Vec::new(),
            packed: Vec::new(),
        }
    }

    pub(super) fn run(
        mut self,
        video: &quic::video::Sender,
        desktop: &mut impl Desktop,
        state: &Controls,
        attempt: &ConnectAttempt,
        writer: &std::sync::Mutex<rcremote::net::ConnWriter>,
    ) -> Result<(), String> {
        let mut pixels = vec![0; usize::from(self.width) * usize::from(self.height) * 4];
        let mut last_keyframe = None::<Instant>;
        let mut next_slot = Instant::now();
        let mut previous_interval = Duration::ZERO;
        let mut pending_pixels = false;
        let mut usable_frame = false;
        let mut started = Instant::now();
        let mut epoch = 1u32;
        while !state.done.load(Ordering::Acquire) && !attempt.is_cancelled() {
            let requested = state.requested.lock().unwrap().take();
            if let Some(mode) = requested {
                if (mode.0, mode.1) != desktop.dimensions() && desktop.modes().contains(&mode) {
                    match desktop.resize(mode) {
                        Ok(()) => {
                            // A fresh epoch isolates late QUIC packets and invalidates the old
                            // delta baseline without reconnecting or restarting the input sink.
                            let (w, h) = desktop.dimensions();
                            epoch = epoch.wrapping_add(1);
                            self = Self::new(w, h);
                            pixels = vec![0; usize::from(w) * usize::from(h) * 4];
                            last_keyframe = None;
                            pending_pixels = false;
                            usable_frame = false;
                            started = Instant::now();
                            next_slot = started;
                            *state.applied.lock().unwrap() = Some(crate::display::Resolution(w, h));
                            super::publish_display(writer, desktop, epoch)?;
                        }
                        Err(err) => rcremote::warn2!("[mac-host] resize rejected: {err}"),
                    }
                }
            }
            let fresh = desktop.read(&mut pixels)?;
            usable_frame |= fresh;
            pending_pixels |= fresh;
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
            let now = Instant::now();
            if interval != previous_interval {
                previous_interval = interval;
                next_slot = now;
            }
            if now + interval / 8 < next_slot {
                // Preserve the newest capture in pixels until the next send slot.
                continue;
            }
            let key = state.keyframe.swap(false, Ordering::AcqRel)
                || video.needs_keyframe()
                || last_keyframe.is_none_or(|time| time.elapsed() >= KEYFRAME_INTERVAL);
            if !pending_pixels && !key {
                continue;
            }
            // Anchor to the scheduled cadence so a slightly early capture
            // does not halve frame rate. Never catch up with a burst.
            next_slot = (next_slot + interval).max(now + interval * 3 / 4);
            let Some((begin, tiles, payload)) = self.encode(&pixels, key) else {
                pending_pixels = false;
                continue;
            };
            if state.done.load(Ordering::Acquire) || attempt.is_cancelled() {
                break;
            }

            let report = match video.send_owned(
                epoch,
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
                pending_pixels = false;
                self.previous.clear();
                self.previous.extend_from_slice(&pixels);
                if begin.is_keyframe() {
                    last_keyframe = Some(now);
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
