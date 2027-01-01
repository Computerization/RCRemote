use super::{theme, Home, TOUCH};
use eframe::egui::{self, vec2, Align, Color32, Frame, RichText, Stroke, Ui};

pub(super) fn style(ui: &mut Ui) {
    let p = theme::palette();
    let panel = theme::color(p.panel);
    let ink = theme::color(p.ink);
    let accent = theme::color(p.accent);
    let outline = theme::color(p.ink2);
    let v = ui.visuals_mut();
    v.override_text_color = Some(ink);
    v.hyperlink_color = accent;
    v.panel_fill = theme::color(p.paper);
    v.window_fill = panel;
    v.extreme_bg_color = panel;
    v.selection.bg_fill = selected_surface(p);
    v.selection.stroke = Stroke::new(2.0_f32, accent);
    v.text_cursor.stroke = Stroke::new(2.0_f32, ink);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, theme::color(p.rule));
    for (widget, border, tint) in [
        (&mut v.widgets.inactive, outline, 0.0),
        (&mut v.widgets.hovered, accent, 0.07),
        (&mut v.widgets.active, accent, 0.13),
        (&mut v.widgets.open, accent, 0.13),
    ] {
        widget.bg_fill = panel.lerp_to_gamma(accent, tint);
        widget.weak_bg_fill = widget.bg_fill;
        widget.bg_stroke = Stroke::new(1.0_f32, border);
        widget.fg_stroke = Stroke::new(1.5_f32, ink);
        widget.corner_radius = 12.into();
        widget.expansion = 0.0;
    }
}

fn selected_surface(p: theme::Palette) -> Color32 {
    theme::color(p.panel).lerp_to_gamma(theme::color(p.accent), 0.13)
}

pub(super) fn group(ui: &mut Ui, title: &str, body: impl FnOnce(&mut Ui)) {
    ui.add_space(4.0);
    card(ui, |ui| {
        ui.label(RichText::new(title).size(17.0).strong());
        body(ui);
    });
}

pub(super) fn card(ui: &mut Ui, body: impl FnOnce(&mut Ui)) {
    let p = theme::palette();
    Frame::NONE
        .fill(theme::color(p.panel))
        .stroke(Stroke::new(1.0_f32, theme::color(p.rule)))
        .inner_margin(egui::Margin::symmetric(18, 14))
        .corner_radius(16)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            body(ui);
        });
}

pub(super) fn notice(ui: &mut Ui, message: &str) {
    crate::gui::toast::notice(ui.ctx(), message);
}

pub(super) fn button(ui: &mut Ui, label: &str, enabled: bool, primary: bool) -> egui::Response {
    let p = theme::palette();
    let filled = primary && enabled && ui.is_enabled();
    let radius = if primary { 22 } else { 14 };
    let (fill, ink, outline) = if filled {
        (p.accent, p.on_accent, Stroke::NONE)
    } else {
        (p.panel, p.ink, Stroke::new(1.0_f32, theme::color(p.ink2)))
    };
    // Explicitly colored labels may override the UI's default text color.
    let mut text = RichText::new(label).color(theme::color(ink));
    if primary {
        text = text.strong();
    }
    let button = egui::Button::new(text)
        .min_size(vec2(TOUCH, TOUCH))
        .fill(theme::color(fill))
        .stroke(outline)
        .corner_radius(radius);
    let r = ui.add_enabled(enabled, button);
    if r.enabled() {
        let opacity = if r.is_pointer_button_down_on() {
            0.12
        } else if r.hovered() {
            0.07
        } else {
            0.0
        };
        if opacity > 0.0 {
            ui.painter()
                .rect_filled(r.rect, radius, theme::color(ink).gamma_multiply(opacity));
        }
    }
    focus(
        ui,
        &r,
        radius,
        theme::color(if filled { p.on_accent } else { p.accent }),
    );
    r
}

