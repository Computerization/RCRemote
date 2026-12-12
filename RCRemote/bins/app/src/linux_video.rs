//! Optional, versioned FFmpeg bridge. Never search PATH or the working directory.
use libloading::Library;
use rcremote::proto::{VIDEO_CODEC_AV1, VIDEO_CODEC_H264, VIDEO_CODEC_HEVC};
use std::{
    ffi::c_void,
    os::fd::BorrowedFd,
    ptr::NonNull,
    sync::{Arc, LazyLock, OnceLock},
};
type Handle = *mut c_void;
type Probe = unsafe extern "C" fn(i32) -> i32;
type Free = unsafe extern "C" fn(Handle);
type Encode = unsafe extern "C" fn(Handle, *const u8, i32, *mut u8, i32, *mut i32) -> i32;
type EncodeDma = unsafe extern "C" fn(Handle, *const c_void, i32, *mut u8, i32, *mut i32) -> i32;
const MAX_DECODE_PACKET: usize = 32 * 1024 * 1024;

#[derive(Clone, Copy, Default)]
#[repr(C)]
pub(crate) struct DmaPlane {
    pub modifier: u64,
    fd: i32,
    pub offset: i32,
    pub pitch: i32,
    pub fourcc: u32,
}

#[derive(Default)]
#[repr(C)]
struct DmaDesc {
    render_node: u64,
    width: u32,
    height: u32,
    matrix: u32,
    full_range: u32,
    planes: [DmaPlane; 2],
}

struct DmaDecoderApi {
    decode:
        unsafe extern "C" fn(Handle, *const u8, i32, i32, i32, *mut Handle, *mut DmaDesc) -> i32,
    free: Free,
    copy_bgra: unsafe extern "C" fn(Handle, *mut u8, i32) -> i32,
    download_bgra: unsafe extern "C" fn(*const c_void, *mut u8, i32) -> i32,
}

impl DmaDecoderApi {
    unsafe fn load(lib: &Library) -> Option<Self> {
        Some(Self {
            decode: *lib.get(b"rcr_decode_drm_v1").ok()?,
            free: *lib.get(b"rcr_drm_frame_free_v1").ok()?,
            copy_bgra: *lib.get(b"rcr_dec_copy_bgra_v1").ok()?,
            download_bgra: *lib.get(b"rcr_drm_frame_bgra_v1").ok()?,
        })
    }
}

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
    encode: Encode,
    decode: unsafe extern "C" fn(Handle, *const u8, i32, *mut u8, i32, i32) -> i32,
    dma_decoder: Option<DmaDecoderApi>,
    encode_dma: Option<EncodeDma>,
    _library: Library,
}

impl Api {
    unsafe fn load(lib: Library) -> Option<Self> {
        Some(Self {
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
            dma_decoder: DmaDecoderApi::load(&lib),
            encode_dma: lib.get(b"rcr_encode_drm_v1").ok().map(|symbol| *symbol),
            _library: lib,
        })
    }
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
            if let Some(api) = Api::load(lib) {
                return Some(api);
            }
        }
    }
    None
});

pub(crate) const FORMAT_NV12: u8 = 1;

// This checks the bridge ABI. The decoder and painter still qualify each surface.
pub(crate) fn supports_dma_decode() -> bool {
    API.as_ref().is_some_and(|api| api.dma_decoder.is_some())
}

pub(crate) struct GpuFrame {
    api: &'static DmaDecoderApi,
    handle: NonNull<c_void>,
    desc: DmaDesc,
    cpu: OnceLock<Option<Arc<Vec<u8>>>>,
}

// The native handle holds immutable FFmpeg frame references and DMA-BUFs.
// VAAPI decode has been synchronized. All consumers read the surface, and
// ownership prevents its reuse until their references are released.
unsafe impl Send for GpuFrame {}
unsafe impl Sync for GpuFrame {}

impl GpuFrame {
    pub fn size(&self) -> [u32; 2] {
        [self.desc.width, self.desc.height]
    }

    pub fn render_node(&self) -> u64 {
        self.desc.render_node
    }

