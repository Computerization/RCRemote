//! Optional, versioned FFmpeg bridge. Never search PATH or the working directory.
use libloading::Library;
use rcremote::proto::{VIDEO_CODEC_AV1, VIDEO_CODEC_H264, VIDEO_CODEC_HEVC};
use std::{ffi::c_void, ptr::NonNull, sync::LazyLock};
type Handle = *mut c_void;
type Probe = unsafe extern "C" fn(i32) -> i32;
type Free = unsafe extern "C" fn(Handle);
struct Api {
    enc_available: Probe,
    enc_av1_available: Option<unsafe extern "C" fn() -> i32>,
    dec_av1_available: Option<unsafe extern "C" fn() -> i32>,
    enc_new_av1: Option<unsafe extern "C" fn(i32, i32, i32, i32) -> Handle>,
    dec_new_av1: Option<unsafe extern "C" fn() -> Handle>,
    dec_available: Probe,
    enc_new: unsafe extern "C" fn(i32, i32, i32, i32, i32) -> Handle,
    dec_new: unsafe extern "C" fn(i32) -> Handle,
    enc_free: Free,
    dec_free: Free,
    encode: unsafe extern "C" fn(Handle, *const u8, i32, *mut u8, i32, *mut i32) -> i32,
    decode: unsafe extern "C" fn(Handle, *const u8, i32, *mut u8, i32, i32) -> i32,
    _library: Library,
}
static API: LazyLock<Option<Api>> = LazyLock::new(|| {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    // Package separate plugins for the distribution's libavcodec ABI.
    for suffix in ["local", "62", "61", "60", "59", "58"] {
        let path = dir.join(format!("librcr-video-v1-{suffix}.so"));
        unsafe {
            let Ok(lib) = Library::new(path) else {
                continue;
            };
            return Some(Api {
                enc_av1_available: lib.get(b"rcr_enc_av1_available").ok().map(|symbol| *symbol),
                dec_av1_available: lib.get(b"rcr_dec_av1_available").ok().map(|symbol| *symbol),
                enc_new_av1: lib.get(b"rcr_enc_new_av1").ok().map(|symbol| *symbol),
                dec_new_av1: lib.get(b"rcr_dec_new_av1").ok().map(|symbol| *symbol),
                enc_available: *lib.get(b"rcr_enc_available").ok()?,
                dec_available: *lib.get(b"rcr_dec_available").ok()?,
                enc_new: *lib.get(b"rcr_enc_new").ok()?,
                dec_new: *lib.get(b"rcr_dec_new").ok()?,
                enc_free: *lib.get(b"rcr_enc_free").ok()?,
                dec_free: *lib.get(b"rcr_dec_free").ok()?,
                encode: *lib.get(b"rcr_encode").ok()?,
                decode: *lib.get(b"rcr_decode").ok()?,
                _library: lib,
            });
        }
    }
    None
});
pub(crate) struct Encoder {
    api: &'static Api,
    handle: NonNull<c_void>,
    input: usize,
    codec: u8,
    packet: Vec<u8>,
}
impl Encoder {
    pub fn available(hevc: bool) -> bool {
        API.as_ref()
            .is_some_and(|a| unsafe { (a.enc_available)(hevc.into()) == 1 })
    }
    pub fn new(hevc: bool, w: u32, h: u32, fps: u32, kbps: u32) -> Option<Self> {
        Self::with_video_codec(
            w,
            h,
            fps,
            kbps,
            if hevc {
                VIDEO_CODEC_HEVC
            } else {
                VIDEO_CODEC_H264
            },
        )
    }
    pub fn av1_available() -> bool {
        API.as_ref().is_some_and(|api| {
            api.enc_new_av1.is_some()
                && api
                    .enc_av1_available
                    .is_some_and(|probe| unsafe { probe() == 1 })
        })
    }
    pub fn with_video_codec(w: u32, h: u32, fps: u32, kbps: u32, codec: u8) -> Option<Self> {
        let api = API.as_ref()?;
        if !(16..=4096).contains(&w) || !(16..=4096).contains(&h) || w * h > 4096 * 2304 {
            return None;
        }
        let handle = NonNull::new(unsafe {
            match codec {
                VIDEO_CODEC_AV1 => (api.enc_new_av1?)(w as _, h as _, fps as _, kbps as _),
                VIDEO_CODEC_H264 | VIDEO_CODEC_HEVC => (api.enc_new)(
                    i32::from(codec == VIDEO_CODEC_HEVC),
                    w as _,
                    h as _,
                    fps as _,
                    kbps as _,
                ),
                _ => return None,
            }
        })?;
        Some(Self {
            api,
            handle,
            codec,
            input: (w * h * 3) as usize,
            packet: vec![0; (w * h * 4).clamp(1024 * 1024, 32 * 1024 * 1024) as usize],
        })
    }
    pub fn encode(&mut self, rgb: &[u8], force: bool) -> Result<Option<(Vec<u8>, bool)>, String> {
        if rgb.len() != self.input {
            return Err("invalid RGB buffer".into());
        }
        let mut key = 0;
        let n = unsafe {
            (self.api.encode)(
                self.handle.as_ptr(),
                rgb.as_ptr(),
                force.into(),
                self.packet.as_mut_ptr(),
                self.packet.len() as _,
                &mut key,
            )
        };
        if n == 0 {
            return Ok(None);
        }
        let data = self
            .packet
            .get(..n as usize)
            .ok_or("hardware encoding failed")?;
        if self.codec != VIDEO_CODEC_AV1
            && !data.starts_with(&[0, 0, 1])
            && !data.starts_with(&[0, 0, 0, 1])
        {
            return Err("expected Annex B".into());
        }
        Ok(Some((data.to_vec(), key != 0)))
    }
}
impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { (self.api.enc_free)(self.handle.as_ptr()) }
    }
}
pub(crate) struct HardwareDecoder {
    api: &'static Api,
    handle: NonNull<c_void>,
}
pub(crate) fn av1_decode_available() -> bool {
    API.as_ref().is_some_and(|api| {
        api.dec_new_av1.is_some()
            && api
                .dec_av1_available
                .is_some_and(|probe| unsafe { probe() == 1 })
    })
}

