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
    fn rcr_mf_encoder_push(
        encoder: *mut c_void,
        bgra: *const u8,
        bgra_len: usize,
        stride: u32,
        force_idr: i32,
        output: *mut *const u8,
        output_len: *mut usize,
        is_idr: *mut i32,
    ) -> i32;
    fn rcr_mf_encoder_free(encoder: *mut c_void);
    fn rcr_mf_decoder_new(width: u32, height: u32) -> *mut c_void;
    fn rcr_mf_decoder_flush(decoder: *mut c_void) -> i32;
    fn rcr_mf_decoder_push(
        decoder: *mut c_void,
        annex_b: *const u8,
        bytes: usize,
        bgra: *mut u8,
        bgra_len: usize,
    ) -> i32;
    fn rcr_mf_decoder_free(decoder: *mut c_void);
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

    pub fn push(
        &mut self,
        bgra: &[u8],
        stride: u32,
        force_idr: bool,
    ) -> Result<Option<AccessUnit>, ()> {
        let mut bytes = ptr::null();
        let mut len = 0;
        let mut idr = 0;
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
            )
        };
        match status {
            0 => Ok(None),
            // Native output is owned by the encoder through this call.
            1 if !bytes.is_null() && (1..=MAX_FRAME_BYTES).contains(&len) => Ok(Some(AccessUnit {
                bytes: unsafe { slice::from_raw_parts(bytes, len) }.to_vec(),
                idr: idr != 0,
            })),
            _ => Err(()),
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { rcr_mf_encoder_free(self.0.as_ptr()) };
    }
}

pub(crate) struct Decoder {
    handle: NonNull<c_void>,
    bytes: usize,
}

#[derive(Debug)]
pub(crate) enum DecodeFailure {
    NeedsKeyframe,
    Failed,
}

impl Decoder {
    pub fn new(width: u32, height: u32) -> Option<Self> {
        if !supports_size(width, height) || !available() {
            return None;
        }
        Some(Self {
            handle: NonNull::new(unsafe { rcr_mf_decoder_new(width, height) })?,
            bytes: (width * height * 4) as usize,
        })
    }

    pub fn flush(&mut self) -> bool {
        unsafe { rcr_mf_decoder_flush(self.handle.as_ptr()) != 0 }
    }

    pub fn push(&mut self, data: &[u8]) -> Result<Option<Vec<u8>>, DecodeFailure> {
        let mut bgra = Vec::new();
        bgra.try_reserve_exact(self.bytes)
            .map_err(|_| DecodeFailure::Failed)?;
        // SAFETY: The allocation covers self.bytes writable bytes and stays
        // borrowed only during this call. Native code checks the exact span size.
        let status = unsafe {
            rcr_mf_decoder_push(
                self.handle.as_ptr(),
                data.as_ptr(),
                data.len(),
                bgra.as_mut_ptr(),
                self.bytes,
            )
        };
        match status {
            0 => Ok(None),
            1 => {
                // SAFETY: A status of 1 guarantees the entire span was initialized.
                unsafe { bgra.set_len(self.bytes) };
                Ok(Some(bgra))
            }
            2 => Err(DecodeFailure::NeedsKeyframe),
            _ => Err(DecodeFailure::Failed),
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe { rcr_mf_decoder_free(self.handle.as_ptr()) };
    }
}
