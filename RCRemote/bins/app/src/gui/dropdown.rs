use super::{layout::TOUCH, theme};
use eframe::egui::{self, pos2, vec2, Color32, Painter, Pos2, Rect, Stroke, StrokeKind, Ui};

const PADDING: f32 = 12.0;
const ICON_SIZE: f32 = 16.0;
const ICON_GAP: f32 = 10.0;
const MENU_MARGIN: i8 = 6;

#[derive(Clone, Copy)]
pub(crate) enum Icon {
    Info,
    Update,
    Delete,
    Folder,
    Check,
    Settings,
    Monitor,
    Copy,
    Network,
    People,
    SignOut,
    Clock,
    Chevron,
}

pub(super) fn tonal_surface(palette: theme::Palette) -> Color32 {
    theme::color(palette.panel).lerp_to_gamma(theme::color(palette.accent), 0.13)
}

/// Apply to a popup's parent for its frame and to its contents for row spacing.
pub(crate) fn style(ui: &mut Ui) {
    let pal = theme::palette();
    let apple = theme::theme_style() == theme::ThemeStyle::Apple;
    let spacing = ui.spacing_mut();
    spacing.menu_margin = egui::Margin::same(MENU_MARGIN);
    spacing.item_spacing.y = 4.0;
    spacing.interact_size.y = spacing.interact_size.y.max(TOUCH as f32);
    let visuals = ui.visuals_mut();
    visuals.override_text_color = Some(theme::color(pal.ink));
    visuals.window_fill = theme::color(pal.panel);
    visuals.window_stroke = Stroke::new(1.0_f32, theme::color(pal.rule));
    visuals.menu_corner_radius = 16.into();
    if !apple {
        visuals.popup_shadow = egui::epaint::Shadow::NONE;
    }
}

pub(crate) fn item(
    ui: &mut Ui,
    icon: Icon,
    label: &str,
    enabled: bool,
    danger: bool,
) -> egui::Response {
    let enabled = enabled && ui.is_enabled();
    let size = vec2(ui.available_width(), row_height(ui));
    let sense = egui::Sense::click();
    let (rect, response) = if enabled {
        ui.allocate_exact_size(size, sense)
    } else {
        ui.add_enabled_ui(false, |ui| ui.allocate_exact_size(size, sense))
            .inner
    };
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
    paint_row(ui, rect, response, icon, label, RowStyle::Action { danger })
}

pub(super) fn option(ui: &mut Ui, icon: Icon, label: &str, selected: bool) -> egui::Response {
    let enabled = ui.is_enabled();
    let (rect, response) = ui.allocate_exact_size(
        vec2(ui.available_width(), row_height(ui)),
        egui::Sense::click(),
    );
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, enabled, selected, label)
    });
    let icon = if selected { Icon::Check } else { icon };
    paint_row(
        ui,
        rect,
        response,
        icon,
        label,
        RowStyle::Option { selected },
    )
}

pub(super) fn trigger(ui: &mut Ui, icon: Icon, label: &str, open: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(
        vec2(ui.available_width(), row_height(ui)),
        egui::Sense::click(),
    );
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, response.enabled(), label)
    });
    paint_row(ui, rect, response, icon, label, RowStyle::Trigger { open })
}

pub(super) fn popup<R>(
    ui: &mut Ui,
    id: egui::Id,
    anchor: &egui::Response,
    above_or_below: egui::AboveOrBelow,
    contents: impl FnOnce(&mut Ui) -> R,
) -> Option<R> {
    if !ui.memory(|mem| mem.is_popup_open(id)) {
        return None;
    }
    let original = ui.style().clone();
    style(ui);
    let margin = egui::Frame::popup(ui.style()).total_margin().sum().x;
    let width = (anchor.rect.width() - margin).max(0.0);
    let result = egui::popup_above_or_below_widget(
        ui,
        id,
        anchor,
        above_or_below,
        egui::PopupCloseBehavior::CloseOnClickOutside,
        |ui| {
            style(ui);
            ui.set_width(width);
            contents(ui)
        },
    );
    ui.set_style(original);
    result
}

