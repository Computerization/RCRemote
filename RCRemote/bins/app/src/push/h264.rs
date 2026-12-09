use super::{Picture, PreparedFrame};
use crate::hardware_video::{AccessUnit, Encoder};
use rcremote::{
    codec::{self, FrameBegin, FrameMode},
    util,
};
use std::sync::Arc;

const MAX_BUFFERED_INPUTS: u8 = 4;

struct Recovery {
    requested_pts: Option<i64>,
    inputs_left: u8,
    reused_encoder: bool,
}

#[derive(Default)]
struct EncodeProgress {
    buffered: u8,
    recovery: Option<Recovery>,
    recovered_at: Option<i64>,
}

impl EncodeProgress {
    fn start_recovery(&mut self, reused_encoder: bool) -> bool {
        if self.recovery.is_some() {
            return false;
        }
        self.recovery = Some(Recovery {
            requested_pts: None,
            // A reused encoder may still return four older outputs in addition
            // to four empty pushes before emitting the requested sample.
            inputs_left: if reused_encoder {
                2 * MAX_BUFFERED_INPUTS + 1
            } else {
                MAX_BUFFERED_INPUTS + 1
            },
            reused_encoder,
        });
        true
    }

    fn accept_output(&mut self, input_pts: i64, output: Option<(i64, bool)>) -> Result<bool, ()> {
        if output.is_some() {
            self.buffered = 0;
        } else {
            self.buffered += 1;
        }

        let Some(recovery) = &mut self.recovery else {
            return if self.buffered <= MAX_BUFFERED_INPUTS {
                Ok(output
                    .is_some_and(|(pts, _)| self.recovered_at.is_none_or(|floor| pts >= floor)))
            } else {
                Err(())
            };
        };
        let requested_pts = *recovery.requested_pts.get_or_insert(input_pts);
        if let Some((pts, idr)) = output {
            if pts == requested_pts && idr {
                self.recovered_at = Some(pts);
                self.recovery = None;
                return Ok(true);
            }
            // A delta for the requested input or an output ahead of it leaves
            // no safe reference chain to resume from on this encoder.
            if pts >= requested_pts {
                return Err(());
            }
        }
        recovery.inputs_left -= 1;
        if recovery.inputs_left == 0 {
            Err(())
        } else {
            Ok(false)
        }
    }
}

struct ActiveEncoder {
    encoder: Encoder,
    format: (u32, u32, u32),
    bitrate: u32,
    bitrate_change_pts: Option<i64>,
}

#[derive(Default)]
pub(super) struct HardwareStream {
    encoder: Option<ActiveEncoder>,
    progress: EncodeProgress,
    capture_pts: Option<i64>,
    trailing: u8,
}

impl HardwareStream {
    pub(super) fn needs_input(&self) -> bool {
        self.progress.buffered != 0
            || self.progress.recovery.is_some()
            || self.capture_pts.is_some()
            || self.trailing != 0
            || self
                .encoder
                .as_ref()
                .is_some_and(|active| active.bitrate_change_pts.is_some())
    }

