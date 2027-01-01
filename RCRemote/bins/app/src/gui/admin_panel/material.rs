use crate::gui::theme::{self, Palette};
use eframe::egui::{
    self, vec2, Color32, Context, FontId, Frame, Id, Label, Response, RichText, Stroke, StrokeKind,
    TextStyle, Ui,
};

#[derive(Clone, Copy)]
pub(in crate::gui) enum Action {
    Text,
    Primary,
    Danger,
}

fn selection(p: Palette) -> Color32 {
    theme::color(p.panel).lerp_to_gamma(theme::color(p.accent), 0.13)
}

pub(in crate::gui) fn configure(ui: &mut Ui) {
    let p = theme::palette();
    let (paper, panel, ink, outline, accent) = (
        theme::color(p.paper),
        theme::color(p.panel),
        theme::color(p.ink),
        theme::color(p.rule),
        theme::color(p.accent),
    );
    let style = ui.style_mut();
    style.override_font_id = None;
    style
        .text_styles
        .insert(TextStyle::Body, FontId::proportional(15.0));
    style
        .text_styles
        .insert(TextStyle::Button, FontId::proportional(15.0));
    style
        .text_styles
        .insert(TextStyle::Heading, FontId::proportional(24.0));
    style.spacing.item_spacing = vec2(8.0, 6.0);
    style.spacing.button_padding = vec2(14.0, 5.0);
    style.spacing.interact_size.y = 40.0;
    let v = &mut style.visuals;
    v.override_text_color = Some(ink);
    v.extreme_bg_color = paper;
    v.window_fill = panel;
    v.window_stroke = Stroke::new(1.0_f32, outline);
    v.menu_corner_radius = 12.into();
    v.selection.bg_fill = selection(p);
    v.selection.stroke = Stroke::new(1.5_f32, accent);
    for state in [
        &mut v.widgets.noninteractive,
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
    ] {
        state.corner_radius = 12.into();
        state.bg_stroke = Stroke::new(1.0_f32, outline);
        state.fg_stroke.color = ink;
        state.bg_fill = panel;
        state.weak_bg_fill = panel;
        state.expansion = 0.0;
    }
    v.widgets.hovered.weak_bg_fill = panel.lerp_to_gamma(ink, 0.08);
    v.widgets.active.weak_bg_fill = panel.lerp_to_gamma(ink, 0.14);
    v.widgets.active.bg_stroke = Stroke::new(1.5_f32, accent);
    v.widgets.open.weak_bg_fill = selection(p);
}

pub(in crate::gui) fn surface(margin: i8) -> Frame {
    let p = theme::palette();
    Frame::new()
        .fill(theme::color(p.panel))
        .stroke(Stroke::new(1.0_f32, theme::color(p.rule)))
        .corner_radius(16)
        .inner_margin(margin)
}

pub(in crate::gui) fn page(margin: egui::Margin) -> Frame {
    Frame::new()
        .fill(theme::color(theme::palette().paper))
        .inner_margin(margin)
}

pub(in crate::gui) fn heading(ui: &mut Ui, label: impl Into<String>, size: f32) -> Response {
    ui.add(Label::new(RichText::new(label).size(size).strong()).wrap())
}

pub(in crate::gui) fn supporting(ui: &mut Ui, label: impl Into<String>) -> Response {
    ui.add(Label::new(RichText::new(label).color(theme::color(theme::palette().ink2))).wrap())
}

fn error_colors() -> (Color32, Color32, Color32) {
    if theme::color(theme::palette().panel).r() < 128 {
        (
            Color32::from_rgb(242, 184, 181),
            Color32::from_rgb(96, 20, 16),
            Color32::from_rgb(242, 184, 181),
        )
    } else {
        (
            Color32::from_rgb(179, 38, 30),
            Color32::WHITE,
            Color32::from_rgb(140, 29, 24),
        )
    }
}

pub(in crate::gui) fn button(ui: &mut Ui, label: &str, action: Action, enabled: bool) -> Response {
    let p = theme::palette();
    let (fill, foreground) = match action {
        Action::Text => (None, theme::color(p.ink)),
        Action::Primary => (Some(theme::color(p.accent)), theme::color(p.on_accent)),
        Action::Danger => {
            let (fill, ink, _) = error_colors();
            (Some(fill), ink)
        }
    };
    let mut button = egui::Button::new(RichText::new(label).color(foreground))
        .corner_radius(20)
        .min_size(vec2(48.0, 40.0));
    if let Some(fill) = fill {
        button = button.fill(fill);
    }
    let response = ui.add_enabled(enabled, button);
    focus_ring(ui, &response, 20);
    response
}

