//! EGL import on the display and GPU that back the current Glow context.

use crate::{client::LinuxGpuFrame, linux_video::DmaPlane};
use eframe::glow::{self, HasContext as _};
use libloading::Library;
use std::{
    ffi::{c_char, c_void, CStr, OsStr},
    os::{
        fd::AsRawFd,
        unix::{ffi::OsStrExt, fs::FileTypeExt, fs::MetadataExt},
    },
    ptr,
    sync::LazyLock,
};

type Handle = *mut c_void;
type GetCurrent = unsafe extern "C" fn() -> Handle;
type QueryString = unsafe extern "C" fn(Handle, i32) -> *const c_char;
type QueryDisplayAttrib = unsafe extern "C" fn(Handle, i32, *mut isize) -> u32;
type QueryFormats = unsafe extern "C" fn(Handle, i32, *mut i32, *mut i32) -> u32;
type CreateImage = unsafe extern "C" fn(Handle, Handle, u32, Handle, *const i32) -> Handle;
type DestroyImage = unsafe extern "C" fn(Handle, Handle) -> u32;
type TargetTexture = unsafe extern "C" fn(u32, Handle);

const EXTENSIONS: i32 = 0x3055;
const DEVICE_EXT: i32 = 0x322c;
const DRM_RENDER_NODE_FILE_EXT: i32 = 0x3377;
const LINUX_DMA_BUF_EXT: u32 = 0x3270;

struct Egl {
    get_current_display: GetCurrent,
    get_current_context: GetCurrent,
    query_string: QueryString,
    query_device_string: QueryString,
    query_display_attrib: QueryDisplayAttrib,
    query_formats: Option<QueryFormats>,
    create_image: CreateImage,
    destroy_image: DestroyImage,
    target_texture: TargetTexture,
    _library: Library,
}

static EGL: LazyLock<Option<Egl>> = LazyLock::new(|| unsafe {
    let library = Library::new("libEGL.so.1").ok()?;
    let get_proc = *library
        .get::<unsafe extern "C" fn(*const c_char) -> *const c_void>(b"eglGetProcAddress")
        .ok()?;
    let proc = |name: &CStr| {
        let address = get_proc(name.as_ptr());
        (!address.is_null()).then_some(address)
    };
    Some(Egl {
        get_current_display: *library.get(b"eglGetCurrentDisplay").ok()?,
        get_current_context: *library.get(b"eglGetCurrentContext").ok()?,
        query_string: *library.get(b"eglQueryString").ok()?,
        query_device_string: std::mem::transmute::<*const c_void, QueryString>(proc(
            c"eglQueryDeviceStringEXT",
        )?),
        query_display_attrib: std::mem::transmute::<*const c_void, QueryDisplayAttrib>(proc(
            c"eglQueryDisplayAttribEXT",
        )?),
        query_formats: proc(c"eglQueryDmaBufFormatsEXT")
            .map(|ptr| std::mem::transmute::<*const c_void, QueryFormats>(ptr)),
        create_image: std::mem::transmute::<*const c_void, CreateImage>(proc(
            c"eglCreateImageKHR",
        )?),
        destroy_image: std::mem::transmute::<*const c_void, DestroyImage>(proc(
            c"eglDestroyImageKHR",
        )?),
        target_texture: std::mem::transmute::<*const c_void, TargetTexture>(proc(
            c"glEGLImageTargetTexture2DOES",
        )?),
        _library: library,
    })
});

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct ContextKey(Handle, Handle);

pub(super) struct Display {
    egl: &'static Egl,
    handle: Handle,
    context: Handle,
    render_node: u64,
    modifiers: bool,
}

