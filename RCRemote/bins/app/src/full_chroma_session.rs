//! Per-session full-chroma encoders. Transport generations remain owned by the host.
use crate::full_chroma;
use rcremote::{
    codec::{FrameBegin, FrameMode, FMT_BGRA},
    proto::*,
    quic::video::Sender,
    util,
};
use std::time::{Duration, Instant};

pub(crate) fn is_full_chroma(codec: u8) -> bool {
    matches!(codec, VIDEO_CODEC_H264_444 | VIDEO_CODEC_AVC444)
}

// The transport ACK can arrive before FFmpeg starts producing pictures.
// For the first 1.3 s after an ACK, allow at most three deltas before normal
// pacing resumes. This leaves room for the IDR in the four-picture receive
// queue and covers the backend's 1.2 s decoder startup budget.
const STARTUP_GRACE: Duration = Duration::from_millis(1_300);
const STARTUP_DELTA_INTERVAL: Duration = Duration::from_millis(325);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum IdrStatus {
    Ready,
    Wait,
    Recover,
}

#[derive(Default)]
pub(crate) struct IdrGate {
    pending: Option<PendingIdr>,
    startup: Option<(Instant, Instant)>,
}

struct PendingIdr {
    epoch: u32,
    id: u32,
    deadline: Instant,
    cold: bool,
}

impl IdrGate {
    pub fn sent_idr(&mut self, epoch: u32, id: u32, deadline: Instant, cold: bool) {
        self.pending = Some(PendingIdr {
            epoch,
            id,
            deadline,
            cold,
        });
        self.startup = None;
    }

    pub fn sent_delta(&mut self, now: Instant) {
        if let Some((_, next)) = self.startup.as_mut() {
            *next = now + STARTUP_DELTA_INTERVAL;
        }
    }

    pub fn poll(&mut self, video: &Sender, epoch: u32, now: Instant) -> IdrStatus {
        let (confirmed, failed) = video.take_frame_status(epoch);
        self.observe(epoch, confirmed, failed, now)
    }

    fn observe(
        &mut self,
        epoch: u32,
        confirmed: Option<u32>,
        failed: Option<u32>,
        now: Instant,
    ) -> IdrStatus {
        if let Some(pending) = self.pending.as_ref() {
            if pending.epoch != epoch {
                *self = Self::default();
            } else if confirmed == Some(pending.id) {
                if pending.cold {
                    self.startup = Some((now + STARTUP_GRACE, now + STARTUP_DELTA_INTERVAL));
                }
                self.pending = None;
            } else if failed == Some(pending.id) || now >= pending.deadline {
                *self = Self::default();
                return IdrStatus::Recover;
            } else {
                return IdrStatus::Wait;
            }
        }
        if failed.is_some() {
            *self = Self::default();
            return IdrStatus::Recover;
        }
        if let Some((until, next)) = self.startup {
            if now >= until {
                self.startup = None;
            } else if now < next {
                return IdrStatus::Wait;
            }
        }
        IdrStatus::Ready
    }
}

