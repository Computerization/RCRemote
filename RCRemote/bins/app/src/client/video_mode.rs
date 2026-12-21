//! Per-connection codec negotiation from advertised encoders and local decoders.
use super::{ClientHandle, Outbox, VideoCodecSelection};
use rcremote::proto::{
    VIDEO_CODEC_H264_444, VIDEO_CODEC_AVC444, VIDEO_CODEC_AV1, VIDEO_CODEC_DESKTOP, VIDEO_CODEC_H264, VIDEO_CODEC_HEVC, VIDEO_CODEC_LOSSLESS, VIDEO_CODEC_RAW,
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
    Desktop,
    H264,
    Hevc,
    Av1,
    H264444,
    Avc444,
    Lossless,
    Raw,
}

impl VideoMode {
    fn wire_id(self) -> Option<u8> {
        Some(match self {
            Self::Auto => return None,
            Self::Desktop => VIDEO_CODEC_DESKTOP,
            Self::H264 => VIDEO_CODEC_H264,
            Self::Hevc => VIDEO_CODEC_HEVC,
            Self::Av1 => VIDEO_CODEC_AV1,
            Self::H264444 => VIDEO_CODEC_H264_444,
            Self::Avc444 => VIDEO_CODEC_AVC444,
            Self::Lossless => VIDEO_CODEC_LOSSLESS,
            Self::Raw => VIDEO_CODEC_RAW,
        })
    }
}

#[derive(Default)]
pub(super) struct Modes {
    capabilities: AtomicU8,
    failed: AtomicU8,
    #[cfg(test)]
    test_local: AtomicU8,
    pub(super) wire: AtomicU8,
    pub(super) active: AtomicU8,
    pub(super) requested: Mutex<VideoMode>,
}

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
fn check_decoder(codec: rcremote::hub::DiagnosticCodec, check: impl FnOnce() -> bool) -> bool {
    use crate::telemetry::codec::{diagnostic, probe};
    use rcremote::hub::{CodecResult, CodecStage};
    let start = Instant::now();
    let available = check();
    let result = if available { CodecResult::Passed } else { CodecResult::Unavailable };
    probe(diagnostic(codec, CodecStage::DecoderAvailable, result, start.elapsed()));
    available
}

pub(super) fn local_decoder(codec: u8) -> bool {
    match codec {
        #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
        VIDEO_CODEC_H264 => {
            static AVAILABLE: std::sync::LazyLock<bool> =
                std::sync::LazyLock::new(|| check_decoder(rcremote::hub::DiagnosticCodec::H264, super::video_decode::h264_decode_available));
            *AVAILABLE
        }
        #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
        VIDEO_CODEC_HEVC => {
            static AVAILABLE: std::sync::LazyLock<bool> =
                std::sync::LazyLock::new(|| check_decoder(rcremote::hub::DiagnosticCodec::Hevc, super::video_decode::hevc_decode_available));
            *AVAILABLE
        }
        #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
        VIDEO_CODEC_AV1 => {
            static AVAILABLE: std::sync::LazyLock<bool> =
                std::sync::LazyLock::new(|| check_decoder(rcremote::hub::DiagnosticCodec::Av1, super::video_decode::av1_decode_available));
            *AVAILABLE
        }
        VIDEO_CODEC_H264_444 | VIDEO_CODEC_AVC444 => crate::full_chroma::decode_available(codec),
        VIDEO_CODEC_DESKTOP | VIDEO_CODEC_LOSSLESS | VIDEO_CODEC_RAW => true,
        _ => false,
    }
}

impl Modes {
    #[cfg(test)]
    pub(super) fn test_caps(&self, caps: u8) {
        self.capabilities.store(caps, Ordering::Release);
        self.test_local_caps(caps);
    }

    #[cfg(test)]
    pub(super) fn test_local_caps(&self, caps: u8) {
        self.test_local.store(caps, Ordering::Release);
    }

