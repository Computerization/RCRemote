use super::{Picture, PreparedFrame};
use crate::hardware_video::Encoder;
use rcremote::{
    codec::{self, FrameBegin, FrameMode},
    util,
};
use std::sync::Arc;

#[derive(Default)]
pub(super) struct HardwareStream {
    encoder: Option<Encoder>,
    buffered: u8,
    trailing: u8,
}

impl HardwareStream {
    pub(super) fn needs_input(&self) -> bool {
        self.buffered != 0 || self.trailing != 0
    }

    pub(super) fn prepare(
        &mut self,
        picture: Picture,
        data: Arc<Vec<u8>>,
        settings: (u32, u32),
        frame_id: u32,
        monitor: u8,
        keyframe: bool,
        fresh_capture: bool,
    ) -> Result<Option<PreparedFrame>, ()> {
        let width = picture.width as u32;
        let height = picture.height as u32;
        let (fps, limit) = settings;
        let target = target_bitrate(width, height, fps, limit);
        if self.encoder.is_none() {
            self.encoder = Some(Encoder::new(width, height, fps, target).ok_or(())?);
        }
        let stride = picture.stride() as u32;
        let force_idr = keyframe && self.buffered == 0;
        // Some low-latency decoders still hold the last sample. Send two
        // duplicates after the screen stops changing so the last change is visible.
        self.trailing = if fresh_capture { 2 } else { self.trailing.saturating_sub(1) };
        let output = self
            .encoder
            .as_mut()
            .unwrap()
            .push(&data, stride, force_idr)?;
        let Some(unit) = output else {
            self.buffered += 1;
            return if self.buffered <= 4 {
                Ok(None)
            } else {
                Err(())
            };
        };
        self.buffered = 0;
        if keyframe && !unit.idr {
            return Err(());
        }
        if keyframe {
            self.trailing = 2;
        }
        let begin = FrameBegin {
            frame_id,
            width: width as u16,
            height: height as u16,
            stride,
            fmt: codec::FMT_BGRA,
            chunks: 0,
            comp: 0,
            crc: util::crc32(&unit.bytes),
            monitor,
            ts_ms: util::now_ms(),
            mode: if unit.idr {
                FrameMode::H264Key
            } else {
                FrameMode::H264Delta
            } as u8,
            tile: 0,
            tile_count: 0,
        };
        Ok(Some(PreparedFrame {
            begin,
            tiles: Vec::new(),
            payload: unit.bytes,
            data,
            picture,
            next_tile: 0,
        }))
    }
}

fn target_bitrate(width: u32, height: u32, fps: u32, relay_limit: u32) -> u32 {
    // About 0.05 bits per pixel per frame. Leave room for variable frame sizes
    // within the same negotiated relay budget; direct sessions need no limiter.
    let pixels_per_second = u64::from(width) * u64::from(height) * u64::from(fps);
    let motion_rate = pixels_per_second.div_ceil(20_000).clamp(1_200, 60_000) as u32;
    if relay_limit == 0 {
        motion_rate
    } else {
        motion_rate.min(relay_limit * 85 / 100)
    }
}