#[derive(Default)]
pub(crate) struct Encoder {
    stream: Option<(Settings, full_chroma::Encoder)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Settings {
    codec: u8,
    size: [u32; 2],
    fps: u32,
    kbps: u32,
}

pub(crate) struct Encoded {
    pub begin: FrameBegin,
    pub bytes: Vec<u8>,
}

impl Encoder {
    #[allow(clippy::too_many_arguments)]
    pub fn encode(
        &mut self,
        codec: u8,
        size: [u32; 2],
        fps: u32,
        kbps: u32,
        pixels: &[u8],
        refresh: bool,
        id: u32,
        monitor: u8,
    ) -> Result<Encoded, String> {
        if !is_full_chroma(codec) {
            return Err("Unsupported full-chroma codec".into());
        }
        let width = u16::try_from(size[0]).map_err(|_| "Frame width exceeds protocol limit")?;
        let height = u16::try_from(size[1]).map_err(|_| "Frame height exceeds protocol limit")?;
        // The transport uses zero to request an automatically chosen bitrate.
        let kbps = if kbps == 0 {
            (u64::from(size[0]) * u64::from(size[1]) * u64::from(fps))
                .div_ceil(10_000)
                .clamp(1_200, 500_000) as u32
        } else {
            kbps
        };
        let settings = Settings {
            codec,
            size,
            fps,
            kbps,
        };

        // Publish the encoder back into the session only after the access unit
        // can be sent. An error may have advanced one or both prediction chains.
        let (mut encoder, keyframe) = match self.stream.take() {
            Some((active, encoder)) if active == settings => (encoder, refresh),
            _ => (full_chroma::Encoder::new(codec, size, fps, kbps)?, true),
        };
        let output = encoder.encode(pixels, keyframe)?;
        if keyframe && !output.keyframe {
            return Err("Full-chroma recovery did not produce an independent frame".into());
        }
        let mode = match (codec, output.keyframe) {
            (VIDEO_CODEC_H264_444, true) => FrameMode::H264444Key,
            (VIDEO_CODEC_H264_444, false) => FrameMode::H264444Delta,
            (VIDEO_CODEC_AVC444, true) => FrameMode::Avc444Key,
            (VIDEO_CODEC_AVC444, false) => FrameMode::Avc444Delta,
            _ => return Err("Unsupported full-chroma codec".into()),
        };
        if output.data.is_empty() || output.data.len() > rcremote::assembler::MAX_FRAME_BYTES {
            return Err("Full-chroma frame exceeds protocol limit".into());
        }
        self.stream = Some((settings, encoder));
        Ok(Encoded {
            begin: FrameBegin {
                frame_id: id,
                width,
                height,
                stride: size[0] * 4,
                fmt: FMT_BGRA,
                chunks: 0,
                comp: 0,
                crc: util::crc32(&output.data),
                monitor,
                ts_ms: util::now_ms(),
                mode: mode as u8,
                tile: 0,
                tile_count: 0,
            },
            bytes: output.data,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idr_gate_waits_for_the_exact_ack_and_paces_a_cold_decoder() {
        let mut gate = IdrGate::default();
        let now = Instant::now();
        let ack = now + Duration::from_millis(47);
        gate.sent_idr(5, 0, now + Duration::from_millis(750), true);
        assert_eq!(gate.observe(5, Some(u32::MAX), None, ack), IdrStatus::Wait);
        assert_eq!(gate.observe(5, Some(0), None, ack), IdrStatus::Wait);

        for step in 1..=3 {
            let send_at = ack + STARTUP_DELTA_INTERVAL * step;
            assert_eq!(
                gate.observe(5, Some(0), None, send_at - Duration::from_millis(1)),
                IdrStatus::Wait
            );
            assert_eq!(gate.observe(5, Some(0), None, send_at), IdrStatus::Ready);
            gate.sent_delta(send_at);
        }
        assert_eq!(
            gate.observe(5, Some(0), None, ack + STARTUP_GRACE),
            IdrStatus::Ready
        );
        assert_eq!(
            gate.observe(5, Some(0), None, ack + STARTUP_GRACE),
            IdrStatus::Ready
        );
    }

    #[test]
    fn idr_gate_recovers_on_failed_or_missing_ack_and_resets_on_epoch_change() {
        let mut gate = IdrGate::default();
        let now = Instant::now();
        let deadline = now + Duration::from_millis(750);
        gate.sent_idr(2, 40, deadline, true);
        assert_eq!(gate.observe(2, None, Some(39), now), IdrStatus::Wait);
        assert_eq!(gate.observe(2, None, Some(40), now), IdrStatus::Recover);
        gate.sent_idr(2, 41, deadline, true);
        assert_eq!(
            gate.observe(2, Some(40), None, deadline),
            IdrStatus::Recover
        );
        gate.sent_idr(2, 42, deadline, true);
        assert_eq!(gate.observe(3, None, None, now), IdrStatus::Ready);
        gate.sent_idr(3, 1, deadline, false);
        assert_eq!(gate.observe(3, Some(1), None, now), IdrStatus::Ready);
        assert_eq!(gate.observe(3, Some(1), Some(2), now), IdrStatus::Recover);
    }

    #[test]
    fn rejects_out_of_range_dimensions_before_computing_automatic_bitrate() {
        let mut encoder = Encoder::default();
        let error = encoder
            .encode(
                VIDEO_CODEC_AVC444,
                [u32::MAX; 2],
                u32::MAX,
                0,
                &[],
                false,
                0,
                0,
            )
            .err()
            .unwrap();
        assert_eq!(error, "Frame width exceeds protocol limit");
    }

    #[test]
    #[ignore = "requires an external FFmpeg with libx264"]
    fn ffmpeg_encoder_rebuilds_on_settings_change_refresh_and_failure() {
        assert!(full_chroma::wait_detection(Duration::from_secs(5)));
        let mut encoder = Encoder::default();
        let size = [101, 67];
        let codec = VIDEO_CODEC_AVC444;
        let pixels = [210, 140, 45, 255].repeat(101 * 67);
        let frames = [
            (VIDEO_CODEC_H264_444, [97, 65], 30, 0, false, true),
            (VIDEO_CODEC_H264_444, [97, 65], 30, 1_200, false, false),
            (VIDEO_CODEC_H264_444, [97, 65], 30, 4_000, false, true),
            (VIDEO_CODEC_H264_444, [97, 65], 60, 4_000, false, true),
            (VIDEO_CODEC_H264_444, size, 60, 4_000, false, true),
            (codec, size, 60, 4_000, false, true),
            (codec, size, 60, 4_000, false, false),
            (codec, size, 60, 4_000, true, true),
        ];
        for (i, (codec, size, fps, kbps, refresh, keyframe)) in frames.into_iter().enumerate() {
            let pixels = &pixels[..(size[0] * size[1] * 4) as usize];
            let frame = encoder
                .encode(codec, size, fps, kbps, pixels, refresh, i as u32, 2)
                .unwrap();
            assert_eq!(frame.begin.video_codec(), Some(codec));
            assert_eq!(frame.begin.is_keyframe(), keyframe);
            assert_eq!(frame.begin.frame_id, i as u32);
            assert_eq!(frame.begin.monitor, 2);
            assert_eq!(frame.begin.stride, size[0] * 4);
            assert_eq!(
                [u32::from(frame.begin.width), u32::from(frame.begin.height)],
                size
            );
            assert_eq!(frame.begin.crc, util::crc32(&frame.bytes));
        }
        assert!(encoder
            .encode(codec, size, 60, 4_000, &[], false, 8, 2)
            .is_err());
        let after_error = encoder
            .encode(codec, size, 60, 4_000, &pixels, false, 8, 2)
            .unwrap();
        assert!(after_error.begin.is_keyframe());
    }
}
