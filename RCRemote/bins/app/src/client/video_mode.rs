//! Per-connection codec negotiation. A capability is never inferred from the
//! peer version; older peers see only the desktop and H.264 wire values.
use super::{ClientHandle, Outbox, VideoCodecSelection};
use rcremote::proto::{
    VIDEO_CODEC_DESKTOP, VIDEO_CODEC_H264, VIDEO_CODEC_HEVC, VIDEO_CODEC_LOSSLESS, VIDEO_CODEC_RAW,
};
use std::sync::{
    atomic::{AtomicU8, Ordering},
    Mutex,
};
use std::time::Instant;

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) enum VideoMode {
    #[default]
    Auto,
    H264,
    Hevc,
    Lossless,
    Raw,
}

#[derive(Default)]
pub(super) struct Modes {
    capabilities: AtomicU8,
    pub(super) wire: AtomicU8,
    requested: Mutex<VideoMode>,
}

fn local_decoder(codec: u8) -> bool {
    match codec {
        #[cfg(windows)]
        VIDEO_CODEC_H264 => crate::hardware_video::available(),
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        VIDEO_CODEC_H264 => super::video_decode::h264_decode_available(),
        #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
        VIDEO_CODEC_HEVC => {
            static AVAILABLE: std::sync::LazyLock<bool> =
                std::sync::LazyLock::new(super::video_decode::hevc_decode_available);
            *AVAILABLE
        }
        VIDEO_CODEC_LOSSLESS | VIDEO_CODEC_RAW => true,
        _ => false,
    }
}

impl Modes {
    #[cfg(test)]
    pub(super) fn test_caps(&self, caps: u8) {
        self.capabilities.store(caps, Ordering::Release);
    }

    pub(super) fn advertise(&self, codec: u8, direct: bool) -> bool {
        if (codec == VIDEO_CODEC_RAW && !direct) || !local_decoder(codec) {
            return false;
        }
        let bit = 1 << codec;
        self.capabilities.fetch_or(bit, Ordering::AcqRel) & bit == 0
    }
    fn resolve(&self, mode: VideoMode) -> Option<u8> {
        let caps = self.capabilities.load(Ordering::Acquire);
        let supported = |id: u8| caps & (1u8 << id) != 0;
        let id = match mode {
            VideoMode::Auto => {
                return Some(
                    [VIDEO_CODEC_H264, VIDEO_CODEC_HEVC]
                        .into_iter()
                        .find(|&id| supported(id))
                        .unwrap_or(VIDEO_CODEC_DESKTOP),
                )
            }
            VideoMode::H264 => VIDEO_CODEC_H264,
            VideoMode::Hevc => VIDEO_CODEC_HEVC,
            VideoMode::Raw => VIDEO_CODEC_RAW,
            VideoMode::Lossless => VIDEO_CODEC_LOSSLESS,
        };
        supported(id).then_some(id)
    }
    pub(super) fn fallback(&self) {
        self.wire.store(VIDEO_CODEC_DESKTOP, Ordering::Release);
        *self.requested.lock().unwrap() = VideoMode::Auto;
    }
}

impl Outbox {
    pub(super) fn choose(&self, mode: VideoMode) {
        let Some(codec) = self.modes.resolve(mode) else {
            return;
        };
        let mut selection = self.video_codec.lock().unwrap();
        *self.modes.requested.lock().unwrap() = mode;
        if self.modes.wire.swap(codec, Ordering::AcqRel) == codec {
            return;
        }
        *selection = if matches!(codec, VIDEO_CODEC_H264 | VIDEO_CODEC_HEVC) {
            VideoCodecSelection::Starting(Instant::now())
        } else {
            VideoCodecSelection::Desktop
        };
        self.select_video_codec(codec);
    }
}

impl ClientHandle {
    pub(crate) fn video_mode(&self) -> VideoMode {
        *self.out.modes.requested.lock().unwrap()
    }
    pub(crate) fn supports_mode(&self, mode: VideoMode) -> bool {
        #[cfg(windows)]
        if mode == VideoMode::Hevc && !self.out.gpu_decode_enabled.load(Ordering::Acquire) {
            return false;
        }
        self.out.modes.resolve(mode).is_some()
    }
    pub(crate) fn set_video_mode(&self, mode: VideoMode) {
        if self.supports_mode(mode) {
            self.out.choose(mode);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_modes_require_negotiation_and_raw_never_crosses_relay() {
        let out = Outbox::default();
        assert!(!out.modes.advertise(VIDEO_CODEC_RAW, false));
        assert!(!out.modes.advertise(255, true));
        out.choose(VideoMode::Raw);
        assert!(out.queue.lock().unwrap().is_empty());
        assert!(out.modes.advertise(VIDEO_CODEC_LOSSLESS, false));
        assert!(out.modes.advertise(VIDEO_CODEC_RAW, true));
        out.choose(VideoMode::Raw);
        assert_eq!(out.modes.wire.load(Ordering::Relaxed), VIDEO_CODEC_RAW);
        out.choose(VideoMode::Lossless);
        assert_eq!(out.modes.wire.load(Ordering::Relaxed), VIDEO_CODEC_LOSSLESS);
        out.choose(VideoMode::Auto);
        assert_eq!(out.modes.wire.load(Ordering::Relaxed), VIDEO_CODEC_DESKTOP);
    }
}
