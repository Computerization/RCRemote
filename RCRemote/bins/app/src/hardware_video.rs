//! Thread-local Media Foundation codecs for the optional Windows video mode.

use rcremote::assembler::MAX_FRAME_BYTES;
use std::{
    ffi::c_void,
    ptr::{self, NonNull},
    slice,
    sync::LazyLock,
};
use windows::core::w;
use windows::Win32::System::LibraryLoader::{LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};

extern "C" {
    fn rcr_mf_encoder_new(width: u32, height: u32, fps: u32, kbps: u32) -> *mut c_void;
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
    fn rcr_mf_encoder_free(encoder: *mut c_void);
}

pub(crate) fn supports_size(width: u32, height: u32) -> bool {
    (16..=4096).contains(&width)
        && (16..=4096).contains(&height)
        && width % 2 == 0
        && height % 2 == 0
        && width * height <= 4096 * 2304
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
    pub idr: bool,
    pub pts: i64,
}

pub(crate) struct Encoder(NonNull<c_void>);

impl Encoder {
    pub fn new(width: u32, height: u32, fps: u32, kbps: u32) -> Option<Self> {
        if !supports_size(width, height) || !available() {
            return None;
        }
        // The owning capture thread creates, uses and destroys the COM object.
        NonNull::new(unsafe { rcr_mf_encoder_new(width, height, fps, kbps) }).map(Self)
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
    ) -> Result<(i64, Option<AccessUnit>), ()> {
        let mut bytes = ptr::null();
        let mut len = 0;
        let mut idr = 0;
        let mut input_pts = -1;
        let mut output_pts = -1;
        let status = unsafe {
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
        };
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
            _ => Err(()),
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { rcr_mf_encoder_free(self.0.as_ptr()) };
    }
}
