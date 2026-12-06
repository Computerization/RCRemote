use super::Controller;
use crate::theme::{status_line, ACCENT, CANVAS, INK, WHITE};
use eframe::egui::{self, Align2, Color32, Context, Frame, RichText};
use rcr::frontend::{SessionStats, FRAME_RATES, RATE_LIMITED, STATS_LABEL};
use rcremote::proto::ALL_MONITORS;
use rcremote::rate::{kbps_to_slider, preset_label, slider_to_kbps, BITRATE_PRESETS_KBPS};
use rcremote::transport::TransportKind;

impl Controller {
    pub(super) fn session(&mut self, ctx: &Context) {
        let Some(route) = self.route else { return };
        let mut stop = false;
        egui::TopBottomPanel::top("session-actions").show(ctx, |ui| {
            ui.menu_button("菜单", |ui| {
                let fullscreen = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
                if ui
                    .button(if fullscreen { "退出全屏" } else { "全屏" })
                    .clicked()
                {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fullscreen));
                    ui.close_menu();
                }
                ui.menu_button("屏幕", |ui| self.screens(ui));
                ui.menu_button("画面", |ui| self.picture(ui));
                ui.menu_button("操作", |ui| {
                    ui.checkbox(&mut self.view_only, "只观看");
                    if ui.checkbox(&mut self.clipboard, "同步剪贴板").changed() {
                        if let Some(handle) = &self.handle {
                            handle.set_clipboard_sync(self.clipboard);
                        }
                    }
                });
                ui.menu_button("文件", |ui| self.file_menu(ui));
                ui.checkbox(&mut self.overlay, STATS_LABEL);
                ui.separator();
                stop = ui.button("断开连接").clicked();
            });
            if !self.status.is_empty() {
                status_line(ui, &self.status);
            }
        });
        if stop {
            self.stop();
            self.status = "已断开连接".into();
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
            return;
        }
        egui::CentralPanel::default()
            .frame(Frame::new().fill(CANVAS))
            .show(ctx, |ui| {
                if let (Some(texture), Some(handle)) = (&self.texture, &self.handle) {
                    let available = ui.available_size();
                    let [width, height] = self.size.map(|value| value.max(1));
                    let scale = (available.x / width as f32).min(available.y / height as f32);
                    let area = egui::Rect::from_center_size(
                        ui.max_rect().center(),
                        egui::vec2(width as f32, height as f32) * scale,
                    );
                    let canvas = ui.allocate_rect(area, egui::Sense::click_and_drag());
                    ui.painter().image(
                        texture.id(),
                        area,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        Color32::WHITE,
                    );
                    self.input
                        .forward(ui, &canvas, handle, self.size, self.view_only);
                } else {
                    ui.centered_and_justified(|ui| {
                        ui.label(RichText::new("等待画面").color(WHITE))
                    });
                }
            });
        if self.overlay {
            self.draw_stats(ctx, route);
        }
        let paths = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect::<Vec<_>>()
        });
        if !paths.is_empty() {
            if let Some(handle) = &self.handle {
                handle.send_files(paths);
            }
        }
    }

    fn draw_stats(&self, ctx: &Context, route: TransportKind) {
        let rows = SessionStats {
            route,
            peer: self.peer.as_ref(),
            size: self.size.into(),
            fps: self.fps,
            kbps: self.kbps,
            rtt: self.rtt,
            target_fps: self.goal,
            bitrate_cap: self.bitrate,
            monitor: self.monitor,
            monitors: self.monitors,
            true_color: self.actual_true_color,
            view_only: self.view_only,
            clipboard: self.clipboard,
        }
        .rows();
        egui::Area::new(egui::Id::new("session-parameters"))
            .anchor(Align2::RIGHT_BOTTOM, egui::vec2(-16.0, -16.0))
            .interactable(false)
            .show(ctx, |ui| {
                Frame::new()
                    .fill(Color32::from_black_alpha(200))
                    .inner_margin(12)
                    .show(ui, |ui| {
                        egui::Grid::new("session-parameter-rows")
                            .spacing([12.0, 4.0])
                            .show(ui, |ui| {
                                for (label, value) in rows {
                                    ui.label(RichText::new(label).color(WHITE));
                                    ui.label(RichText::new(value).color(WHITE).strong());
                                    ui.end_row();
                                }
                            });
                        if self.limited {
                            ui.label(
                                RichText::new(RATE_LIMITED)
                                    .color(INK)
                                    .background_color(ACCENT)
                                    .strong(),
                            );
                        }
                    });
            });
    }

    fn screens(&self, ui: &mut egui::Ui) {
        let Some(handle) = &self.handle else { return };
        for index in 0..self.monitors.min(usize::from(ALL_MONITORS)) {
            if ui
                .selectable_label(self.monitor == index as u8, format!("屏幕 {}", index + 1))
                .clicked()
            {
                handle.select_monitor(index as u8);
                ui.close_menu();
            }
        }
        if self.monitors > 1
            && ui
                .selectable_label(self.monitor == ALL_MONITORS, "全部屏幕")
                .clicked()
        {
            handle.select_monitor(ALL_MONITORS);
            ui.close_menu();
        }
    }

    fn picture(&mut self, ui: &mut egui::Ui) {
        let fps = self.goal;
        let bitrate = self.bitrate;
        let color_changed = ui.checkbox(&mut self.true_color, "真彩色").changed();
        ui.menu_button(format!("帧率 · {} FPS", self.goal), |ui| {
            for &value in FRAME_RATES {
                if ui
                    .selectable_value(&mut self.goal, value, format!("{value} FPS"))
                    .changed()
                {
                    ui.close_menu();
                }
            }
        });
        ui.menu_button(
            format!("码率上限 · {}", preset_label(self.bitrate)),
            |ui| {
                let mut position = kbps_to_slider(self.bitrate);
                if ui
                    .add(
                        egui::Slider::new(&mut position, 0.0..=1.0)
                            .show_value(false)
                            .text(preset_label(self.bitrate)),
                    )
                    .changed()
                {
                    self.bitrate = slider_to_kbps(position);
                }
                for &value in BITRATE_PRESETS_KBPS {
                    if ui
                        .selectable_value(&mut self.bitrate, value, preset_label(value))
                        .changed()
                    {
                        ui.close_menu();
                    }
                }
            },
        );
        if color_changed || fps != self.goal || bitrate != self.bitrate {
            self.tune();
        }
        let Some(handle) = &self.handle else { return };
        if let Some(modes) = self
            .modes
            .as_ref()
            .filter(|m| m.monitor == self.monitor && !m.modes.is_empty())
        {
            ui.menu_button("远端分辨率", |ui| {
                for &mode in &modes.modes {
                    let selected = [u32::from(mode.0), u32::from(mode.1)] == self.size;
                    if ui
                        .selectable_label(selected, format!("{} × {}", mode.0, mode.1))
                        .clicked()
                    {
                        handle.set_display_mode(self.monitor, mode);
                        ui.close_menu();
                    }
                }
            });
        }
        if ui.button("刷新画面").clicked() {
            handle.request_keyframe();
            ui.close_menu();
        }
    }

    fn file_menu(&self, ui: &mut egui::Ui) {
        let Some(handle) = &self.handle else { return };
        ui.label("拖入文件可发送");
        if ui.button("刷新远端共享文件").clicked() {
            handle.query_shared_files();
        }
        if ui
            .add_enabled(handle.transferring(), egui::Button::new("取消传输"))
            .clicked()
        {
            handle.cancel_files();
        }
        if let Some(files) = &self.files {
            if files.is_empty() {
                ui.label("远端没有共享文件");
            }
            for (name, _) in files {
                if ui.button(name).clicked() {
                    handle.download_file(name.clone());
                    ui.close_menu();
                }
            }
        }
    }
}