impl Display {
    pub(super) fn current(gl: &glow::Context) -> Result<Self, &'static str> {
        if !gl.supported_extensions().contains("GL_OES_EGL_image") || gl.version().major < 3 {
            return Err("GL context lacks EGLImage texturing or GL 3");
        }
        let egl = EGL.as_ref().ok_or("EGL import entry points unavailable")?;
        let handle = unsafe { (egl.get_current_display)() };
        let context = unsafe { (egl.get_current_context)() };
        if handle.is_null() || context.is_null() {
            return Err("Glow is running without a current EGL context");
        }
        let extensions = unsafe { (egl.query_string)(handle, EXTENSIONS) };
        if extensions.is_null() {
            return Err("EGL display extensions unavailable");
        }
        let extensions = unsafe { CStr::from_ptr(extensions) }.to_bytes();
        let has = |extension: &[u8]| {
            extensions
                .split(|&byte| byte == b' ')
                .any(|s| s == extension)
        };
        if !has(b"EGL_EXT_image_dma_buf_import") {
            return Err("EGL display lacks DMA-BUF import");
        }
        let mut device = 0isize;
        if unsafe { (egl.query_display_attrib)(handle, DEVICE_EXT, &mut device) } == 0
            || device == 0
        {
            return Err("EGL device unavailable");
        }
        let node = unsafe { (egl.query_device_string)(device as Handle, DRM_RENDER_NODE_FILE_EXT) };
        if node.is_null() {
            return Err("EGL device has no DRM render node");
        }
        let path = OsStr::from_bytes(unsafe { CStr::from_ptr(node) }.to_bytes());
        let metadata = std::fs::metadata(path).map_err(|_| "could not identify EGL render node")?;
        if !metadata.file_type().is_char_device() || metadata.rdev() == 0 {
            return Err("invalid EGL render node");
        }
        Ok(Self {
            egl,
            handle,
            context,
            render_node: metadata.rdev(),
            modifiers: has(b"EGL_EXT_image_dma_buf_import_modifiers"),
        })
    }

    pub(super) fn context_key(&self) -> ContextKey {
        ContextKey(self.handle, self.context)
    }

    pub(super) fn probe_nv12(&self) -> Result<(), &'static str> {
        if !self.modifiers {
            // The base extension can import linear images but offers no format query.
            return Ok(());
        }
        let query = self
            .egl
            .query_formats
            .ok_or("EGL format query unavailable")?;
        let mut count = 0;
        if unsafe { query(self.handle, 0, ptr::null_mut(), &mut count) } == 0
            || !(1..=4096).contains(&count)
        {
            return Err("could not enumerate EGL DMA-BUF formats");
        }
        let mut formats = vec![0; count as usize];
        if unsafe { query(self.handle, count, formats.as_mut_ptr(), &mut count) } == 0
            || !(1..=formats.len() as i32).contains(&count)
        {
            return Err("could not query EGL DMA-BUF formats");
        }
        let formats = &formats[..count as usize];
        if formats.contains(&i32::from_le_bytes(*b"R8  "))
            && (formats.contains(&i32::from_le_bytes(*b"GR88"))
                || formats.contains(&i32::from_le_bytes(*b"RG88")))
        {
            Ok(())
        } else {
            Err("EGL display lacks NV12 plane formats")
        }
    }

    pub(super) fn import<'a>(
        &'a self,
        frame: &'a LinuxGpuFrame,
    ) -> Result<[Image<'a>; 2], &'static str> {
        if frame.render_node() != self.render_node {
            return Err("VAAPI and EGL selected different DRM render nodes");
        }
        let [width, height] = frame.size();
        let [(luma_fd, luma), (chroma_fd, chroma)] = frame.planes();
        let y = self.plane(luma_fd.as_raw_fd(), luma, width, height)?;
        let uv = self.plane(chroma_fd.as_raw_fd(), chroma, width / 2, height / 2)?;
        Ok([y, uv])
    }

    fn plane(
        &self,
        fd: i32,
        plane: &DmaPlane,
        width: u32,
        height: u32,
    ) -> Result<Image<'_>, &'static str> {
        const NONE: i32 = 0x3038;
        let mut attrs = [
            0x3057,
            width as i32, // EGL_WIDTH
            0x3056,
            height as i32, // EGL_HEIGHT
            0x3271,
            plane.fourcc as i32, // EGL_LINUX_DRM_FOURCC_EXT
            0x3272,
            fd, // EGL_DMA_BUF_PLANE0_FD_EXT
            0x3273,
            plane.offset, // EGL_DMA_BUF_PLANE0_OFFSET_EXT
            0x3274,
            plane.pitch, // EGL_DMA_BUF_PLANE0_PITCH_EXT
            NONE,
            0,
            NONE,
            0,
            NONE,
        ];
        if self.modifiers {
            attrs[12..16].copy_from_slice(&[
                0x3443,
                plane.modifier as i32,
                0x3444,
                (plane.modifier >> 32) as i32,
            ]);
        } else if plane.modifier != 0 {
            return Err("EGL display cannot import tiled DMA-BUFs");
        }
        // EGL takes its own reference to the object. The AVFrame still owns the FD.
        let handle = unsafe {
            (self.egl.create_image)(
                self.handle,
                ptr::null_mut(),
                LINUX_DMA_BUF_EXT,
                ptr::null_mut(),
                attrs.as_ptr(),
            )
        };
        if handle.is_null() {
            return Err("eglCreateImageKHR rejected a DMA-BUF plane");
        }
        Ok(Image {
            display: self,
            handle,
        })
    }
}

pub(super) struct Image<'a> {
    display: &'a Display,
    handle: Handle,
}

impl Image<'_> {
    pub(super) unsafe fn bind_to_texture(&self) {
        (self.display.egl.target_texture)(glow::TEXTURE_2D, self.handle);
    }
}

impl Drop for Image<'_> {
    fn drop(&mut self) {
        unsafe { (self.display.egl.destroy_image)(self.display.handle, self.handle) };
    }
}
