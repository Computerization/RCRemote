//! Draw retained VideoToolbox frames in the current egui Glow context.

use crate::client::{ClientHandle, MacGpuFrame};
use eframe::{egui, egui_glow};
use std::{
    ffi::c_void,
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc,
    },
};

const PROBE: u8 = u8::MAX;

extern "C" {
    fn rcr_macos_video_present_probe() -> u8;
    fn rcr_macos_video_present_draw(
        pixels: *mut c_void,
        format: u8,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> bool;
}

pub(super) struct GpuVideo {
    state: Arc<AtomicU8>,
    pub(super) latest: Option<Arc<MacGpuFrame>>,
}

impl Default for GpuVideo {
    fn default() -> Self {
        Self {
            state: Arc::new(AtomicU8::new(PROBE)),
            latest: None,
        }
    }
}

impl GpuVideo {
    pub(super) fn snapshot(&self) -> Self {
        Self { state: self.state.clone(), latest: self.latest.clone() }
    }

    /// Pass this mask through to the decoder. Zero selects the CPU path,
    /// including while the first Glow callback is still pending.
    fn formats(&self) -> u8 {
        match self.state.load(Ordering::Acquire) {
            PROBE => 0,
            formats => formats,
        }
    }

    pub(super) fn clear(&mut self) {
        self.latest = None;
    }

    pub(super) fn sync_decoder(&self, handle: &ClientHandle) {
        let formats = self.formats();
        if handle.gpu_surface_formats() != formats {
            handle.set_gpu_surface_formats(formats);
        }
    }

    pub(super) fn accepts_frames(&self) -> bool {
        let formats = self.formats();
        formats != 0
            && self
                .latest
                .as_ref()
                .is_none_or(|frame| formats & frame.surface_format() != 0)
    }

    pub(super) fn fallback_frame(&mut self) -> Option<Arc<Vec<u8>>> {
        if self.accepts_frames() {
            return None;
        }
        // The session uploads this once and keeps the resulting egui texture.
        // Release the presenter lease even when this readback fails; subsequent
        // decoder output will use the CPU path after sync_decoder.
        self.latest.take()?.read_bgra()
    }

    pub(super) fn paint(&self, ui: &egui::Ui, rect: egui::Rect, _unobstructed: bool) {
        let formats = self.state.load(Ordering::Acquire);
        if !ui.is_rect_visible(rect)
            || (formats != PROBE
                && !self
                    .latest
                    .as_ref()
                    .is_some_and(|frame| formats & frame.surface_format() != 0))
        {
            return;
        }
        let state = self.state.clone();
        let frame = self.latest.clone();
        let ctx = ui.ctx().clone();
        let viewport = ctx.viewport_id();
        ui.painter().add(egui::PaintCallback {
            rect,
            callback: Arc::new(egui_glow::CallbackFn::new(move |info, _painter| {
                let dst = info.viewport_in_pixels();
                if dst.width_px <= 0 || dst.height_px <= 0 {
                    return;
                }
                let formats = state.load(Ordering::Acquire);
                if formats == PROBE {
                    let probed = unsafe { rcr_macos_video_present_probe() };
                    state.store(probed, Ordering::Release);
                    ctx.request_repaint_of(viewport);
                    return;
                }

                let Some(frame) = frame
                    .as_ref()
                    .filter(|frame| formats & frame.surface_format() != 0)
                else {
                    return;
                };
                let drawn = unsafe {
                    rcr_macos_video_present_draw(
                        frame.as_raw(),
                        frame.surface_format(),
                        dst.left_px,
                        dst.from_bottom_px,
                        dst.width_px,
                        dst.height_px,
                    )
                };
                if !drawn {
                    // A Metal NV12 import can fail even when CGL can still
                    // draw BGRA. Drop only the path that failed this draw.
                    state.fetch_and(!frame.surface_format(), Ordering::AcqRel);
                    ctx.request_repaint_of(viewport);
                }
            })),
        });
    }
}
