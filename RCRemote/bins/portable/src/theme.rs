use eframe::egui::{self, Color32, Context, Frame, RichText};
use std::sync::Arc;

pub const PAPER: Color32 = Color32::from_rgb(244, 243, 236);
pub const WHITE: Color32 = Color32::from_rgb(255, 255, 250);
pub const INK: Color32 = Color32::from_rgb(23, 24, 22);
pub const RULE: Color32 = Color32::from_rgb(193, 194, 181);
pub const ACCENT: Color32 = Color32::from_rgb(255, 250, 0);
pub const CANVAS: Color32 = Color32::from_rgb(8, 9, 8);

pub fn style(ctx: &Context) {
    let mut visuals = egui::Visuals::light();
    visuals.override_text_color = Some(INK);
    visuals.panel_fill = PAPER;
    visuals.window_fill = WHITE;
    visuals.extreme_bg_color = WHITE;
    visuals.widgets.inactive.bg_fill = WHITE;
    visuals.widgets.inactive.weak_bg_fill = WHITE;
    visuals.widgets.inactive.bg_stroke.color = RULE;
    visuals.selection.bg_fill = ACCENT;
    ctx.set_visuals(visuals);
    ctx.style_mut(|style| {
        style.spacing.item_spacing = egui::vec2(10.0, 10.0);
        style.spacing.button_padding = egui::vec2(12.0, 6.0);
    });

    let mut db = fontdb::Database::new();
    db.load_system_fonts();
    let families = [
        fontdb::Family::Name("PingFang SC"),
        fontdb::Family::Name("Microsoft YaHei UI"),
        fontdb::Family::Name("Microsoft YaHei"),
        fontdb::Family::Name("Noto Sans CJK SC"),
        fontdb::Family::Name("Noto Sans SC"),
        fontdb::Family::Name("WenQuanYi Zen Hei"),
    ];
    if let Some(font) = db.query(&fontdb::Query {
        families: &families,
        ..Default::default()
    }) {
        if let Some(font) = db.with_face_data(font, |data, index| {
            let mut font = egui::FontData::from_owned(data.to_vec());
            font.index = index;
            font
        }) {
            let mut fonts = egui::FontDefinitions::default();
            fonts.font_data.insert("cjk".into(), Arc::new(font));
            for fonts in fonts.families.values_mut() {
                fonts.push("cjk".into());
            }
            ctx.set_fonts(fonts);
        }
    }
}

pub fn status_line(ui: &mut egui::Ui, text: &str) {
    Frame::new()
        .fill(INK)
        .inner_margin(egui::Margin::symmetric(10, 5))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(RichText::new(text).color(WHITE).strong());
        });
}