    pub fn planes(&self) -> [(BorrowedFd<'_>, &DmaPlane); 2] {
        self.desc.planes.each_ref().map(|plane| {
            // The native mapping owns the FD for the lifetime of this frame.
            (unsafe { BorrowedFd::borrow_raw(plane.fd) }, plane)
        })
    }

    pub fn color(&self) -> (u32, bool) {
        (self.desc.matrix, self.desc.full_range != 0)
    }

    pub fn download_bgra(&self) -> Option<Arc<Vec<u8>>> {
        self.cpu
            .get_or_init(|| {
                let mut pixels = vec![0; (self.desc.width * self.desc.height * 4) as usize];
                (unsafe {
                    (self.api.download_bgra)(
                        self.handle.as_ptr(),
                        pixels.as_mut_ptr(),
                        pixels.len() as i32,
                    )
                } == 1)
                    .then(|| Arc::new(pixels))
            })
            .clone()
    }
}

impl Drop for GpuFrame {
    fn drop(&mut self) {
        unsafe { (self.api.free)(self.handle.as_ptr()) }
    }
}

#[allow(dead_code, reason = "no Linux DMA-BUF capture caller yet")]
pub(crate) enum DmaEncode {
    Unsupported,
    Encoded(Option<(Vec<u8>, bool)>),
}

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
        self.packet_result(n, key)
    }

    /// Try a direct VAAPI import of a linear NV12 surface from the same render node.
    /// `Unsupported` leaves the encoder untouched, so the caller can submit CPU input.
    #[expect(
        dead_code,
        reason = "available to a future Linux DMA-BUF encoder caller"
    )]
    pub fn encode_dmabuf(&mut self, frame: &GpuFrame, force: bool) -> Result<DmaEncode, String> {
        let Some(encode) = self.api.encode_dma else {
            return Ok(DmaEncode::Unsupported);
        };
        let mut key = 0;
        let n = unsafe {
            encode(
                self.handle.as_ptr(),
                frame.handle.as_ptr(),
                force.into(),
                self.packet.as_mut_ptr(),
                self.packet.len() as i32,
                &mut key,
            )
        };
        if n == -2 {
            return Ok(DmaEncode::Unsupported);
        }
        self.packet_result(n, key).map(DmaEncode::Encoded)
    }

    fn packet_result(&self, n: i32, key: i32) -> Result<Option<(Vec<u8>, bool)>, String> {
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

pub(crate) enum DmaDecode {
    Delayed,
    Bgra,
    Surface(GpuFrame),
    Failed,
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
            || input.len() > MAX_DECODE_PACKET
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

    pub fn decode_frame(
        &mut self,
        input: &[u8],
        output: &mut Vec<u8>,
        size: [u32; 2],
    ) -> DmaDecode {
        let [w, h] = size;
        if !(16..=4096).contains(&w)
            || !(16..=4096).contains(&h)
            || (w | h) & 1 != 0
            || w * h > 4096 * 2304
            || input.is_empty()
            || input.len() > MAX_DECODE_PACKET
        {
            return DmaDecode::Failed;
        }
        let Some(api) = &self.api.dma_decoder else {
            output.resize((w * h * 4) as usize, 0);
            return match self.decode(input, output, size) {
                0 => DmaDecode::Delayed,
                1 => DmaDecode::Bgra,
                _ => DmaDecode::Failed,
            };
        };
        let mut raw = std::ptr::null_mut();
        let mut desc = DmaDesc::default();
        let status = unsafe {
            (api.decode)(
                self.handle.as_ptr(),
                input.as_ptr(),
                input.len() as i32,
                w as i32,
                h as i32,
                &mut raw,
                &mut desc,
            )
        };
        if let Some(handle) = NonNull::new(raw) {
            let frame = GpuFrame {
                api,
                handle,
                desc,
                cpu: OnceLock::new(),
            };
            return if status == 2
                && frame.size() == size
                && frame.render_node() != 0
                && frame
                    .desc
                    .planes
                    .iter()
                    .all(|p| p.fd >= 0 && p.pitch > 0 && p.offset >= 0)
            {
                DmaDecode::Surface(frame)
            } else {
                DmaDecode::Failed
            };
        }
        match status {
            0 => DmaDecode::Delayed,
            1 => {
                output.resize((w * h * 4) as usize, 0);
                if unsafe {
                    (api.copy_bgra)(
                        self.handle.as_ptr(),
                        output.as_mut_ptr(),
                        output.len() as i32,
                    )
                } == 1
                {
                    DmaDecode::Bgra
                } else {
                    DmaDecode::Failed
                }
            }
            _ => DmaDecode::Failed,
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