pub(super) fn combo<R>(
    ui: &mut Ui,
    id: &str,
    icon: Icon,
    label: &str,
    contents: impl FnOnce(&mut Ui) -> Option<R>,
) -> Option<R> {
    let id = ui.make_persistent_id(id);
    let popup_id = id.with("dropdown");
    let width = 216.0_f32.min(ui.max_rect().width());
    let (_, rect) = ui.allocate_space(vec2(width, row_height(ui)));
    let response = ui.interact(rect, id, egui::Sense::click());
    let enabled = ui.is_enabled();
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::ComboBox, enabled, label));
    if response.clicked() {
        response.request_focus();
        ui.memory_mut(|mem| mem.toggle_popup(popup_id));
    }
    let open = ui.memory(|mem| mem.is_popup_open(popup_id));
    let response = paint_row(ui, rect, response, icon, label, RowStyle::Trigger { open });
    if !open {
        return None;
    }
    if !enabled || ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        ui.memory_mut(|mem| mem.close_popup());
        if enabled {
            response.request_focus();
        }
        return None;
    }

    let screen = ui.ctx().screen_rect();
    let below = screen.bottom() - rect.bottom();
    let above = rect.top() - screen.top();
    let height = ui.spacing().combo_height.max(240.0);
    let side = if below < height && above > below {
        egui::AboveOrBelow::Above
    } else {
        egui::AboveOrBelow::Below
    };
    let frame_height = f32::from(MENU_MARGIN) * 2.0 + 2.0;
    let selection = popup(ui, popup_id, &response, side, |ui| {
        egui::ScrollArea::vertical()
            .max_height(height.min((above.max(below) - frame_height).max(0.0)))
            .show(ui, contents)
            .inner
    })
    .flatten();
    if selection.is_some() {
        ui.memory_mut(|mem| mem.close_popup());
        response.request_focus();
    }
    selection
}

fn row_height(ui: &Ui) -> f32 {
    ui.spacing().interact_size.y.max(TOUCH as f32)
}

enum RowStyle {
    Action { danger: bool },
    Option { selected: bool },
    Trigger { open: bool },
}

fn paint_row(
    ui: &Ui,
    rect: Rect,
    response: egui::Response,
    icon: Icon,
    label: &str,
    style: RowStyle,
) -> egui::Response {
    let pal = theme::palette();
    let enabled = response.enabled();
    let focused = enabled && response.has_focus();
    let selected = matches!(style, RowStyle::Option { selected: true });
    let trigger = matches!(style, RowStyle::Trigger { .. });
    let open = matches!(style, RowStyle::Trigger { open: true });
    let panel = theme::color(pal.panel);
    let ink = theme::color(pal.ink);
    let fill = if selected || open {
        tonal_surface(pal)
    } else if matches!(style, RowStyle::Action { .. }) {
        panel.lerp_to_gamma(theme::color(pal.chip), 0.28)
    } else {
        panel
    };
    let fill = if enabled && response.is_pointer_button_down_on() {
        fill.lerp_to_gamma(ink, 0.12)
    } else if enabled && response.hovered() {
        fill.lerp_to_gamma(ink, 0.07)
    } else {
        fill
    };
    let foreground = if !enabled {
        theme::color(pal.ink2)
    } else if matches!(style, RowStyle::Action { danger: true }) {
        ui.visuals().error_fg_color.lerp_to_gamma(ink, 0.38)
    } else {
        ink
    };
    let outline = if focused {
        Stroke::new(2.0_f32, theme::color(pal.accent))
    } else if trigger {
        Stroke::new(1.0_f32, theme::color(pal.rule))
    } else {
        Stroke::NONE
    };
    let painter = ui.painter().with_clip_rect(rect);
    painter.rect(rect, 12, fill, outline, StrokeKind::Inside);
    paint_icon(
        &painter,
        icon,
        pos2(rect.left() + PADDING + ICON_SIZE / 2.0, rect.center().y),
        foreground,
    );
    let mut text_right = rect.right() - PADDING;
    if trigger {
        paint_icon(
            &painter,
            Icon::Chevron,
            pos2(text_right - ICON_SIZE / 2.0, rect.center().y),
            foreground,
        );
        text_right -= ICON_SIZE + ICON_GAP;
    }
    let text_left = rect.left() + PADDING + ICON_SIZE + ICON_GAP;
    let mut font = egui::TextStyle::Body.resolve(ui.style());
    font.size = font.size.max(15.0);
    let mut job = egui::text::LayoutJob::simple_singleline(label.into(), font, foreground);
    job.wrap = egui::text::TextWrapping::truncate_at_width((text_right - text_left).max(0.0));
    let galley = painter.layout_job(job);
    let elided = galley.elided;
    painter.galley(
        pos2(text_left, rect.center().y - galley.size().y / 2.0),
        galley,
        foreground,
    );
    if elided && enabled {
        response.on_hover_text(label)
    } else {
        response
    }
}

