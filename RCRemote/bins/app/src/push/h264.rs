use super::{Picture, PreparedFrame};
use crate::hardware_video::{AccessUnit, Encoder};
use rcremote::{
    codec::{self, FrameBegin, FrameMode},
    util,
};
use std::sync::Arc;

const MAX_BUFFERED_INPUTS: u8 = 4;

struct Recovery {
    older_outputs: u8,
    inputs_left: u8,
    reused_encoder: bool,
}

#[derive(Default)]
struct EncodeProgress {
    outstanding: u8,
    buffered: u8,
    recovery: Option<Recovery>,
}

impl EncodeProgress {
    fn start_recovery(&mut self, reused_encoder: bool) -> bool {
        if self.recovery.is_some() {
            return false;
        }
        self.recovery = Some(Recovery {
            older_outputs: self.outstanding,
            inputs_left: MAX_BUFFERED_INPUTS + 1,
            reused_encoder,
        });
        true
    }

    fn accept_output(&mut self, idr: Option<bool>) -> Result<bool, ()> {
        // Each successful push submits one input and returns at most one
        // output. Receiving one does not drain the outstanding samples.
        if idr.is_some() {
            self.buffered = 0;
        } else {
            self.outstanding += 1;
            self.buffered += 1;
        }

        let Some(recovery) = &mut self.recovery else {
            return if self.buffered <= MAX_BUFFERED_INPUTS {
                Ok(idr.is_some())
            } else {
                Err(())
            };
        };
        if let Some(idr) = idr {
            // Native output is ordered. Only the requested sample can start
            // this recovery, even if an older queued sample was also an IDR.
            if recovery.older_outputs == 0 {
                if !idr {
                    return Err(());
                }
                self.recovery = None;
                return Ok(true);
            }
            recovery.older_outputs -= 1;
        }
        recovery.inputs_left -= 1;
        if recovery.inputs_left == 0 {
            Err(())
        } else {
            Ok(false)
        }
    }
}

#[derive(Default)]
pub(super) struct HardwareStream {
    encoder: Option<Encoder>,
    progress: EncodeProgress,
    trailing: u8,
}

impl HardwareStream {
    pub(super) fn needs_input(&self) -> bool {
        self.progress.buffered != 0 || self.progress.recovery.is_some() || self.trailing != 0
    }

    fn encode(
        &mut self,
        picture: Picture,
        data: &[u8],
        fps: u32,
        target: u32,
        keyframe: bool,
    ) -> Result<Option<AccessUnit>, ()> {
        loop {
            let starting_recovery = keyframe && self.progress.recovery.is_none();
            if starting_recovery && self.progress.outstanding > MAX_BUFFERED_INPUTS {
                // The forced sample cannot surface within the recovery budget.
                *self = Self::default();
            }
            let reused_encoder = self.encoder.is_some();
            if !reused_encoder {
                self.encoder = Some(
                    Encoder::new(picture.width as u32, picture.height as u32, fps, target)
                        .ok_or(())?,
                );
            }
            let force_idr = keyframe && self.progress.start_recovery(reused_encoder);
            let retry_with_new_encoder = self
                .progress
                .recovery
                .as_ref()
                .is_some_and(|r| r.reused_encoder);
            let output =
                self.encoder
                    .as_mut()
                    .unwrap()
                    .push(data, picture.stride() as u32, force_idr);
            match output.and_then(|unit| {
                let send = self
                    .progress
                    .accept_output(unit.as_ref().map(|unit| unit.idr))?;
                Ok(unit.filter(|_| send))
            }) {
                // Retry on a fresh encoder once, including when the reused
                // transform rejected the control call or ignored the force.
                Err(()) if retry_with_new_encoder => *self = Self::default(),
                result => return result,
            }
        }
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
        // Some low-latency decoders still hold the last sample. Send two
        // duplicates after the screen stops changing so the last change is visible.
        self.trailing = if fresh_capture {
            2
        } else {
            self.trailing.saturating_sub(1)
        };
        let Some(unit) = self.encode(picture, &data, fps, target, keyframe)? else {
            return Ok(None);
        };
        if keyframe {
            self.trailing = 2;
        }
        let begin = FrameBegin {
            frame_id,
            width: width as u16,
            height: height as u16,
            stride: picture.stride() as u32,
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

pub(super) fn target_bitrate(width: u32, height: u32, fps: u32, relay_limit: u32) -> u32 {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_skips_older_output_even_if_it_is_an_idr() {
        let mut progress = EncodeProgress::default();
        assert_eq!(progress.accept_output(None), Ok(false));
        assert_eq!(progress.accept_output(Some(false)), Ok(true));
        assert_eq!(progress.accept_output(None), Ok(false));

        assert!(progress.start_recovery(true));
        assert_eq!(progress.accept_output(Some(true)), Ok(false));
        assert!(!progress.start_recovery(true));
        assert_eq!(progress.accept_output(Some(false)), Ok(false));
        assert!(!progress.start_recovery(true));
        assert_eq!(progress.accept_output(Some(true)), Ok(true));
        assert_eq!(progress.accept_output(Some(false)), Ok(true));
    }

    #[test]
    fn recovery_rejects_a_delta_for_the_forced_sample() {
        let mut progress = EncodeProgress::default();
        assert!(progress.start_recovery(true));
        assert_eq!(progress.accept_output(Some(false)), Err(()));
    }

    #[test]
    fn recovery_has_one_budget_for_old_and_missing_outputs() {
        let mut progress = EncodeProgress::default();
        assert_eq!(progress.accept_output(None), Ok(false));
        assert!(progress.start_recovery(true));
        for _ in 0..MAX_BUFFERED_INPUTS - 1 {
            assert_eq!(progress.accept_output(None), Ok(false));
        }
        assert_eq!(progress.accept_output(Some(false)), Ok(false));
        assert_eq!(progress.accept_output(None), Err(()));
    }

    #[test]
    fn fresh_encoder_can_return_an_idr_after_four_buffered_pushes() {
        let mut progress = EncodeProgress::default();
        assert!(progress.start_recovery(false));
        for _ in 0..MAX_BUFFERED_INPUTS {
            assert_eq!(progress.accept_output(None), Ok(false));
            assert!(!progress.start_recovery(false));
        }
        assert_eq!(progress.accept_output(Some(true)), Ok(true));
    }
}
