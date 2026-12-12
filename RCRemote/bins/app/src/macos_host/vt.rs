use rcremote::proto::{VIDEO_CODEC_AV1, VIDEO_CODEC_H264, VIDEO_CODEC_HEVC};
use std::ffi::c_void;
use std::ptr::{self, NonNull};

extern "C" {
    fn rcr_macos_encoder_new(width: u16, height: u16, hevc: bool, error: *mut i32) -> *mut c_void;
    fn rcr_macos_encoder_supported(hevc: bool) -> bool;
    fn rcr_macos_encoder_free(handle: *mut c_void);
    fn rcr_macos_encoder_encode(
        handle: *mut c_void,
        pixel: *mut c_void,
        fps: u32,
        kbps: u32,
        key: bool,
        bytes: *mut *const u8,
        length: *mut usize,
        random_access: *mut bool,
    ) -> i32;

    #[cfg(test)]
    fn rcr_macos_encoder_self_test(hevc: bool) -> i32;
}

pub(super) fn supports_h264() -> bool {
    unsafe { rcr_macos_encoder_supported(false) }
}

/// Probes VideoToolbox hardware HEVC encoding without using screen capture.
pub(super) fn supports_hevc() -> bool {
    unsafe { rcr_macos_encoder_supported(true) }
}

pub(super) struct Encoder {
    handle: NonNull<c_void>,
    codec: &'static str,
}

impl Encoder {
    pub(super) fn new(w: u16, h: u16, hevc: bool) -> Result<Self, String> {
        let codec = if hevc { "HEVC" } else { "H.264" };
        let mut status = 0;
        let handle = NonNull::new(unsafe { rcr_macos_encoder_new(w, h, hevc, &mut status) })
            .ok_or_else(|| {
                format!("Could not create a hardware VideoToolbox {codec} encoder ({status})")
            })?;
        Ok(Self { handle, codec })
    }

    pub(super) fn av1_available() -> bool {
        // VideoToolbox exposes AV1 hardware decode only.
        false
    }

    pub(super) fn with_video_codec(w: u16, h: u16, codec: u8) -> Result<Self, String> {
        match codec {
            VIDEO_CODEC_H264 => Self::new(w, h, false),
            VIDEO_CODEC_HEVC => Self::new(w, h, true),
            VIDEO_CODEC_AV1 => Err("VideoToolbox hardware AV1 encoding is unavailable".into()),
            _ => Err("Unsupported VideoToolbox codec".into()),
        }
    }

    /// The caller supplies a valid CVPixelBufferRef borrowed for this call.
    /// A zero bitrate leaves rate control at the hardware default. Clearing a
    /// previously set bitrate rebuilds the session and forces a random-access frame.
    /// The flag reports H.264 IDR or HEVC IRAP, with parameter sets in-band.
    pub(super) fn encode(
        &mut self,
        pixel: *mut c_void,
        fps: u32,
        kbps: u32,
        key: bool,
    ) -> Result<(Vec<u8>, bool), String> {
        let mut bytes = ptr::null();
        let mut length = 0;
        let mut random_access = false;
        let status = unsafe {
            rcr_macos_encoder_encode(
                self.handle.as_ptr(),
                pixel,
                fps,
                kbps,
                key,
                &mut bytes,
                &mut length,
                &mut random_access,
            )
        };
        if status != 0 {
            let reason = match status {
                -200001 => "invalid encoder settings or pixel buffer dimensions",
                -200002 => "invalid Annex B output",
                -200003 => "hardware callback timed out",
                -200004 => "hardware dropped the frame",
                -200005 => "hardware encoder unavailable",
                _ => "encoding failed",
            };
            return Err(format!("VideoToolbox {}: {reason} ({status})", self.codec));
        }
        if bytes.is_null() || length == 0 || length > isize::MAX as usize {
            return Err("VideoToolbox returned an invalid packet span".into());
        }
        // The next call may replace the native packet. Copy it before returning.
        let packet = unsafe { std::slice::from_raw_parts(bytes, length) }.to_vec();
        Ok((packet, random_access))
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { rcr_macos_encoder_free(self.handle.as_ptr()) };
    }
}

#[cfg(test)]
mod tests {
    #[test]
    #[ignore = "requires a Mac with VideoToolbox H.264 hardware encoding"]
    fn video_toolbox_encodes_bgra_and_clears_explicit_bitrate() {
        let status = unsafe { super::rcr_macos_encoder_self_test(false) };
        assert_eq!(status, 0, "VideoToolbox H.264 hardware smoke test failed");
    }

    #[test]
    #[ignore = "requires a Mac with VideoToolbox HEVC hardware encoding"]
    fn video_toolbox_encodes_hevc_with_parameter_sets_and_irap() {
        assert!(super::supports_hevc(), "hardware HEVC probe failed");
        let status = unsafe { super::rcr_macos_encoder_self_test(true) };
        assert_eq!(status, 0, "VideoToolbox HEVC hardware smoke test failed");
    }
}
