use super::CaptureFormat;
use rcremote::proto::{VIDEO_CODEC_AV1, VIDEO_CODEC_H264, VIDEO_CODEC_HEVC};
use std::ffi::c_void;
use std::ptr::{self, NonNull};

type RecoveryQuery = unsafe extern "C" fn(*mut c_void) -> bool;

#[derive(Default)]
#[repr(C)]
struct CallStatus {
    configure: i32,
    expected_fps: i32,
    key_interval: i32,
    average_bitrate: i32,
    prepare: i32,
    submit: i32,
    callback: i32,
    previous_fps: u32,
    previous_kbps: u32,
    hint_fps: u32,
    output_deadline_ms: u32,
}

impl std::fmt::Display for CallStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (label, status) in [
            ("configure", self.configure),
            ("expected_fps", self.expected_fps),
            ("key_interval", self.key_interval),
            ("average_bitrate", self.average_bitrate),
            ("prepare", self.prepare),
            ("submit", self.submit),
            ("callback", self.callback),
        ] {
            if status == i32::MIN {
                write!(f, "{label}=- ")?;
            } else {
                write!(f, "{label}={status} ")?;
            }
        }
        write!(
            f,
            "previous_fps={} previous_kbps={} new_hint_fps={} output_deadline_ms={}",
            self.previous_fps, self.previous_kbps, self.hint_fps, self.output_deadline_ms,
        )
    }
}

extern "C" {
    fn rcr_macos_encoder_new(
        width: u16,
        height: u16,
        hevc: bool,
        source: CaptureFormat,
        limit_kbps: u32,
        error: *mut i32,
    ) -> *mut c_void;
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
        calls: *mut CallStatus,
    ) -> i32;
    fn rcr_macos_encoder_encode_capture(
        handle: *mut c_void,
        pixel: *mut c_void,
        sequence: u64,
        fps: u32,
        kbps: u32,
        key: bool,
        bytes: *mut *const u8,
        length: *mut usize,
        random_access: *mut bool,
        calls: *mut CallStatus,
    ) -> i32;

    fn rcr_macos_encoder_encode_capture_with_recovery(
        handle: *mut c_void,
        pixel: *mut c_void,
        sequence: u64,
        fps: u32,
        kbps: u32,
        key: bool,
        take_recovery: RecoveryQuery,
        context: *mut c_void,
        bytes: *mut *const u8,
        length: *mut usize,
        random_access: *mut bool,
        calls: *mut CallStatus,
    ) -> i32;

    #[cfg(test)]
    fn rcr_macos_encoder_self_test(hevc: bool) -> i32;
    #[cfg(test)]
    fn rcr_macos_encoder_test_timeout_next(handle: *mut c_void);
    #[cfg(all(test, target_arch = "aarch64"))]
    fn rcr_macos_encoder_test_refined_cache() -> bool;
}

pub(super) fn supports_h264() -> bool {
    unsafe { rcr_macos_encoder_supported(false) }
}

/// Probes VideoToolbox hardware HEVC encoding without using screen capture.
pub(super) fn supports_hevc() -> bool {
    unsafe { rcr_macos_encoder_supported(true) }
}

const CALLBACK_TIMEOUT: i32 = -200003;

pub(super) struct EncodeError {
    status: Option<i32>,
    detail: String,
    #[cfg(test)]
    output_deadline_ms: u32,
}

impl EncodeError {
    pub(super) fn is_timeout(&self) -> bool {
        self.status == Some(CALLBACK_TIMEOUT)
    }

    #[cfg(test)]
    pub(super) fn output_deadline_ms(&self) -> u32 {
        self.output_deadline_ms
    }
}

impl From<String> for EncodeError {
    fn from(detail: String) -> Self {
        Self {
            status: None,
            detail,
            #[cfg(test)]
            output_deadline_ms: 0,
        }
    }
}

impl std::fmt::Display for EncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

pub(super) struct Encoder {
    handle: NonNull<c_void>,
    codec: &'static str,
    size: (u16, u16),
    source: CaptureFormat,
    limit_kbps: u32,
}

impl Encoder {
    pub(super) fn new(
        (w, h): (u16, u16),
        hevc: bool,
        source: CaptureFormat,
        limit_kbps: u32,
    ) -> Result<Self, String> {
        let codec = if hevc { "HEVC" } else { "H.264" };
        let mut status = 0;
        let handle = NonNull::new(unsafe {
            rcr_macos_encoder_new(w, h, hevc, source, limit_kbps, &mut status)
        })
        .ok_or_else(|| {
            format!("Could not create a hardware VideoToolbox {codec} encoder ({status}) size={w}x{h} source={source:?} limit_kbps={limit_kbps}")
        })?;
        Ok(Self { handle, codec, size: (w, h), source, limit_kbps })
    }