    pub(super) fn advertise(&self, codec: u8, direct: bool) -> bool {
        if !matches!(codec, VIDEO_CODEC_H264 | VIDEO_CODEC_HEVC | VIDEO_CODEC_AV1 | VIDEO_CODEC_H264_444 | VIDEO_CODEC_AVC444 | VIDEO_CODEC_LOSSLESS | VIDEO_CODEC_RAW)
            || (codec == VIDEO_CODEC_RAW && !direct)
        {
            return false;
        }
        let bit = 1 << codec;
        self.capabilities.fetch_or(bit, Ordering::AcqRel) & bit == 0
    }
    fn resolve(&self, mode: VideoMode, local: impl Fn(u8) -> bool) -> Option<u8> {
        if mode == VideoMode::Desktop {
            return Some(VIDEO_CODEC_DESKTOP);
        }
        let caps = self.capabilities.load(Ordering::Acquire) & !self.failed.load(Ordering::Acquire);
        let supported = |id: u8| caps & (1u8 << id) != 0 && local(id);
        if let Some(id) = mode.wire_id() {
            supported(id).then_some(id)
        } else {
            Some(
                [VIDEO_CODEC_H264, VIDEO_CODEC_HEVC, VIDEO_CODEC_AV1]
                    .into_iter()
                    .find(|&id| supported(id))
                    .unwrap_or(VIDEO_CODEC_DESKTOP),
            )
        }
    }
    pub(super) fn mark_failed(&self, codec: u8) {
        self.failed.fetch_or(1 << codec, Ordering::AcqRel);
    }

    pub(super) fn fallback(&self) {
        self.wire.store(VIDEO_CODEC_DESKTOP, Ordering::Release);
        *self.requested.lock().unwrap() = VideoMode::Auto;
    }
}

impl Outbox {
    fn local_video_mode(&self, codec: u8) -> bool {
        #[cfg(test)]
        if self.modes.test_local.load(Ordering::Acquire) & (1 << codec) != 0 {
            return true;
        }
        #[cfg(windows)]
        if matches!(codec, VIDEO_CODEC_HEVC | VIDEO_CODEC_AV1)
            && !self.gpu_decode_enabled.load(Ordering::Acquire)
        {
            return false;
        }
        local_decoder(codec)
    }

    pub(super) fn report_video_decoders(&self) {
        let mask = [VIDEO_CODEC_H264, VIDEO_CODEC_HEVC, VIDEO_CODEC_AV1, VIDEO_CODEC_H264_444, VIDEO_CODEC_AVC444]
            .into_iter()
            .filter(|&id| self.local_video_mode(id))
            .fold(0, |mask, id| mask | (1 << id));
        self.send(rcremote::proto::MsgType::VideoCodec, vec![rcremote::proto::VIDEO_DECODER_CAPABILITIES, mask]);
    }

    pub(super) fn choose(&self, mode: VideoMode) {
        let mut selection = self.video_codec.lock().unwrap();
        self.choose_with_selection(mode, &mut selection);
    }

    // Capability refreshes must never clear failures. Only a deliberate menu
    // selection can retry one negotiated codec within this connection.
    fn choose_explicit(&self, mode: VideoMode) {
        let mut selection = self.video_codec.lock().unwrap();
        if let Some(id) = mode.wire_id().filter(|_| mode != VideoMode::Desktop) {
            let bit = 1u8 << id;
            if self.modes.capabilities.load(Ordering::Acquire) & bit == 0 || !self.local_video_mode(id) {
                return;
            }
            self.modes.failed.fetch_and(!bit, Ordering::AcqRel);
        }
        self.choose_with_selection(mode, &mut selection);
    }