pub(super) fn paint_icon(painter: &Painter, icon: Icon, center: Pos2, color: Color32) {
    let stroke = Stroke::new(1.4_f32, color);
    let p = |x, y| center + vec2(x, y);
    let line = |points: &[(f32, f32)]| {
        painter.add(egui::Shape::line(
            points.iter().map(|&(x, y)| p(x, y)).collect(),
            stroke,
        ));
    };
    let rect = |left, top, right, bottom| {
        painter.rect_stroke(
            Rect::from_min_max(p(left, top), p(right, bottom)),
            1,
            stroke,
            StrokeKind::Middle,
        );
    };
    match icon {
        Icon::Info => {
            painter.circle_stroke(center, 7.0, stroke);
            painter.circle_filled(p(0.0, -3.0), 0.8, color);
            line(&[(0.0, -0.5), (0.0, 3.5)]);
        }
        Icon::Update => {
            line(&[(-6.0, 0.0), (-6.0, 6.0), (6.0, 6.0), (6.0, 0.0)]);
            line(&[(0.0, -7.0), (0.0, 2.0)]);
            line(&[(-3.0, -1.0), (0.0, 2.0), (3.0, -1.0)]);
        }
        Icon::Delete => {
            line(&[(-7.0, -4.0), (7.0, -4.0)]);
            line(&[(-3.0, -4.0), (-3.0, -7.0), (3.0, -7.0), (3.0, -4.0)]);
            line(&[(-5.0, -3.0), (-4.0, 7.0), (4.0, 7.0), (5.0, -3.0)]);
        }
        Icon::Folder => line(&[
            (-7.0, 6.0),
            (-7.0, -6.0),
            (-2.0, -6.0),
            (0.0, -4.0),
            (7.0, -4.0),
            (7.0, 6.0),
            (-7.0, 6.0),
        ]),
        Icon::Check => line(&[(-5.5, 0.0), (-1.5, 4.0), (6.0, -4.0)]),
        Icon::Settings => {
            for (x, knob) in [(-5.0, -2.0), (0.0, 2.0), (5.0, -2.0)] {
                line(&[(x, -7.0), (x, knob - 1.5)]);
                line(&[(x, knob + 1.5), (x, 7.0)]);
                line(&[(x - 1.5, knob), (x + 1.5, knob)]);
            }
        }
        Icon::Monitor => {
            rect(-7.0, -6.0, 7.0, 3.0);
            line(&[(0.0, 3.0), (0.0, 6.0)]);
            line(&[(-4.0, 6.0), (4.0, 6.0)]);
        }
        Icon::Copy => {
            rect(-2.0, -2.0, 6.0, 7.0);
            line(&[(-5.0, 3.0), (-5.0, -6.0), (2.0, -6.0), (2.0, -4.0)]);
        }
        Icon::Network => {
            rect(-2.5, -7.0, 2.5, -2.0);
            line(&[(0.0, -2.0), (0.0, 1.0)]);
            line(&[(-5.0, 4.0), (-5.0, 1.0), (5.0, 1.0), (5.0, 4.0)]);
            rect(-7.0, 4.0, -3.0, 7.0);
            rect(3.0, 4.0, 7.0, 7.0);
        }
        Icon::People => {
            painter.circle_stroke(p(-2.0, -3.5), 2.5, stroke);
            line(&[
                (-7.0, 6.0),
                (-7.0, 3.0),
                (-5.0, 1.0),
                (1.0, 1.0),
                (3.0, 3.0),
                (3.0, 6.0),
            ]);
            line(&[(3.0, -6.0), (5.0, -5.0), (5.0, -2.0), (3.0, -1.0)]);
            line(&[(5.0, 1.0), (7.0, 3.0), (7.0, 6.0)]);
        }
        Icon::SignOut => {
            line(&[(0.0, -7.0), (-6.0, -7.0), (-6.0, 7.0), (0.0, 7.0)]);
            line(&[(-2.0, 0.0), (7.0, 0.0)]);
            line(&[(3.0, -4.0), (7.0, 0.0), (3.0, 4.0)]);
        }
        Icon::Clock => {
            painter.circle_stroke(center, 7.0, stroke);
            line(&[(0.0, -4.0), (0.0, 0.0), (3.0, 2.0)]);
        }
        Icon::Chevron => line(&[(-4.0, -2.0), (0.0, 2.0), (4.0, -2.0)]),
    }
}
