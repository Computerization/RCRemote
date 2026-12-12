use super::{Home, TOUCH};
use eframe::egui::{self, vec2, Align, Color32, Frame, RichText, Stroke, Ui};

pub(super) fn group(ui: &mut Ui, title: &str, body: impl FnOnce(&mut Ui)) {
    ui.add_space(8.0);
    ui.label(RichText::new(title).size(16.0).strong());
    card(ui, body);
}

pub(super) fn card(ui: &mut Ui, body: impl FnOnce(&mut Ui)) {
    Frame::NONE
        .fill(ui.visuals().window_fill)
        .stroke(Stroke::new(1.0_f32, ui.visuals().widgets.noninteractive.bg_stroke.color.gamma_multiply(0.45)))
        .inner_margin(16)
        .corner_radius(16)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            body(ui);
        });
}

pub(super) fn notice(ui: &mut Ui, message: &str) {
    if message.is_empty() {
        return;
    }
    Frame::NONE
        .fill(ui.visuals().faint_bg_color)
        .inner_margin(8)
        .corner_radius(8)
        .show(ui, |ui| {
            ui.label(RichText::new(message).strong());
        });
}

pub(super) fn button(ui: &mut Ui, label: &str, enabled: bool, primary: bool) -> egui::Response {
    let mut text = RichText::new(label);
    let selection = ui.visuals().selection;
    if primary && enabled {
        text = text.color(selection.stroke.color).strong();
    }
    let mut button = egui::Button::new(text)
        .min_size(vec2(TOUCH, TOUCH))
        .corner_radius(12);
    if primary && enabled {
        button = button.fill(selection.bg_fill);
    }
    let r = ui.add_enabled(enabled, button);
    feedback(ui, &r);
    r
}

pub(super) fn feedback(ui: &Ui, r: &egui::Response) {
    if r.gained_focus() {
        let animation = if ui.style().animation_time == 0.0 {
            egui::style::ScrollAnimation::none()
        } else {
            ui.style().scroll_animation
        };
        r.scroll_to_me_animation(None, animation);
    }
    if r.has_focus() {
        ui.painter().rect_stroke(
            r.rect,
            10,
            Stroke::new(2.0_f32, ui.visuals().hyperlink_color),
            egui::StrokeKind::Inside,
        );
    }
    if r.enabled() {
        let duration = ui.style().animation_time.min(0.12);
        let down = ui.ctx().animate_bool_with_time(r.id.with("down"), r.is_pointer_button_down_on(), duration * 0.6);
        let hover = ui.ctx().animate_bool_with_time(r.id.with("hover"), r.hovered(), duration);
        if hover + down > 0.0 {
            ui.painter().rect_filled(r.rect, 12, Color32::from_black_alpha((9.0 * hover + 26.0 * down) as u8));
            ui.painter().rect_stroke(r.rect.shrink(down), 12, Stroke::new(1.0_f32, ui.visuals().hyperlink_color.gamma_multiply(hover * 0.6)), egui::StrokeKind::Inside);
        }
    }
}

// A native selectable hit region with a separate, inert line drawing. The label
// is also the accessible name; the check state survives in monochrome.
pub(super) fn destination(
    ui: &mut Ui,
    home: Home,
    selected: bool,
    width: f32,
    compact: bool,
) -> bool {
    let height = if compact { 56.0 } else { 48.0 };
    let (rect, r) = ui.allocate_exact_size(vec2(width, height), egui::Sense::click());
    r.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::SelectableLabel,
            ui.is_enabled(),
            selected,
            home.title(),
        )
    });
    let colors = ui.visuals();
    let accent = colors.hyperlink_color;
    let time = ui.style().animation_time;
    let level = if time > 0.0 {
        ui.ctx()
            .animate_bool_with_time(r.id.with("selection"), selected, time)
    } else {
        f32::from(selected)
    };
    if r.hovered() || level > 0.0 {
        let base = colors.window_fill;
        ui.painter().rect_filled(
            rect,
            10,
            base.lerp_to_gamma(accent, 0.08 * f32::from(r.hovered()) + 0.18 * level),
        );
    }
    let mut font = egui::TextStyle::Button.resolve(ui.style());
    let (center, label, align) = if compact {
        font.size = 14.0;
        (
            rect.center() - vec2(0.0, 10.0),
            rect.center() + vec2(0.0, 12.0),
            egui::Align2::CENTER_CENTER,
        )
    } else {
        (
            rect.left_center() + vec2(24.0, 0.0),
            rect.left_center() + vec2(48.0, 0.0),
            egui::Align2::LEFT_CENTER,
        )
    };
    icon(
        ui,
        center,
        home,
        if !compact || selected {
            accent
        } else {
            colors.text_color()
        },
    );
    ui.painter()
        .text(label, align, home.title(), font, colors.text_color());
    if selected {
        ui.painter().rect_filled(
            if compact {
                egui::Rect::from_center_size(rect.center_top() + vec2(0.0, 1.5), vec2(16.0, 3.0))
            } else {
                egui::Rect::from_center_size(rect.left_center() + vec2(2.0, 0.0), vec2(3.0, 16.0))
            },
            2,
            accent,
        );
    }
    feedback(ui, &r);
    r.clicked()
}

pub(super) fn icon(ui: &Ui, center: egui::Pos2, home: Home, ink: Color32) {
    let p = ui.painter();
    let s = Stroke::new(1.8_f32, ink);
    let line = |a, b| p.line_segment([center + a, center + b], s);
    let outline = |x, y, w, h| {
        p.rect_stroke(
            egui::Rect::from_min_size(center + vec2(x, y), vec2(w, h)),
            2,
            s,
            egui::StrokeKind::Inside,
        )
    };
    match home {
        Home::Devices => {
            outline(-10.0, -8.0, 17.0, 13.0);
            p.rect_filled(
                egui::Rect::from_min_size(center + vec2(2.0, -2.0), vec2(8.0, 12.0)),
                2,
                ui.visuals().window_fill,
            );
            outline(2.0, -2.0, 8.0, 12.0);
            line(vec2(-8.0, 8.0), vec2(-2.0, 8.0));
        }
        Home::Connect => {
            line(vec2(-9.0, -4.0), vec2(9.0, -4.0));
            line(vec2(4.0, -9.0), vec2(9.0, -4.0));
            line(vec2(9.0, 4.0), vec2(-9.0, 4.0));
            line(vec2(-4.0, 9.0), vec2(-9.0, 4.0));
        }
        Home::Local => {
            outline(-10.0, -9.0, 20.0, 15.0);
            line(vec2(0.0, 5.0), vec2(0.0, 9.0));
            line(vec2(-5.0, 9.0), vec2(5.0, 9.0));
        }
    }
}

pub(super) fn scroll(ui: &mut Ui, id: impl std::hash::Hash, body: impl FnOnce(&mut Ui)) {
    egui::ScrollArea::vertical()
        .id_salt(id)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let width = ui.available_width().min(752.0);
            ui.vertical_centered(|ui| {
                ui.allocate_ui_with_layout(
                    vec2(width, 0.0),
                    egui::Layout::top_down(Align::LEFT),
                    |ui| {
                        ui.set_width(width);
                        body(ui);
                        ui.add_space(16.0);
                    },
                );
            });
        });
}
