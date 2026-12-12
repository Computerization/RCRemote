//! Thread-local Media Foundation codecs for the optional Windows video mode.

use rcremote::{
    assembler::MAX_FRAME_BYTES,
    proto::{VIDEO_CODEC_AV1, VIDEO_CODEC_H264, VIDEO_CODEC_HEVC},
};
use std::{
    ffi::c_void,
    ptr::{self, NonNull},
    slice,
    sync::LazyLock,
};
use windows::core::w;
use windows::Win32::System::LibraryLoader::{LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};

extern "C" {
    // Version the symbol whenever the C ABI changes, so an old native object
    // fails to link instead of silently ignoring the status argument.
    fn rcr_mf_hevc_encode_available() -> i32;
    fn rcr_mf_av1_encode_available() -> i32;
    fn rcr_mf_encoder_new_av1(width: u32, height: u32, fps: u32, kbps: u32, status: *mut i32) -> *mut c_void;
    fn rcr_mf_encoder_new_hevc(width: u32, height: u32, fps: u32, kbps: u32, status: *mut i32) -> *mut c_void;
    fn rcr_mf_encoder_new_v2(width: u32, height: u32, fps: u32, kbps: u32, status: *mut i32) -> *mut c_void;
    fn rcr_mf_encoder_set_bitrate(encoder: *mut c_void, kbps: u32) -> i32;
    fn rcr_mf_encoder_push(
        encoder: *mut c_void,
        bgra: *const u8,
        bgra_len: usize,
        stride: u32,
        force_idr: i32,
        output: *mut *const u8,
        output_len: *mut usize,
        is_idr: *mut i32,
        input_pts: *mut i64,
        output_pts: *mut i64,
    ) -> i32;
    fn rcr_mf_encoder_push_texture(
        encoder: *mut c_void, texture: *mut c_void, force_idr: i32,
        output: *mut *const u8, output_len: *mut usize, is_idr: *mut i32,
        input_pts: *mut i64, output_pts: *mut i64,
    ) -> i32;
    fn rcr_mf_encoder_free(encoder: *mut c_void);
}

pub(crate) fn supports_size(width: u32, height: u32) -> bool {
    (16..=4096).contains(&width)
        && (16..=4096).contains(&height)
        && width % 2 == 0
        && height % 2 == 0
        && width * height <= 4096 * 2304
}

pub(crate) fn hevc_available() -> bool {
    static HEVC: LazyLock<bool> = LazyLock::new(|| available() && unsafe { rcr_mf_hevc_encode_available() > 0 });
    *HEVC
}

pub(crate) fn av1_available() -> bool {
    static AV1: LazyLock<bool> =
        LazyLock::new(|| available() && unsafe { rcr_mf_av1_encode_available() > 0 });
    *AV1
}

pub(crate) fn available() -> bool {
    static AVAILABLE: LazyLock<bool> = LazyLock::new(|| unsafe {
        // Keep optional Windows media components loaded once found. Windows N
        // without Media Feature Pack can still use the desktop codec.
        LoadLibraryExW(w!("mfplat.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).is_ok()
    });
    *AVAILABLE
}

pub(crate) struct AccessUnit {
    pub bytes: Vec<u8>,
    /// Independently decodable access unit, including AV1 keyframes.
    pub idr: bool,
    pub pts: i64,
}

pub(crate) struct Encoder(NonNull<c_void>);

#[derive(Debug)]
pub(crate) enum EncoderError {
    UnsupportedSize,
    UnsupportedCodec(u8),
    MediaFoundationUnavailable,
    InitializationFailed(i32),
    NativeFailure(i32),
    InvalidOutput { status: i32, input_pts: i64, output_pts: i64, len: usize },
}

impl std::fmt::Display for EncoderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedSize => f.write_str("unsupported_size"),
            Self::UnsupportedCodec(codec) => write!(f, "unsupported_codec({codec})"),
            Self::MediaFoundationUnavailable => f.write_str("media_foundation_unavailable"),
            Self::InitializationFailed(status) => write!(f, "initialization_failed(0x{:08x})", *status as u32),
            Self::NativeFailure(status) => write!(f, "native_failure(0x{:08x})", *status as u32),
            Self::InvalidOutput { status, input_pts, output_pts, len } => write!(
                f, "invalid_output(status={status},input_pts={input_pts},output_pts={output_pts},len={len})"
            ),
        }
    }
}

