//! Windows video presentation on the egui Glow context.

use super::video_plane::{Plane, Presentation};
use eframe::{egui, egui_glow, glow};
use glow::HasContext as _;
use std::ffi::{c_char, c_void, CStr};
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use windows::core::Interface as _;
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
use windows::Win32::Graphics::Direct3D11::{ID3D11Texture2D, D3D11_BIND_SHADER_RESOURCE};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

const PROBE: u8 = 0;
const READY: u8 = 1;
const FAILED: u8 = 2;

pub(super) struct GpuVideo {
    state: Option<Arc<AtomicU8>>,
    pub(super) latest: Option<ID3D11Texture2D>,
    decoder_enabled: bool,
    plane: Arc<Mutex<Plane>>,
    direct: bool,
    reported_wgl_blit: Arc<AtomicBool>,
}

impl Default for GpuVideo {
    fn default() -> Self {
        Self {
            state: (std::env::var_os("RCR_GPU_VIDEO").as_deref()
                != Some(std::ffi::OsStr::new("0")))
            .then(|| Arc::new(AtomicU8::new(PROBE))),
            latest: None,
            decoder_enabled: false,
            plane: Arc::default(),
            direct: std::env::var_os("RCR_VIDEO_PLANE").as_deref()
                != Some(std::ffi::OsStr::new("0")),
            reported_wgl_blit: Arc::default(),
        }
    }
}

impl GpuVideo {
    // Detached snapshot: no live sink, decoder state or direct visual.
    pub(super) fn snapshot(&self) -> Self {
        Self {
            latest: self.latest.clone(),
            state: Some(Arc::new(AtomicU8::new(READY))),
            direct: false,
            ..Self::default()
        }
    }

    pub(super) fn can_present_directly(&self) -> bool {
        self.direct && self.accepts_frames() && self.plane.lock().unwrap().allows_direct()
    }

    pub(super) fn effects_source(&self) -> bool {
        self.latest.as_ref().is_some_and(|texture| unsafe {
            let mut desc = Default::default();
            texture.GetDesc(&mut desc);
            desc.BindFlags & D3D11_BIND_SHADER_RESOURCE.0 as u32 != 0
                && texture.GetDevice().is_ok_and(|device| device.GetFeatureLevel().0 >= D3D_FEATURE_LEVEL_11_0.0)
        })
    }

    pub(super) fn set_effects(&self, interpolate: bool, upscale: bool) {
        self.plane.lock().unwrap().set_effects(interpolate, upscale);
    }

    pub(super) fn stats_corner(&self, corner: Option<[i32; 2]>) {
        self.plane.lock().unwrap().stats_corner = corner;
    }

    pub(super) fn rates(&self) -> Option<(f64, f64)> {
        self.plane.lock().unwrap().rates()
    }

    pub(super) fn effect_pressure(&self) -> Option<std::time::Instant> {
        self.plane.lock().unwrap().effect_pressure()
    }

    pub(super) fn synchronize(&self, enabled: bool) {
        self.plane.lock().unwrap().synchronize(enabled);
    }

    pub(super) fn clear(&mut self) {
        if self.latest.take().is_some() {
            self.plane.lock().unwrap().suspend();
        }
    }

    pub(super) fn sync_decoder(&mut self, handle: &crate::client::ClientHandle) {
        let Some(state) = &self.state else { return };
        match state.load(Ordering::Acquire) {
            READY if !self.decoder_enabled => {
                if self.direct {
                    Plane::connect(&self.plane, handle);
                }
                handle.set_gpu_decode_enabled(true);
                self.decoder_enabled = true;
            }
            FAILED if self.decoder_enabled => {
                self.decoder_enabled = false;
                handle.set_video_sink(None);
                self.latest = None;
                self.plane.lock().unwrap().disconnect();
                handle.gpu_decode_failed();
            }
            _ => {}
        }
    }

    pub(super) fn recover(&mut self, handle: &crate::client::ClientHandle) {
        // Disable both presentation paths for this connection only. A late
        // probe callback must not enable direct rendering again.
        if let Some(state) = self.state.take() {
            state.store(FAILED, Ordering::Release);
        }
        handle.set_video_sink(None);
        self.latest = None;
        self.plane.lock().unwrap().disconnect();
        self.decoder_enabled = false;
        handle.set_gpu_decode_enabled(false);
        handle.reset_picture();
    }

    pub(super) fn accepts_frames(&self) -> bool {
        self.state
            .as_ref()
            .is_some_and(|state| state.load(Ordering::Acquire) == READY)
    }