pub(in crate::gui) fn secondary(ui: &mut Ui, label: &str) -> Response {
    button(ui, label, Action::Text, true)
}

pub(in crate::gui) fn selectable(ui: &mut Ui, label: &str, selected: bool, width: f32) -> Response {
    let widget = egui::SelectableLabel::new(selected, label);
    let response = if width > 0.0 {
        ui.add_sized([width, 40.0], widget)
    } else {
        ui.add(widget)
    };
    if selected && ui.is_rect_visible(response.rect) {
        let marker = egui::Rect::from_center_size(
            egui::pos2(response.rect.left() + 7.0, response.rect.center().y),
            vec2(2.0, 14.0),
        );
        ui.painter()
            .rect_filled(marker, 1, theme::color(theme::palette().accent));
    }
    focus_ring(ui, &response, 12);
    response
}

fn focus_ring(ui: &Ui, response: &Response, radius: u8) {
    if response.enabled() && response.has_focus() {
        ui.painter().rect_stroke(
            response.rect,
            radius,
            Stroke::new(2.0_f32, theme::color(theme::palette().accent)),
            StrokeKind::Outside,
        );
        if response.gained_focus() {
            response.scroll_to_me(None);
        }
    }
}

pub(in crate::gui) fn notice(ui: &mut Ui, label: &str, error: bool) {
    let p = theme::palette();
    let panel = theme::color(p.panel);
    let (fill, ink) = if error {
        let (error_fill, _, error_ink) = error_colors();
        (panel.lerp_to_gamma(error_fill, 0.10), error_ink)
    } else {
        (selection(p), theme::color(p.ink))
    };
    Frame::new()
        .fill(fill)
        .corner_radius(12)
        .inner_margin(12)
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.add(Label::new(RichText::new(label).color(ink)).wrap());
        });
}

pub(in crate::gui) fn modal(id: Id) -> egui::Modal {
    egui::Modal::new(id)
        .area(egui::Modal::default_area(id).fade_in(false))
        .frame(surface(16).corner_radius(20))
}

pub(in crate::gui) fn modal_width(ctx: &Context, max: f32) -> f32 {
    (ctx.screen_rect().width() - 56.0).clamp(100.0, max)
}

pub(in crate::gui) fn dialog_actions<R>(ui: &mut Ui, draw: impl FnOnce(&mut Ui) -> R) -> R {
    ui.with_layout(
        egui::Layout::right_to_left(egui::Align::Center).with_main_wrap(true),
        draw,
    )
    .inner
}

#[derive(Default)]
pub(in crate::gui) struct DialogFocus {
    opened: bool,
    previous: Option<Id>,
}

impl DialogFocus {
    pub(in crate::gui) fn open(&mut self, ctx: &Context) -> bool {
        if self.opened {
            return false;
        }
        self.opened = true;
        self.previous = ctx.memory(|memory| memory.focused());
        true
    }

    pub(in crate::gui) fn restore(&self, ctx: &Context) {
        if !self.opened {
            return;
        }
        ctx.memory_mut(|memory| {
            if let Some(id) = memory.focused() {
                memory.surrender_focus(id);
            }
            if let Some(id) = self.previous {
                memory.request_focus(id);
            }
        });
    }
}

pub(in crate::gui) fn detail(ui: &mut Ui, label: &str, value: &str) {
    let show_value = |ui: &mut Ui| {
        ui.add(Label::new(value).wrap().selectable(true));
    };
    if ui.available_width() < 300.0 {
        supporting(ui, label);
        show_value(ui);
    } else {
        let label_width = (ui.available_width() * 0.36).min(172.0);
        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(
                vec2(label_width, 0.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(label_width);
                    supporting(ui, label);
                },
            );
            show_value(ui);
        });
    }
}

pub(in crate::gui) fn monitor_icon(ui: &mut Ui) {
    let (_, rect) = ui.allocate_space(vec2(40.0, 40.0));
    let p = theme::palette();
    let stroke = Stroke::new(1.6_f32, theme::color(p.ink));
    let center = rect.center();
    ui.painter().rect_filled(rect, 12, selection(p));
    ui.painter().rect_stroke(
        egui::Rect::from_center_size(center - vec2(0.0, 2.0), vec2(21.0, 14.0)),
        2,
        stroke,
        StrokeKind::Inside,
    );
    ui.painter()
        .line_segment([center + vec2(0.0, 5.0), center + vec2(0.0, 9.0)], stroke);
    ui.painter()
        .line_segment([center + vec2(-5.0, 9.0), center + vec2(5.0, 9.0)], stroke);
}