    pub(super) fn choose_with_selection(&self, mode: VideoMode, selection: &mut VideoCodecSelection) {
        let Some(codec) = self.modes.resolve(mode, |id| self.local_video_mode(id)) else {
            return;
        };
        *self.modes.requested.lock().unwrap() = mode;
        if self.modes.wire.swap(codec, Ordering::AcqRel) == codec {
            return;
        }
        *selection = if matches!(codec, VIDEO_CODEC_H264 | VIDEO_CODEC_HEVC | VIDEO_CODEC_AV1 | VIDEO_CODEC_H264_444 | VIDEO_CODEC_AVC444) {
            VideoCodecSelection::Starting(Instant::now())
        } else {
            VideoCodecSelection::Desktop
        };
        if matches!(codec, VIDEO_CODEC_AV1 | VIDEO_CODEC_H264_444 | VIDEO_CODEC_AVC444) {
            self.report_video_decoders();
        }
        self.select_video_codec(codec);
    }
}

impl ClientHandle {
    pub(crate) fn video_mode(&self) -> VideoMode {
        *self.out.modes.requested.lock().unwrap()
    }
    /// The locally usable decoder and the advertised peer encoder, respectively.
    pub(crate) fn mode_support(&self, mode: VideoMode) -> (bool, bool) {
        if mode == VideoMode::Desktop {
            return (true, true);
        }
        let Some(id) = mode.wire_id() else { return (true, true) };
        let peer = self.out.modes.capabilities.load(Ordering::Acquire) & (1 << id) != 0;
        (self.out.local_video_mode(id), peer)
    }

    pub(crate) fn supports_mode(&self, mode: VideoMode) -> bool {
        self.out.modes.resolve(mode, |id| self.out.local_video_mode(id)).is_some()
    }

    pub(crate) fn video_mode_failed(&self, mode: VideoMode) -> bool {
        mode.wire_id().is_some_and(|id| self.out.modes.failed.load(Ordering::Acquire) & (1 << id) != 0)
    }

    /// Wire codec of the most recently presented frame, or desktop before any frame.
    pub(crate) fn active_video_codec(&self) -> u8 {
        self.out.modes.active.load(Ordering::Acquire)
    }

