use super::{control::Controls, Desktop};
use crate::tr;
use rcremote::codec::{self, FrameBegin, FrameMode, TileDesc};
use rcremote::quic;
use rcremote::transport::ConnectAttempt;
use rcremote::util;
use std::borrow::Cow;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

pub(super) struct Encoder {
    width: u16,
    height: u16,
    frame_id: u32,
    previous: Vec<u8>,
}

struct Update<'a> {
    begin: FrameBegin,
    tiles: Vec<TileDesc>,
    payload: Cow<'a, [u8]>,
}

impl Encoder {
    pub(super) fn new(width: u16, height: u16) -> Self {
        Self {
            width,
            height,
            frame_id: 1,
            previous: vec![0; usize::from(width) * usize::from(height) * 4],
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
        let mut next_slot = Instant::now();
        let mut previous_interval = Duration::ZERO;
        let mut pending_pixels = false;
        let mut sent_frame = false;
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
                            pending_pixels = false;
                            sent_frame = false;
                            started = Instant::now();
                            next_slot = started;
                            *state.applied.lock().unwrap() = Some(crate::display::Resolution(w, h));
                            super::publish_display(writer, desktop, epoch)?;
                        }
                        Err(err) => rcremote::warn2!("[mac-host] resize rejected: {err}"),
                    }
                }
            }
            let interval = Duration::from_secs(1) / state.fps.load(Ordering::Relaxed);
            let now = Instant::now();
            if interval != previous_interval {
                previous_interval = interval;
                next_slot = now;
            }
            if let Some(wait) = next_slot.checked_duration_since(now + interval / 8) {
                // ScreenCaptureKit retains the newest frame while the sender is paced.
                thread::sleep(wait.min(super::POLL));
                continue;
            }

            pending_pixels |= desktop.read(&mut pixels)?;
            if !pending_pixels && !sent_frame {
                if started.elapsed() > Duration::from_secs(5) {
                    return Err(tr!(
                        "未收到 Mac 屏幕画面。",
                        "No frames arrived from the Mac display."
                    )
                    .into());
                }
                continue;
            }

            let requested_key = state.keyframe.swap(false, Ordering::AcqRel);
            let recovery = video.needs_keyframe() || requested_key || !sent_frame;
            if !pending_pixels && !recovery {
                continue;
            }
            let current = if pending_pixels {
                &pixels
            } else {
                &self.previous
            };
            let Some(update) = self.encode(current, recovery) else {
                pending_pixels = false;
                continue;
            };
            if state.done.load(Ordering::Acquire) || attempt.is_cancelled() {
                break;
            }

            // Follow the scheduled cadence while avoiding catch-up bursts.
            let now = Instant::now();
            next_slot = (next_slot + interval).max(now + interval * 3 / 4);
            // A raw UHD frame needs longer than a small update on a slower link.
            // Keep the budget within the receiver's 15-second stream deadline.
            let budget = Duration::from_millis(750 + (update.payload.len() as u64).div_ceil(2500));
            let result = match update.payload {
                Cow::Borrowed(bytes) => {
                    video.send(epoch, &update.begin, &update.tiles, bytes, budget, recovery)
                }
                Cow::Owned(bytes) => {
                    video.send_owned(epoch, &update.begin, &update.tiles, bytes, budget, recovery)
                }
            };
            let Ok(report) = result else { break };
            self.frame_id = self.frame_id.wrapping_add(1);
            if report.delivered {
                sent_frame = true;
                if pending_pixels {
                    std::mem::swap(&mut self.previous, &mut pixels);
                    pending_pixels = false;
                }
            } else {
                state.keyframe.store(true, Ordering::Release);
            }
        }
        Ok(())
    }

    fn encode<'a>(&self, pixels: &'a [u8], force_key: bool) -> Option<Update<'a>> {
        let (width, height) = (usize::from(self.width), usize::from(self.height));
        let stride = width * 4;
        let dirty = if force_key {
            Vec::new()
        } else {
            codec::detect_dirty_tiles(&self.previous, pixels, stride, width, height, codec::TILE)
        };
        if !force_key && dirty.is_empty() {
            return None;
        }

        let dirty_bytes = dirty.iter().map(|&(_, _, w, h)| w * h * 4).sum();
        let full = force_key
            || quic::video::wire_bytes(dirty.len(), dirty_bytes)
                >= quic::video::wire_bytes(0, pixels.len());
        let mut tiles = Vec::new();
        let payload = if full {
            Cow::Borrowed(pixels)
        } else {
            tiles.reserve(dirty.len());
            let mut raw = Vec::with_capacity(dirty_bytes);
            for (x, y, w, h) in dirty {
                let row_bytes = w * 4;
                tiles.push(TileDesc {
                    x: x as u16,
                    y: y as u16,
                    w: w as u16,
                    h: h as u16,
                    off: raw.len() as u32,
                    len: (row_bytes * h) as u32,
                });
                for row in y..y + h {
                    let start = row * stride + x * 4;
                    raw.extend_from_slice(&pixels[start..start + row_bytes]);
                }
            }
            Cow::Owned(raw)
        };
        let begin = FrameBegin {
            frame_id: self.frame_id,
            width: self.width,
            height: self.height,
            stride: stride as u32,
            fmt: codec::FMT_BGRA,
            chunks: 1,
            comp: 0,
            crc: util::crc32(&payload),
            monitor: 0,
            ts_ms: util::now_ms(),
            mode: if full {
                FrameMode::Full
            } else {
                FrameMode::Tiles
            } as u8,
            tile: codec::TILE as u16,
            tile_count: tiles.len() as u16,
        };
        Some(Update {
            begin,
            tiles,
            payload,
        })
    }
}
