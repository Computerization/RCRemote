//! Session-local presentation queue. Decoder submissions never wait for an egui
//! pass or for VSync; the native worker owns the swap chain and a single slot.
use crate::client::FrameInfo;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

unsafe extern "C" {
    fn rcr_plane_new(hwnd: *mut c_void, texture: *mut c_void) -> *mut c_void;
    fn rcr_plane_present(
        ctx: *mut c_void,
        texture: *mut c_void,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> i32;
    fn rcr_plane_status(ctx: *mut c_void) -> i32;
    fn rcr_plane_free(ctx: *mut c_void);
}

struct Worker(NonNull<c_void>);
// All graphics objects live on the private native thread. Its public calls
// only exchange COM references and signal/join that thread, serialized below.
unsafe impl Send for Worker {}
impl Drop for Worker {
    fn drop(&mut self) {
        unsafe { rcr_plane_free(self.0.as_ptr()) }
    }
}

#[derive(Default)]
pub(super) struct Plane {
    worker: Option<Worker>,
    rect: [i32; 4],
    hwnd: usize,
    started: Option<Instant>,
    failed: bool,
    last: Option<ID3D11Texture2D>,
}

impl Plane {
    pub(super) fn suspend(&mut self) {
        self.worker = None;
        self.started = None;
        self.last = None;
    }

    fn send(&mut self, texture: &ID3D11Texture2D) -> bool {
        let Some(worker) = &self.worker else {
            return false;
        };
        let [x, y, w, h] = self.rect;
        unsafe { rcr_plane_present(worker.0.as_ptr(), texture.as_raw(), x, y, w, h) == 1 }
    }

    pub(super) fn connect(slot: &Arc<Mutex<Self>>, handle: &crate::client::ClientHandle) {
        let weak = Arc::downgrade(slot);
        handle.set_video_sink(Some(Arc::new(move |frame: Option<&FrameInfo>| {
            let Some(slot) = weak.upgrade() else { return };
            let mut plane = slot.lock().unwrap();
            let Some(texture) = frame.and_then(|frame| frame.gpu_texture.as_ref()) else {
                plane.suspend();
                return;
            };
            if plane.worker.is_some() && !plane.send(texture) {
                plane.failed = true;
                plane.suspend();
            }
            plane.last = Some(texture.clone());
        })));
    }

    /// Only the view supplies HWND and physical coordinates. A repaint must
    /// never requeue an older texture over a newer one from the receive thread.
    pub(super) fn show(
        &mut self,
        hwnd: usize,
        rect: [i32; 4],
        initial: &ID3D11Texture2D,
    ) -> Option<bool> {
        if self.failed || hwnd == 0 || rect[2] <= 0 || rect[3] <= 0 {
            self.suspend();
            return None;
        }
        if self.hwnd != hwnd && self.worker.is_some() {
            self.suspend();
        }
        self.hwnd = hwnd;
        let resized = rect != self.rect;
        self.rect = rect;
        let texture = self.last.clone().unwrap_or_else(|| initial.clone());
        let create = self.worker.is_none();
        if create {
            self.worker = NonNull::new(unsafe { rcr_plane_new(hwnd as *mut _, texture.as_raw()) })
                .map(Worker);
            self.started = Some(Instant::now());
        }
        let ok = !(create || resized) || self.send(&texture);
        let status = self
            .worker
            .as_ref()
            .map_or(-1, |worker| unsafe { rcr_plane_status(worker.0.as_ptr()) });
        if !ok
            || status < 0
            || (status == 0
                && self
                    .started
                    .is_some_and(|t| t.elapsed() > Duration::from_secs(1)))
        {
            self.failed = true;
            self.suspend();
            rcremote::warn2!("[video] native presentation unavailable; using composited path");
            return None;
        }
        if status == 1 && self.started.take().is_some() {
            rcremote::info!("[video] presentation=direct_composition");
        }
        Some(status == 1)
    }
}
