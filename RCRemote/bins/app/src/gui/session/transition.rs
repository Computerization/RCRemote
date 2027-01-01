//! Display-only snapshots. Never feed retained pixels back into the decoder or input mapping.
use super::{egui, fitted_picture, tr, Color32, Duration, Instant, Session, Ui};

#[derive(Default)]
pub(super) struct Transition {
    pub(super) deadline: Option<Instant>,
    pub(super) ordinary: bool,
    picture: Option<Snapshot>,
}

struct Snapshot {
    at: Instant,
    size: [u32; 2],
    texture: Option<egui::TextureHandle>,
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    gpu: super::gpu_video::GpuVideo,
}

impl Transition {
    pub(super) fn clear_picture(&mut self) {
        self.picture = None;
        self.ordinary = false;
    }

    pub(super) fn resume(&mut self) {
        if let Some(snapshot) = &mut self.picture {
            snapshot.at = Instant::now();
        }
    }
}

impl Session {
    pub(in crate::gui) fn updating(&self) -> bool {
        self.transition.deadline.is_some()
    }

    pub(in crate::gui) fn update_expired(&self) -> bool {
        self.transition.deadline.is_some_and(|until| Instant::now() >= until)
    }

    pub(super) fn freeze_desktop(&mut self) {
        if !self.transition.ordinary || self.secure_desktop.is_some() || self.window_view.scoped()
            || (self.texture.handle.is_none() && !self.has_gpu_picture()) {
            return;
        }
        self.transition.picture = Some(Snapshot {
            at: Instant::now(),
            size: self.size,
            texture: self.texture.handle.clone(),
            #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
            gpu: self.gpu_video.snapshot(),
        });
    }

    pub(super) fn host_updating(&mut self, active: bool) {
        if !active {
            self.transition = Transition::default();
            return;
        }
        if self.updating() || !self.connected() { return; }
        self.freeze_desktop();
        self.transition.deadline = Some(Instant::now() + Duration::from_secs(180));
        self.menu = None;
        self.input.suspend(self.handle.as_ref());
        self.release_workspace_input();
        self.pause_app_windows();
        #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
        self.gpu_video.clear();
    }

    pub(super) fn show_transition(&mut self, ui: &mut Ui) -> bool {
        let updating = self.updating();
        if !updating {
            if self.window_view.scoped() || self.transition.picture.is_none()
                || (self.desktop_available && (self.texture.handle.is_some() || self.has_gpu_picture())) {
                return false;
            }
            if self.transition.picture.as_ref().is_some_and(|p| p.at.elapsed() > Duration::from_millis(1200)) {
                self.transition.clear_picture();
                return false;
            }
        }
        let bounds = ui.max_rect();
        if let Some(picture) = &self.transition.picture {
            let area = fitted_picture(bounds, picture.size);
            if let Some(texture) = &picture.texture {
                ui.painter().image(texture.id(), area,
                    egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)), Color32::WHITE);
            }
            #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
            picture.gpu.paint(ui, area, false);
        }
        ui.painter().rect_filled(bounds, 0, Color32::from_black_alpha(if updating { 115 } else { 48 }));
        let label = if updating {
            tr!("被控端正在更新", "Remote device is updating")
        } else {
            tr!("正在切换桌面", "Switching desktops")
        };
        let center = bounds.center();
        let badge = egui::Rect::from_center_size(center, egui::vec2(272.0, 56.0));
        ui.painter().rect_filled(badge, 14, Color32::from_rgb(26, 30, 37));
        egui::Spinner::new().color(Color32::from_rgb(75, 217, 195)).paint_at(ui,
            egui::Rect::from_center_size(center - egui::vec2(111.0, 0.0), egui::Vec2::splat(20.0)));
        ui.painter().text(center + egui::vec2(14.0, 0.0), egui::Align2::CENTER_CENTER,
            label, egui::FontId::proportional(16.0), Color32::WHITE);
        ui.ctx().request_repaint_after(Duration::from_millis(33));
        true
    }
}