    pub(super) fn paint(&self, ui: &egui::Ui, rect: egui::Rect, unobstructed: bool) {
        let Some(state) = &self.state else { return };
        let probing = state.load(Ordering::Acquire) == PROBE;
        let texture = self.latest.clone();
        if !probing && (texture.is_none() || !self.accepts_frames()) {
            return;
        }
        let state = Arc::clone(state);
        let ctx = ui.ctx().clone();
        let viewport = ctx.viewport_id();
        let plane = self.plane.clone();
        let reported_wgl_blit = self.reported_wgl_blit.clone();
        let direct = self.direct && unobstructed;
        let can_probe_plane = self.direct && viewport != egui::ViewportId::ROOT;
        ui.painter().add(egui::PaintCallback {
            rect,
            callback: Arc::new(egui_glow::CallbackFn::new(move |info, painter| {
                let current = state.load(Ordering::Acquire);
                if current == FAILED || (current == READY && texture.is_none()) {
                    return;
                }
                let hwnd = unsafe { WindowFromDC(wglGetCurrentDC()) } as usize;
                if current == PROBE && can_probe_plane && hwnd != 0 {
                    let _ = state.compare_exchange(PROBE, READY, Ordering::AcqRel, Ordering::Acquire);
                    ctx.request_repaint_of(viewport);
                    return;
                }
                let texture = if let Some(texture) = &texture {
                    let presentation = {
                        let mut slot = plane.lock().unwrap();
                        if state.load(Ordering::Acquire) == FAILED {
                            return;
                        }
                        let dst = info.viewport_in_pixels();
                        slot.paint(
                            hwnd,
                            [dst.left_px, dst.top_px, dst.width_px, dst.height_px],
                            direct,
                            texture,
                        )
                    };
                    match presentation {
                        Presentation::Direct => return,
                        Presentation::Empty => {
                            // The GUI notification can arrive just before the sink.
                            ctx.request_repaint_after_for(
                                std::time::Duration::from_millis(100),
                                viewport,
                            );
                            return;
                        }
                        Presentation::Pending => {
                            ctx.request_repaint_after_for(
                                std::time::Duration::from_millis(16),
                                viewport,
                            );
                            return;
                        }
                        Presentation::Cpu => {
                            state.store(FAILED, Ordering::Release);
                            ctx.request_repaint_of(viewport);
                            return;
                        }
                        Presentation::Composited(texture) => Some(texture),
                    }
                } else {
                    None
                };
                let result = unsafe {
                    Interop::load()
                        .ok_or("WGL_NV_DX_interop2 unavailable")
                        .and_then(|interop| {
                            if let Some(texture) = &texture {
                                interop.draw(painter.gl(), texture, &info).map(|blitted| {
                                    if blitted && !reported_wgl_blit.swap(true, Ordering::Relaxed) {
                                        rcremote::info!("[video] presentation=wgl_interop transfer=framebuffer_gpu_blit");
                                    }
                                })
                            } else {
                                Ok(())
                            }
                        })
                };
                match result {
                    Ok(()) if current == PROBE => {
                        let _ = state.compare_exchange(PROBE, READY, Ordering::AcqRel, Ordering::Acquire);
                        ctx.request_repaint_of(viewport);
                    }
                    Err(reason) => {
                        state.store(FAILED, Ordering::Release);
                        rcremote::info!("GPU video fallback: {reason}");
                        ctx.request_repaint_of(viewport);
                    }
                    Ok(()) => {}
                }
            })),
        });
    }
}

type Handle = *mut c_void;
type Bool = i32;

#[link(name = "user32")]
unsafe extern "system" {
    fn WindowFromDC(dc: Handle) -> Handle;
}

#[link(name = "opengl32")]
unsafe extern "system" {
    fn wglGetProcAddress(name: *const c_char) -> *const c_void;
    fn wglGetCurrentDC() -> Handle;
}

struct Interop {
    open: unsafe extern "system" fn(Handle) -> Handle,
    close: unsafe extern "system" fn(Handle) -> Bool,
    register: unsafe extern "system" fn(Handle, Handle, u32, u32, u32) -> Handle,
    unregister: unsafe extern "system" fn(Handle, Handle) -> Bool,
    lock: unsafe extern "system" fn(Handle, i32, *mut Handle) -> Bool,
    unlock: unsafe extern "system" fn(Handle, i32, *mut Handle) -> Bool,
}

impl Interop {
    unsafe fn load() -> Option<Self> {
        macro_rules! proc {
            ($name:literal) => {{
                let address = wglGetProcAddress(concat!($name, "\0").as_ptr().cast());
                if matches!(address as usize, 0..=3 | usize::MAX) {
                    return None;
                }
                std::mem::transmute::<*const c_void, _>(address)
            }};
        }
        let dc = wglGetCurrentDC();
        if dc.is_null() {
            return None;
        }
        let strings: unsafe extern "system" fn(Handle) -> *const c_char =
            proc!("wglGetExtensionsStringARB");
        let strings = strings(dc);
        if strings.is_null()
            || !CStr::from_ptr(strings)
                .to_bytes()
                .split(|&b| b == b' ')
                .any(|name| name == b"WGL_NV_DX_interop2")
        {
            return None;
        }
        Some(Self {
            open: proc!("wglDXOpenDeviceNV"),
            close: proc!("wglDXCloseDeviceNV"),
            register: proc!("wglDXRegisterObjectNV"),
            unregister: proc!("wglDXUnregisterObjectNV"),
            lock: proc!("wglDXLockObjectsNV"),
            unlock: proc!("wglDXUnlockObjectsNV"),
        })
    }