impl Encoder {
    pub fn new(width: u32, height: u32, fps: u32, kbps: u32) -> Result<Self, EncoderError> {
        Self::with_codec(width, height, fps, kbps, false)
    }

    pub fn with_codec(
        width: u32, height: u32, fps: u32, kbps: u32, hevc: bool,
    ) -> Result<Self, EncoderError> {
        let codec = if hevc { VIDEO_CODEC_HEVC } else { VIDEO_CODEC_H264 };
        Self::with_video_codec(width, height, fps, kbps, codec)
    }

    pub fn with_video_codec(
        width: u32, height: u32, fps: u32, kbps: u32, codec: u8,
    ) -> Result<Self, EncoderError> {
        let create = match codec {
            VIDEO_CODEC_H264 => rcr_mf_encoder_new_v2,
            VIDEO_CODEC_HEVC => rcr_mf_encoder_new_hevc,
            VIDEO_CODEC_AV1 => rcr_mf_encoder_new_av1,
            _ => return Err(EncoderError::UnsupportedCodec(codec)),
        };
        if !supports_size(width, height) {
            return Err(EncoderError::UnsupportedSize);
        }
        if !available() {
            return Err(EncoderError::MediaFoundationUnavailable);
        }
        // The owning capture thread creates, uses and destroys the COM object.
        let mut status = 0i32;

        NonNull::new(unsafe { create(width, height, fps, kbps, &mut status) })
            .map(Self)
            .ok_or(EncoderError::InitializationFailed(status))
    }

    pub fn set_bitrate(&mut self, kbps: u32) -> bool {
        unsafe { rcr_mf_encoder_set_bitrate(self.0.as_ptr(), kbps) == 1 }
    }

    /// Returns the accepted input PTS and any available access unit. Both
    /// timestamps are in 100 ns units. The output may belong to an older input.
    pub fn push(
        &mut self,
        bgra: &[u8],
        stride: u32,
        force_idr: bool,
    ) -> Result<(i64, Option<AccessUnit>), EncoderError> {
        self.submit(bgra, stride, None, force_idr)
    }

    pub(crate) fn submit(
        &mut self, bgra: &[u8], stride: u32,
        texture: Option<&windows::Win32::Graphics::Direct3D11::ID3D11Texture2D>,
        force_idr: bool,
    ) -> Result<(i64, Option<AccessUnit>), EncoderError> {
        use windows::core::Interface;
        let mut bytes = ptr::null();
        let mut len = 0;
        let mut idr = 0;
        let mut input_pts = -1;
        let mut output_pts = -1;
        let status = if let Some(texture) = texture {
            // The MF worker completes its GPU handoff before returning.
            unsafe { rcr_mf_encoder_push_texture(self.0.as_ptr(), texture.as_raw(),
                i32::from(force_idr), &mut bytes, &mut len, &mut idr, &mut input_pts, &mut output_pts) }
        } else { unsafe {
            rcr_mf_encoder_push(
                self.0.as_ptr(),
                bgra.as_ptr(),
                bgra.len(),
                stride,
                i32::from(force_idr),
                &mut bytes,
                &mut len,
                &mut idr,
                &mut input_pts,
                &mut output_pts,
            )
        }};
        match status {
            0 if input_pts >= 0 => Ok((input_pts, None)),
            1 if !bytes.is_null()
                && (1..=MAX_FRAME_BYTES).contains(&len)
                && (0..=input_pts).contains(&output_pts) =>
            {
                Ok((
                    input_pts,
                    Some(AccessUnit {
                        // The encoder owns the output until the next push or drop.
                        bytes: unsafe { slice::from_raw_parts(bytes, len) }.to_vec(),
                        idr: idr != 0,
                        pts: output_pts,
                    }),
                ))
            }
            status if status < 0 => Err(EncoderError::NativeFailure(status)),
            _ => Err(EncoderError::InvalidOutput { status, input_pts, output_pts, len }),
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { rcr_mf_encoder_free(self.0.as_ptr()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_encoder_reports_invalid_configuration() {
        let mut status = 0;
        let encoder = unsafe { rcr_mf_encoder_new_v2(0, 1080, 60, 10_000, &mut status) };
        assert!(encoder.is_null());
        assert_eq!(status as u32, 0x8007_0057); // E_INVALIDARG
    }
}
