//! Linux video presentation on an EGL-backed egui Glow context.

#[path = "linux_gpu_draw.rs"]
mod draw;
#[path = "linux_gpu_egl.rs"]
mod egl;

use crate::client::{ClientHandle, LinuxGpuFrame};
use eframe::{egui, egui_glow};
use std::sync::{
    atomic::{AtomicU8, Ordering},
    Arc,
};

pub(super) use crate::linux_video::FORMAT_NV12;

const PROBE: u8 = 0;
const READY: u8 = 1;
const FAILED: u8 = 2;

pub(super) struct GpuVideo {
    state: Arc<AtomicU8>,
    pub(super) latest: Option<Arc<LinuxGpuFrame>>,
}

impl Default for GpuVideo {
    fn default() -> Self {
        let enabled = std::env::var_os("RCR_GPU_VIDEO").as_deref()
            != Some(std::ffi::OsStr::new("0"))
            && crate::linux_video::supports_dma_decode();
        Self {
            state: Arc::new(AtomicU8::new(if enabled { PROBE } else { FAILED })),
            latest: None,
        }
    }
}

impl GpuVideo {
    pub(super) fn snapshot(&self) -> Self {
        Self { state: self.state.clone(), latest: self.latest.clone() }
    }

    pub(super) fn clear(&mut self) {
        self.latest = None;
    }

    pub(super) fn sync_decoder(&self, handle: &ClientHandle) {
        let formats = if self.accepts_frames() {
            FORMAT_NV12
        } else {
            0
        };
        if handle.gpu_surface_formats() != formats {
            handle.set_gpu_surface_formats(formats);
        }
    }

    pub(super) fn accepts_frames(&self) -> bool {
        self.state.load(Ordering::Acquire) == READY
    }

    pub(super) fn fallback_frame(&self) -> Option<Arc<Vec<u8>>> {
        if self.state.load(Ordering::Acquire) == FAILED {
            self.latest.as_ref()?.download_bgra()
        } else {
            None
        }
    }

    pub(super) fn paint(&self, ui: &egui::Ui, rect: egui::Rect, _unobstructed: bool) {
        let current = self.state.load(Ordering::Acquire);
        if current == FAILED || (current == READY && self.latest.is_none()) {
            return;
        }
        let state = Arc::clone(&self.state);
        let frame = self.latest.clone();
        let ctx = ui.ctx().clone();
        let viewport = ctx.viewport_id();
        ui.painter().add(egui::PaintCallback {
            rect,
            callback: Arc::new(egui_glow::CallbackFn::new(move |_info, painter| {
                let current = state.load(Ordering::Acquire);
                if current == FAILED || (current == READY && frame.is_none()) {
                    return;
                }
                let gl = painter.gl();
                let result = egl::Display::current(gl).and_then(|display| {
                    if current == PROBE {
                        display.probe_nv12()?;
                    }
                    if let Some(frame) = &frame {
                        draw::present(gl, &display, frame)?;
                    }
                    Ok(())
                });
                match result {
                    Ok(()) if current == PROBE => {
                        let _ = state.compare_exchange(
                            PROBE,
                            READY,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        );
                        ctx.request_repaint_of(viewport);
                    }
                    Err(reason) => {
                        if state.swap(FAILED, Ordering::AcqRel) != FAILED && current == READY {
                            rcremote::warn2!("linux_gpu_present_failed reason={reason}");
                        }
                        ctx.request_repaint_of(viewport);
                    }
                    Ok(()) => {}
                }
            })),
        });
    }
}