    fn encode(
        &mut self,
        picture: Picture,
        data: &[u8],
        fps: u32,
        target: u32,
        keyframe: bool,
        fresh_capture: bool,
    ) -> Result<Option<AccessUnit>, ()> {
        let format = (picture.width as u32, picture.height as u32, fps);
        let mut retuned = false;
        if let Some(active) = &mut self.encoder {
            if active.format != format {
                *self = Self::default();
            } else if active.bitrate != target {
                if active.encoder.set_bitrate(target) {
                    active.bitrate = target;
                    retuned = true;
                } else {
                    *self = Self::default();
                }
            }
        }
        loop {
            let reused_encoder = self.encoder.is_some();
            let active = match &mut self.encoder {
                Some(active) => active,
                slot @ None => slot.insert(ActiveEncoder {
                    encoder: Encoder::new(format.0, format.1, fps, target).ok_or(())?,
                    format,
                    bitrate: target,
                    bitrate_change_pts: None,
                }),
            };
            let starting_recovery =
                (keyframe || !reused_encoder) && self.progress.start_recovery(reused_encoder);
            // A fresh prediction chain already needs an IDR on its first input.
            // It can recover even when the driver rejects ForceKeyFrame.
            let force_idr = starting_recovery && reused_encoder;
            let applying_bitrate = std::mem::take(&mut retuned);
            let retry_with_new_encoder = reused_encoder
                && (applying_bitrate
                    || active.bitrate_change_pts.is_some()
                    || self
                        .progress
                        .recovery
                        .as_ref()
                        .is_some_and(|r| r.reused_encoder));
            let output = active
                .encoder
                .push(data, picture.stride() as u32, force_idr);
            match output.and_then(|(input_pts, unit)| {
                // A transform can accept SetValue and fail later when it
                // produces the first sample submitted at the new rate.
                if applying_bitrate {
                    active.bitrate_change_pts = Some(input_pts);
                }
                if active
                    .bitrate_change_pts
                    .zip(unit.as_ref())
                    .is_some_and(|(pts, unit)| unit.pts >= pts)
                {
                    active.bitrate_change_pts = None;
                }
                if fresh_capture || starting_recovery {
                    self.capture_pts = Some(input_pts);
                }
                let send = self
                    .progress
                    .accept_output(input_pts, unit.as_ref().map(|unit| (unit.pts, unit.idr)))?;
                let unit = unit.filter(|_| send);
                if let (Some(unit), Some(capture_pts)) = (&unit, self.capture_pts) {
                    if unit.pts >= capture_pts {
                        self.capture_pts = None;
                        self.trailing = 2;
                    }
                }
                Ok(unit)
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
        let Some(unit) = self.encode(picture, &data, fps, target, keyframe, fresh_capture)? else {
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
        motion_rate.min((u64::from(relay_limit) * 85 / 100) as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_skips_older_output_even_if_it_is_an_idr() {
        let mut progress = EncodeProgress::default();
        assert!(progress.start_recovery(true));
        assert_eq!(progress.accept_output(40, Some((20, true))), Ok(false));
        assert!(!progress.start_recovery(true));
        assert_eq!(progress.accept_output(50, Some((40, true))), Ok(true));
        assert_eq!(progress.accept_output(60, Some((30, false))), Ok(false));
        assert_eq!(progress.accept_output(70, Some((50, false))), Ok(true));
    }

    #[test]
    fn recovery_rejects_a_delta_for_the_forced_sample_or_a_later_idr() {
        let mut progress = EncodeProgress::default();
        assert!(progress.start_recovery(true));
        assert_eq!(progress.accept_output(20, Some((20, false))), Err(()));

        let mut progress = EncodeProgress::default();
        assert!(progress.start_recovery(true));
        assert_eq!(progress.accept_output(20, None), Ok(false));
        assert_eq!(progress.accept_output(30, Some((30, true))), Err(()));
    }

    #[test]
    fn recovery_allows_four_old_outputs_and_an_empty_push() {
        let mut progress = EncodeProgress::default();
        assert!(progress.start_recovery(true));
        for (input, old) in (40..44).zip(36..40) {
            assert_eq!(progress.accept_output(input, Some((old, true))), Ok(false));
        }
        assert_eq!(progress.accept_output(44, None), Ok(false));
        assert_eq!(progress.accept_output(45, Some((40, true))), Ok(true));
    }

    #[test]
    fn reused_encoder_has_a_bounded_wait_for_recovery() {
        let mut progress = EncodeProgress::default();
        assert!(progress.start_recovery(true));
        for input in 0..i64::from(2 * MAX_BUFFERED_INPUTS) {
            assert_eq!(progress.accept_output(input, None), Ok(false));
        }
        assert_eq!(progress.accept_output(8, None), Err(()));
    }

    #[test]
    fn fresh_encoder_can_return_an_idr_after_four_buffered_pushes() {
        let mut progress = EncodeProgress::default();
        assert!(progress.start_recovery(false));
        for input in 0..i64::from(MAX_BUFFERED_INPUTS) {
            assert_eq!(progress.accept_output(input, None), Ok(false));
            assert!(!progress.start_recovery(false));
        }
        assert_eq!(progress.accept_output(4, Some((0, true))), Ok(true));
    }
}