    pub(super) fn av1_available() -> bool {
        // VideoToolbox exposes AV1 hardware decode only.
        false
    }

    pub(super) fn with_video_codec(
        size: (u16, u16),
        codec: u8,
        format: CaptureFormat,
        limit_kbps: u32,
    ) -> Result<Self, String> {
        match codec {
            VIDEO_CODEC_H264 => Self::new(size, false, format, limit_kbps),
            VIDEO_CODEC_HEVC => Self::new(size, true, format, limit_kbps),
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
    ) -> Result<Option<(Vec<u8>, bool)>, String> {
        self.encode_capture(pixel, 0, fps, kbps, key).map_err(|error| error.to_string())
    }

    #[cfg(test)]
    pub(super) fn timeout_next_for_test(&mut self) {
        unsafe { rcr_macos_encoder_test_timeout_next(self.handle.as_ptr()) }
    }

    pub(super) fn encode_capture(
        &mut self,
        pixel: *mut c_void,
        sequence: u64,
        fps: u32,
        kbps: u32,
        key: bool,
    ) -> Result<Option<(Vec<u8>, bool)>, EncodeError> {
        self.encode_frame(pixel, sequence, fps, kbps, key, None)
    }

    pub(super) fn encode_capture_with_recovery<F: FnOnce() -> bool>(
        &mut self,
        pixel: *mut c_void,
        sequence: u64,
        fps: u32,
        kbps: u32,
        take_recovery: F,
    ) -> Result<Option<(Vec<u8>, bool)>, EncodeError> {
        unsafe extern "C" fn query<F: FnOnce() -> bool>(context: *mut c_void) -> bool {
            // The native caller queries synchronously while this stack value is alive.
            unsafe { &mut *context.cast::<Option<F>>() }.take().is_some_and(|take| take())
        }

        let mut take_recovery = Some(take_recovery);
        self.encode_frame(
            pixel, sequence, fps, kbps, false,
            Some((query::<F>, ptr::from_mut(&mut take_recovery).cast())),
        )
    }

    fn encode_frame(
        &mut self,
        pixel: *mut c_void,
        sequence: u64,
        fps: u32,
        kbps: u32,
        key: bool,
        query: Option<(RecoveryQuery, *mut c_void)>,
    ) -> Result<Option<(Vec<u8>, bool)>, EncodeError> {
        let mut bytes = ptr::null();
        let mut length = 0;
        let mut random_access = false;
        let mut calls = CallStatus::default();
        let status = unsafe {
            if let Some((take_recovery, context)) = query {
                rcr_macos_encoder_encode_capture_with_recovery(
                    self.handle.as_ptr(), pixel, sequence, fps, kbps, key, take_recovery, context,
                    &mut bytes, &mut length, &mut random_access, &mut calls,
                )
            } else if sequence == 0 {
                rcr_macos_encoder_encode(
                    self.handle.as_ptr(), pixel, fps, kbps, key,
                    &mut bytes, &mut length, &mut random_access, &mut calls,
                )
            } else {
                rcr_macos_encoder_encode_capture(
                self.handle.as_ptr(),
                pixel,
                sequence,
                fps,
                kbps,
                key,
                &mut bytes,
                &mut length,
                &mut random_access,
                &mut calls,
                )
            }
        };
        if status == -200004 {
            // VideoToolbox can skip frames transiently after a rate change.
            return Ok(None);
        }
        if status != 0 {
            let reason = match status {
                -200001 => "invalid encoder settings or pixel buffer dimensions",
                -200002 => "invalid Annex B output",
                CALLBACK_TIMEOUT => "hardware callback timed out",
                -200005 => "hardware encoder unavailable",
                -12902 => "parameter rejected",
                _ => "encoding failed",
            };
            let (w, h) = self.size;
            return Err(EncodeError {
                status: Some(status),
                detail: format!(
                    "VideoToolbox {}: {reason} ({status}) size={w}x{h} source={:?} fps={fps} kbps={kbps} limit_kbps={} key={key} {calls}",
                    self.codec, self.source, self.limit_kbps,
                ),
                #[cfg(test)]
                output_deadline_ms: calls.output_deadline_ms,
            });
        }
        if bytes.is_null() || length == 0 || length > isize::MAX as usize {
            return Err("VideoToolbox returned an invalid packet span".to_owned().into());
        }
        // The next call may replace the native packet. Copy it before returning.
        let packet = unsafe { std::slice::from_raw_parts(bytes, length) }.to_vec();
        Ok(Some((packet, random_access)))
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
    #[cfg(target_arch = "aarch64")]
    fn refined_color_cache_only_reuses_the_same_capture() {
        assert!(unsafe { super::rcr_macos_encoder_test_refined_cache() });
    }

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
