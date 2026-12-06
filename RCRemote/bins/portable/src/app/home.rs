use super::Controller;
use crate::theme::{status_line, ACCENT, PAPER, RULE, WHITE};
use eframe::egui::{self, Context, Frame, RichText};
use rcr::connection::PreviewTarget;

impl Controller {
    pub(super) fn home(&mut self, ctx: &Context) {
        egui::CentralPanel::default()
            .frame(Frame::new().fill(PAPER).inner_margin(28))
            .show(ctx, |ui| {
                ui.add_space(18.0);
                ui.label(RichText::new("RCRemote").size(36.0).strong());
                ui.add_space(16.0);
                ui.set_max_width(540.0);
                Frame::new()
                    .fill(WHITE)
                    .stroke(egui::Stroke::new(1.0_f32, RULE))
                    .inner_margin(20)
                    .show(ui, |ui| self.connection_form(ui));
                ui.add_space(12.0);
                ui.label(format!("v{}", rcremote::VERSION_STR));
            });
    }

    fn connection_form(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("连接远端设备").size(21.0).strong());
        ui.add_space(6.0);
        let ready = self.handle.is_none();
        let input = ui.add_enabled(
            ready,
            egui::TextEdit::singleline(&mut self.code)
                .hint_text("粘贴被控端连接码")
                .password(true)
                .char_limit(768)
                .desired_width(ui.available_width()),
        );
        if input.changed() {
            self.status.clear();
        }
        self.preview
            .set_target(PreviewTarget::from_input(&self.code));
        self.preview.poll();
        let submit = input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        let label = if ready { "连接" } else { "取消连接" };
        let button = egui::Button::new(RichText::new(label).strong())
            .fill(ACCENT)
            .min_size(egui::vec2(104.0, 38.0));
        if ui
            .add_enabled(!ready || !self.code.trim().is_empty(), button)
            .clicked()
            || (ready && submit)
        {
            if ready {
                self.connect();
            } else {
                self.stop();
                self.status.clear();
            }
        }
        for line in self.preview.lines() {
            status_line(ui, &line);
        }
        if !self.status.is_empty() {
            status_line(ui, &self.status);
        }
    }
}