    pub(crate) fn desktop_color_enabled(&self) -> bool {
        match self.video_mode() {
            VideoMode::Desktop => true,
            VideoMode::Auto => {
                self.out.modes.wire.load(Ordering::Acquire) == VIDEO_CODEC_DESKTOP
                    && self.active_video_codec() == VIDEO_CODEC_DESKTOP
            }
            _ => false,
        }
    }
    pub(crate) fn select_video_mode_from_menu(&self, mode: VideoMode) {
        self.out.choose_explicit(mode);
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
    fn stalled_explicit_advanced_mode_falls_back_to_supported_h264() {
        let out = Outbox::default();
        let (events, _) = std::sync::mpsc::channel();
        out.modes.test_caps((1 << VIDEO_CODEC_AV1) | (1 << VIDEO_CODEC_H264));
        out.choose(VideoMode::Av1);
        let attempt = out.video_codec.lock().unwrap().attempt().unwrap();
        assert!(out.fallback_video(Some(attempt), None, true, &events, true));
        assert_eq!(out.modes.wire.load(Ordering::Acquire), VIDEO_CODEC_H264);
        assert!(!out.fallback_video(Some(attempt), None, true, &events, true));
    }

    #[test]
    fn explicit_retry_is_scoped_and_rejects_stale_failures() {
        let out = Outbox::default();
        let (events, _) = std::sync::mpsc::channel();
        out.modes.test_caps((1 << VIDEO_CODEC_HEVC) | (1 << VIDEO_CODEC_AV1) | (1 << VIDEO_CODEC_H264));
        out.choose(VideoMode::Hevc);
        let old = out.video_codec.lock().unwrap().attempt().unwrap();
        let request = out.video_codec_request.load(Ordering::Acquire);
        assert!(out.fallback_h264(Some(old), true, &events));
        assert_eq!(*out.modes.requested.lock().unwrap(), VideoMode::Desktop);
        out.modes.mark_failed(VIDEO_CODEC_AV1);
        out.choose(VideoMode::Hevc);
        assert_eq!(out.modes.wire.load(Ordering::Acquire), VIDEO_CODEC_DESKTOP);
        out.choose_explicit(VideoMode::Auto);
        assert_eq!(out.modes.wire.load(Ordering::Acquire), VIDEO_CODEC_H264);
        out.choose_explicit(VideoMode::Hevc);
        assert_eq!(out.modes.wire.load(Ordering::Acquire), VIDEO_CODEC_HEVC);
        assert_eq!(out.modes.failed.load(Ordering::Acquire), 1 << VIDEO_CODEC_AV1);
        assert!(!out.fallback_h264(Some(old), true, &events));
        assert!(!out.fallback_video(None, Some(request), true, &events, false));
        let retry = out.video_codec.lock().unwrap().attempt().unwrap();
        assert!(out.fallback_h264(Some(retry), true, &events));
        out.modes.test_caps(1 << VIDEO_CODEC_H264);
        out.choose_explicit(VideoMode::Hevc);
        assert_eq!(out.modes.wire.load(Ordering::Acquire), VIDEO_CODEC_DESKTOP);
        assert_ne!(out.modes.failed.load(Ordering::Acquire) & (1 << VIDEO_CODEC_HEVC), 0);
    }

    #[test]
    fn explicit_desktop_survives_capability_refresh() {
        let out = Outbox::default();
        assert_eq!(out.modes.resolve(VideoMode::Desktop, |_| false), Some(VIDEO_CODEC_DESKTOP));
        out.choose(VideoMode::Desktop);
        out.modes.test_caps((1 << VIDEO_CODEC_HEVC) | (1 << VIDEO_CODEC_AV1));
        // Capability refresh reapplies the requested preference.
        let requested = *out.modes.requested.lock().unwrap();
        out.choose(requested);
        assert_eq!(requested, VideoMode::Desktop);
        assert_eq!(out.modes.wire.load(Ordering::Acquire), VIDEO_CODEC_DESKTOP);
        assert!(out.queue.lock().unwrap().is_empty());
        out.choose(VideoMode::Auto);
        assert_eq!(out.modes.wire.load(Ordering::Acquire), VIDEO_CODEC_HEVC);
        out.choose(VideoMode::Desktop);
        assert_eq!(out.modes.wire.load(Ordering::Acquire), VIDEO_CODEC_DESKTOP);
        assert_eq!(*out.modes.requested.lock().unwrap(), VideoMode::Desktop);
    }
    #[test]
    fn auto_prefers_h264_then_hevc_then_av1() {
        let modes = Modes::default();
        assert!(modes.advertise(VIDEO_CODEC_AV1, false));
        assert_eq!(modes.resolve(VideoMode::Auto, |_| true), Some(VIDEO_CODEC_AV1));
        assert_eq!(modes.resolve(VideoMode::Av1, |_| false), None);
        assert_eq!(modes.resolve(VideoMode::Av1, |_| true), Some(VIDEO_CODEC_AV1));
        assert!(modes.advertise(VIDEO_CODEC_H264, false));
        assert!(modes.advertise(VIDEO_CODEC_HEVC, false));
        assert_eq!(modes.resolve(VideoMode::Auto, |_| true), Some(VIDEO_CODEC_H264));
        assert_eq!(
            modes.resolve(VideoMode::Auto, |id| id != VIDEO_CODEC_H264),
            Some(VIDEO_CODEC_HEVC)
        );
        modes.mark_failed(VIDEO_CODEC_H264);
        assert_eq!(modes.resolve(VideoMode::Auto, |_| true), Some(VIDEO_CODEC_HEVC));
        modes.mark_failed(VIDEO_CODEC_HEVC);
        assert_eq!(modes.resolve(VideoMode::Auto, |_| true), Some(VIDEO_CODEC_AV1));
        modes.mark_failed(VIDEO_CODEC_AV1);
        assert_eq!(modes.resolve(VideoMode::Av1, |_| true), None);
        assert_eq!(modes.resolve(VideoMode::Auto, |_| true), Some(VIDEO_CODEC_DESKTOP));
    }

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