impl HardwareDecoder {
    pub fn new_av1() -> Option<Self> {
        let api = API.as_ref()?;
        Some(Self {
            api,
            handle: NonNull::new(unsafe { (api.dec_new_av1?)() })?,
        })
    }
    pub fn available(hevc: bool) -> bool {
        API.as_ref()
            .is_some_and(|a| unsafe { (a.dec_available)(hevc.into()) == 1 })
    }
    pub fn new(hevc: bool) -> Option<Self> {
        let api = API.as_ref()?;
        Some(Self {
            api,
            handle: NonNull::new(unsafe { (api.dec_new)(hevc.into()) })?,
        })
    }
    pub fn decode(&mut self, input: &[u8], output: &mut [u8], [w, h]: [u32; 2]) -> i32 {
        if input.is_empty()
            || input.len() > 32 * 1024 * 1024
            || w > 4096
            || h > 4096
            || output.len() != (w * h * 4) as usize
        {
            return -1;
        }
        unsafe {
            (self.api.decode)(
                self.handle.as_ptr(),
                input.as_ptr(),
                input.len() as _,
                output.as_mut_ptr(),
                w as _,
                h as _,
            )
        }
    }
}
impl Drop for HardwareDecoder {
    fn drop(&mut self) {
        unsafe { (self.api.dec_free)(self.handle.as_ptr()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_frame_geometry() {
        assert!(Encoder::new(false, 4096, 4096, 30, 4000).is_none());
        assert!(Encoder::new(true, 0, 720, 30, 4000).is_none());
    }

    #[test]
    #[ignore = "requires packaged plugin beside test binary and a Linux GPU"]
    fn hardware_roundtrip() {
        assert!(API.is_some(), "missing compatible FFmpeg plugin");
        for hevc in [false, true] {
            assert!(Encoder::available(hevc), "encoder unavailable: hevc={hevc}");
            assert!(
                HardwareDecoder::available(hevc),
                "decoder unavailable: hevc={hevc}"
            );
            let mut encoder = Encoder::new(hevc, 640, 480, 30, 4000).unwrap();
            let mut decoder = HardwareDecoder::new(hevc).unwrap();
            let rgb = [255, 0, 0].repeat(640 * 480);
            let mut out = vec![0; 640 * 480 * 4];
            let mut frames = 0;
            for i in 0..16 {
                if let Some((data, key)) = encoder.encode(&rgb, i == 0).unwrap() {
                    if frames == 0 && i == 0 {
                        assert!(key);
                    }
                    let result = decoder.decode(&data, &mut out, [640, 480]);
                    assert!(result >= 0);
                    if result == 1 {
                        assert!(out[2] > 200 && out[0] < 40 && out[1] < 40);
                        frames += 1;
                    }
                }
            }
            assert!(frames >= 8, "hevc={hevc}: {frames} frames");
        }
    }
}
