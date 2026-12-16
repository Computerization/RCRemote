use std::{ffi::c_void, ptr};
use windows::{core::Interface, Win32::Graphics::Direct3D11::ID3D11Texture2D};

pub(super) const TEXTURE_WAIT_TIMEOUT: i32 = 0x887a_0027u32 as i32;

#[derive(Default)]
#[repr(C)]
pub(super) struct MfDecoderProbe {
    pub stage: u32,
    pub native_error: u32,
    pub gpu_vendor: u32,
    pub gpu_device: u32,
}

extern "C" {
    pub(super) fn rcr_mf_hevc_decode_available() -> i32;
    pub(super) fn rcr_mf_av1_decode_available(diagnostic: *mut MfDecoderProbe, force_readback: bool) -> i32;
    pub(super) fn rcr_mf_decoder_new_hevc_readback(width: u32, height: u32) -> *mut c_void;
    pub(super) fn rcr_mf_decoder_new_av1_readback(width: u32, height: u32) -> *mut c_void;
    pub(super) fn rcr_mf_decoder_new_av1_gpu(
        width: u32,
        height: u32,
        device: *mut c_void,
    ) -> *mut c_void;
    pub(super) fn rcr_mf_decoder_new_hevc_gpu(
        width: u32,
        height: u32,
        device: *mut c_void,
    ) -> *mut c_void;
    pub(super) fn rcr_mf_decoder_new_gpu(
        width: u32,
        height: u32,
        device: *mut c_void,
    ) -> *mut c_void;
    fn rcr_mf_decoder_push_gpu(
        decoder: *mut c_void,
        data: *const u8,
        bytes: usize,
        input_pts: i64,
        texture: *mut *mut c_void,
        output_pts: *mut i64,
    ) -> i32;
}

pub(super) fn push(
    decoder: std::ptr::NonNull<c_void>,
    input: Option<&[u8]>,
    input_pts: i64,
) -> Result<Option<(ID3D11Texture2D, i64)>, i32> {
    let mut raw = ptr::null_mut();
    let mut output_pts = -1;
    let (data, len) = input.map_or((ptr::null(), 0), |data| (data.as_ptr(), data.len()));
    let status = unsafe {
        rcr_mf_decoder_push_gpu(
            decoder.as_ptr(),
            data,
            len,
            input_pts,
            &mut raw,
            &mut output_pts,
        )
    };
    // A non-null output transfers one COM reference, including if the
    // decoder violates the status contract. Drop it on any rejected result.
    let texture = (!raw.is_null()).then(|| unsafe { ID3D11Texture2D::from_raw(raw) });
    match (status, texture) {
        (0, None) => Ok(None),
        (1, Some(texture)) => Ok(Some((texture, output_pts))),
        _ => Err(status),
    }
}