    unsafe fn draw(
        &self,
        gl: &glow::Context,
        texture: &ID3D11Texture2D,
        info: &egui::PaintCallbackInfo,
    ) -> Result<bool, &'static str> {
        let dst = info.viewport_in_pixels();
        if dst.width_px <= 0 || dst.height_px <= 0 {
            return Ok(false);
        }
        let mut desc = Default::default();
        texture.GetDesc(&mut desc);
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
            || desc.ArraySize != 1
            || desc.MipLevels != 1
            || desc.SampleDesc.Count != 1
        {
            return Err("unsupported D3D11 video texture layout");
        }
        if gl.get_parameter_i32(glow::SAMPLES) > 1 {
            return Err("multisampled GL video target");
        }
        let width = i32::try_from(desc.Width).map_err(|_| "invalid texture width")?;
        let height = i32::try_from(desc.Height).map_err(|_| "invalid texture height")?;
        let device = texture.GetDevice().map_err(|_| "missing D3D11 device")?;
        let name = gl
            .create_texture()
            .map_err(|_| "GL texture allocation failed")?;
        let framebuffer = match gl.create_framebuffer() {
            Ok(framebuffer) => framebuffer,
            Err(_) => {
                gl.delete_texture(name);
                return Err("GL framebuffer allocation failed");
            }
        };

        // Realize the GL object before WGL associates its storage with D3D11.
        let previous_texture =
            NonZeroU32::new(gl.get_parameter_i32(glow::TEXTURE_BINDING_2D) as u32)
                .map(glow::NativeTexture);
        gl.bind_texture(glow::TEXTURE_2D, Some(name));
        gl.bind_texture(glow::TEXTURE_2D, previous_texture);
        let interop = (self.open)(device.as_raw());
        let result = if interop.is_null() {
            Err("wglDXOpenDeviceNV failed")
        } else {
            let result = self.blit(gl, texture, info, name, framebuffer, interop, width, height);
            (self.close)(interop);
            result
        };
        gl.delete_framebuffer(framebuffer);
        gl.delete_texture(name);
        result.map(|()| true)
    }

    unsafe fn blit(
        &self,
        gl: &glow::Context,
        texture: &ID3D11Texture2D,
        info: &egui::PaintCallbackInfo,
        name: glow::NativeTexture,
        framebuffer: glow::NativeFramebuffer,
        interop: Handle,
        width: i32,
        height: i32,
    ) -> Result<(), &'static str> {
        const WGL_ACCESS_READ_ONLY_NV: u32 = 0;
        let mut object = (self.register)(
            interop,
            texture.as_raw(),
            name.0.get(),
            glow::TEXTURE_2D,
            WGL_ACCESS_READ_ONLY_NV,
        );
        if object.is_null() {
            return Err("wglDXRegisterObjectNV failed");
        }
        let result = if (self.lock)(interop, 1, &mut object) == 0 {
            Err("wglDXLockObjectsNV failed")
        } else {
            let previous =
                NonZeroU32::new(gl.get_parameter_i32(glow::READ_FRAMEBUFFER_BINDING) as u32)
                    .map(glow::NativeFramebuffer);
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(framebuffer));
            gl.framebuffer_texture_2d(
                glow::READ_FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(name),
                0,
            );
            let result = if gl.check_framebuffer_status(glow::READ_FRAMEBUFFER)
                != glow::FRAMEBUFFER_COMPLETE
            {
                Err("interop framebuffer incomplete")
            } else {
                let dst = info.viewport_in_pixels();
                // D3D row zero is the top of the picture. GL framebuffer row zero is the bottom.
                gl.blit_framebuffer(
                    0,
                    height,
                    width,
                    0,
                    dst.left_px,
                    dst.from_bottom_px,
                    dst.left_px + dst.width_px,
                    dst.from_bottom_px + dst.height_px,
                    glow::COLOR_BUFFER_BIT,
                    glow::LINEAR,
                );
                if gl.get_error() == glow::NO_ERROR {
                    Ok(())
                } else {
                    Err("GL video blit failed")
                }
            };
            gl.framebuffer_texture_2d(
                glow::READ_FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                None,
                0,
            );
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, previous);
            if (self.unlock)(interop, 1, &mut object) == 0 {
                Err("wglDXUnlockObjectsNV failed")
            } else {
                result
            }
        };
        if (self.unregister)(interop, object) == 0 {
            return Err("wglDXUnregisterObjectNV failed");
        }
        result
    }
}
