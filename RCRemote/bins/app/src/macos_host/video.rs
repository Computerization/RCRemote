use super::{
    control::{self, Controls},
    desktop::{self, Update},
    vt, Desktop,
};
use crate::tr;
use rcremote::codec::{self, FrameBegin, FrameMode};
use rcremote::proto::{
    VIDEO_CODEC_DESKTOP, VIDEO_CODEC_H264, VIDEO_CODEC_HEVC, VIDEO_CODEC_LOSSLESS, VIDEO_CODEC_RAW,
};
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

// One outstanding capture per session. Do not wait seconds for an obsolete
// raw frame; if the link cannot sustain it, return to compressed tiles.
const FRAME_BUDGET: Duration = Duration::from_millis(750);

fn fallback(
    state: &Controls,
    writer: &std::sync::Mutex<rcremote::net::ConnWriter>,
    failed: u8,
) -> Result<(), String> {
    if state
        .codec
        .compare_exchange(
            failed,
            VIDEO_CODEC_DESKTOP,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_ok()
    {
        state.keyframe.store(true, Ordering::Release);
        control::announce(writer, VIDEO_CODEC_DESKTOP)?;
    }
    Ok(())
}

impl Encoder {
    pub(super) fn new(width: u16, height: u16) -> Self {
        Self {
            width,
            height,
            frame_id: 1,
            previous: Vec::new(),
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
        let mut pixels = Vec::new();
        let mut surface = None;
        let mut hardware = None;
        let mut active = VIDEO_CODEC_DESKTOP;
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
                            pixels.clear();
                            surface = None;
                            hardware = None;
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

            let mode = state.codec.load(Ordering::Acquire);
            if mode != active {
                desktop.refresh();
                surface = None;
                hardware = None;
                sent_frame = false;
                pending_pixels = false;
                started = Instant::now();
                active = mode;
                if matches!(mode, VIDEO_CODEC_H264 | VIDEO_CODEC_HEVC) {
                    // Do not retain two CPU canvases while encoding surfaces.
                    pixels = Vec::new();
                    self.previous = Vec::new();
                }
            }
            let vt_mode = matches!(mode, VIDEO_CODEC_H264 | VIDEO_CODEC_HEVC);
            if vt_mode {
                if let Some(latest) = desktop.read_surface()? {
                    surface = Some(latest);
                    pending_pixels = true;
                }
            } else {
                let len = usize::from(self.width) * usize::from(self.height) * 4;
                pixels.resize(len, 0);
                self.previous.resize(len, 0);
                pending_pixels |= desktop.read(&mut pixels)?;
            }
            if !pending_pixels && !sent_frame {
                if started.elapsed() > Duration::from_secs(5) {
                    if vt_mode {
                        fallback(state, writer, mode)?;
                        continue;
                    }
                    return Err(tr!(
                        "未收到 Mac 屏幕画面。",
                        "No frames arrived from the Mac display."
                    )
                    .into());
                }
                continue;
            }
            let recovery =
                state.keyframe.swap(false, Ordering::AcqRel) | video.needs_keyframe() | !sent_frame;
            if !pending_pixels && !recovery {
                continue;
            }
            let now = Instant::now();
            next_slot = (next_slot + interval).max(now + interval * 3 / 4);
            let update = if vt_mode {
                let Some(pixel) = surface.as_ref() else {
                    continue;
                };
                let fps = state.fps.load(Ordering::Relaxed);
                let kbps = state.kbps.load(Ordering::Relaxed);
                let result = (|| {
                    if hardware.is_none() {
                        hardware = Some(vt::Encoder::new(
                            self.width,
                            self.height,
                            mode == VIDEO_CODEC_HEVC,
                        )?);
                    }
                    hardware
                        .as_mut()
                        .unwrap()
                        .encode(pixel.0, fps, kbps, recovery)
                })();
                match result {
                    Ok((packet, idr)) if idr || !recovery => {
                        self.encoded(packet, idr, mode == VIDEO_CODEC_HEVC)
                    }
                    other => {
                        let reason = other.err().unwrap_or_else(|| "IDR missing".into());
                        rcremote::warn2!("[mac-host] VideoToolbox fallback: {reason}");
                        fallback(state, writer, mode)?;
                        continue;
                    }
                }
            } else {
                let current = if pending_pixels {
                    &pixels
                } else {
                    &self.previous
                };
                let Some(update) = desktop::encode(
                    current,
                    &self.previous,
                    self.width,
                    self.height,
                    self.frame_id,
                    recovery,
                    mode == VIDEO_CODEC_RAW,
                    mode == VIDEO_CODEC_LOSSLESS,
                ) else {
                    pending_pixels = false;
                    continue;
                };
                update
            };
            if state.done.load(Ordering::Acquire) || attempt.is_cancelled() {
                break;
            }
            if state.codec.load(Ordering::Acquire) != mode {
                state.keyframe.store(true, Ordering::Release);
                continue;
            }
            let result = match update.payload {
                Cow::Borrowed(bytes) => video.send(
                    epoch,
                    &update.begin,
                    &update.tiles,
                    bytes,
                    FRAME_BUDGET,
                    false,
                ),
                Cow::Owned(bytes) => video.send_owned(
                    epoch,
                    &update.begin,
                    &update.tiles,
                    bytes,
                    FRAME_BUDGET,
                    false,
                ),
            };
            let Ok(report) = result else { break };
            self.frame_id = self.frame_id.wrapping_add(1);
            if report.delivered {
                sent_frame = true;
                if pending_pixels && !vt_mode {
                    std::mem::swap(&mut self.previous, &mut pixels);
                }
                pending_pixels = false;
            } else {
                if mode == VIDEO_CODEC_RAW {
                    fallback(state, writer, mode)?;
                }
                state.keyframe.store(true, Ordering::Release);
            }
        }
        Ok(())
    }

    fn encoded(&self, packet: Vec<u8>, idr: bool, hevc: bool) -> Update<'static> {
        let begin = FrameBegin {
            frame_id: self.frame_id,
            width: self.width,
            height: self.height,
            stride: u32::from(self.width) * 4,
            fmt: codec::FMT_BGRA,
            chunks: 0,
            comp: 0,
            crc: util::crc32(&packet),
            monitor: 0,
            ts_ms: util::now_ms(),
            mode: if hevc {
                if idr {
                    FrameMode::HevcKey
                } else {
                    FrameMode::HevcDelta
                }
            } else if idr {
                FrameMode::H264Key
            } else {
                FrameMode::H264Delta
            } as u8,
            tile: 0,
            tile_count: 0,
        };
        Update {
            begin,
            tiles: Vec::new(),
            payload: Cow::Owned(packet),
        }
    }
}