pub(super) fn text_field(
    ui: &mut Ui,
    label: &str,
    edit: egui::TextEdit<'_>,
    editable: bool,
) -> egui::Response {
    let caption = ui.label(RichText::new(label).strong());
    let width = ui.available_width();
    let r = ui
        .add_enabled(
            editable,
            edit.interactive(editable)
                .desired_width(width)
                .min_size(vec2(width, TOUCH))
                .margin(egui::Margin::symmetric(12, 0))
                .vertical_align(Align::Center),
        )
        .labelled_by(caption.id);
    if r.gained_focus() {
        scroll_to_focus(ui, &r);
    }
    r
}

pub(super) fn dialog<R>(
    ctx: &egui::Context,
    id: &'static str,
    content: impl FnOnce(&mut Ui) -> R,
) -> egui::ModalResponse<R> {
    let p = theme::palette();
    egui::Modal::new(id.into())
        .frame(
            Frame::NONE
                .fill(theme::color(p.panel))
                .stroke(Stroke::new(1.0_f32, theme::color(p.rule)))
                .inner_margin(20)
                .corner_radius(20),
        )
        .show(ctx, |ui| {
            style(ui);
            ui.spacing_mut().item_spacing = vec2(8.0, 10.0);
            ui.set_width((ctx.screen_rect().width() - 64.0).clamp(180.0, 400.0));
            content(ui)
        })
}

pub(super) fn feedback(ui: &Ui, r: &egui::Response) {
    focus(ui, r, 12, theme::color(theme::palette().accent));
}

fn scroll_to_focus(ui: &Ui, r: &egui::Response) {
    let animation = if ui.style().animation_time == 0.0 {
        egui::style::ScrollAnimation::none()
    } else {
        ui.style().scroll_animation
    };
    r.scroll_to_me_animation(None, animation);
}

fn focus(ui: &Ui, r: &egui::Response, radius: u8, color: Color32) {
    if r.gained_focus() {
        scroll_to_focus(ui, r);
    }
    if r.has_focus() {
        ui.painter().rect_stroke(
            r.rect.shrink(2.0),
            radius.saturating_sub(2),
            Stroke::new(2.0_f32, color),
            egui::StrokeKind::Inside,
        );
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
    let p = theme::palette();
    let accent = theme::color(p.accent);
    let pressed = r.is_pointer_button_down_on();
    let mut font = if selected {
        egui::TextStyle::Button
    } else {
        egui::TextStyle::Body
    }
    .resolve(ui.style());
    let (center, label, align) = if compact {
        font.size = 14.0;
        (
            rect.center() - vec2(0.0, 11.0),
            rect.center() + vec2(0.0, 14.0),
            egui::Align2::CENTER_CENTER,
        )
    } else {
        (
            rect.left_center() + vec2(24.0, 0.0),
            rect.left_center() + vec2(46.0, 0.0),
            egui::Align2::LEFT_CENTER,
        )
    };
    let surface = if compact {
        egui::Rect::from_center_size(center, vec2(56.0, 30.0))
    } else {
        rect
    };
    if selected || r.hovered() || pressed {
        let fill = if selected {
            selected_surface(p)
        } else {
            theme::color(p.panel).lerp_to_gamma(accent, if pressed { 0.10 } else { 0.06 })
        };
        ui.painter().rect_filled(surface, 16, fill);
    }
    if pressed {
        ui.painter().rect_stroke(
            surface,
            16,
            Stroke::new(1.0_f32, accent),
            egui::StrokeKind::Inside,
        );
    }
    icon(
        ui,
        center,
        home,
        if selected {
            accent
        } else {
            theme::color(p.ink)
        },
    );
    ui.painter()
        .text(label, align, home.title(), font, theme::color(p.ink));
    focus(ui, &r, 16, accent);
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
            outline(-10.0, -8.0, 12.0, 12.0);
            outline(5.0, -4.0, 7.0, 13.0);
            line(vec2(-7.0, 7.0), vec2(-1.0, 7.0));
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
