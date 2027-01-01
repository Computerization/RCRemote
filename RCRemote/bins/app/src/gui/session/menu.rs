use super::{hint, theme, using_menu_keyboard};
use eframe::egui::{self, Color32, Painter, Pos2, Rect, Sense, Stroke, StrokeKind, Ui, Vec2};

pub(super) const ELEVATION: egui::epaint::Shadow = egui::epaint::Shadow {
    offset: [0, 4],
    blur: 16,
    spread: 0,
    color: Color32::from_black_alpha(96),
};

pub(super) fn panel_frame(palette: theme::Palette) -> egui::Frame {
    egui::Frame::NONE
        .fill(theme::color(palette.panel))
        .stroke(Stroke::new(1.0_f32, theme::color(palette.rule)))
        .corner_radius(20)
        .shadow(ELEVATION)
}

pub(super) fn selected_surface(palette: theme::Palette) -> Color32 {
    theme::color(palette.panel).lerp_to_gamma(theme::color(palette.accent), 0.13)
}

pub(super) fn secondary_ink(palette: theme::Palette) -> Color32 {
    theme::color(palette.ink2).lerp_to_gamma(theme::color(palette.ink), 0.30)
}

#[derive(Clone, Copy)]
pub(super) enum Icon {
    Option,
    Display,
    Window,
    FrameRate,
    Quality,
    Video,
    Bitrate,
    Input,
    Route,
    Files,
    Back,
    Fullscreen,
    Close,
    Refresh,
    Minimize,
}

impl Icon {
    pub(super) fn paint(self, painter: &Painter, center: Pos2, ink: Color32, scale: f32) {
        let stroke = Stroke::new(1.4 * scale, ink);
        let point = |(x, y)| center + egui::vec2(x, y) * scale;
        let line = |points: &[(f32, f32)]| {
            painter.add(egui::Shape::line(
                points.iter().copied().map(point).collect(),
                stroke,
            ));
        };
        let outline = |min, max| {
            painter.rect_stroke(
                Rect::from_min_max(point(min), point(max)),
                2,
                stroke,
                StrokeKind::Inside,
            );
        };
        match self {
            Self::Option => {
                line(&[(-5.0, -3.0), (5.0, -3.0)]);
                line(&[(-5.0, 0.0), (5.0, 0.0)]);
                line(&[(-5.0, 3.0), (2.0, 3.0)]);
            }
            Self::Display => {
                outline((-7.0, -6.0), (7.0, 3.0));
                line(&[(0.0, 3.0), (0.0, 6.0)]);
                line(&[(-3.0, 6.0), (3.0, 6.0)]);
            }
            Self::Window => {
                outline((-7.0, -6.0), (7.0, 6.0));
                line(&[(-6.0, -2.0), (6.0, -2.0)]);
            }
            Self::FrameRate => {
                painter.circle_stroke(center, 6.0 * scale, stroke);
                line(&[(0.0, -3.5), (0.0, 0.0), (3.0, 1.5)]);
            }
            Self::Quality => {
                for (y, x) in [(-4.0, -2.0), (0.0, 3.0), (4.0, 0.0)] {
                    line(&[(-6.0, y), (6.0, y)]);
                    line(&[(x, y - 1.5), (x, y + 1.5)]);
                }
            }
            Self::Video => {
                outline((-7.0, -5.5), (7.0, 5.5));
                line(&[(-1.5, -2.5), (2.5, 0.0), (-1.5, 2.5), (-1.5, -2.5)]);
            }
            Self::Bitrate => {
                for (x, y) in [(-4.0, 1.0), (0.0, -2.0), (4.0, -5.0)] {
                    line(&[(x, 5.0), (x, y)]);
                }
            }
            Self::Input => {
                painter.rect_stroke(
                    Rect::from_center_size(center, egui::vec2(9.0, 13.0) * scale),
                    4,
                    stroke,
                    StrokeKind::Inside,
                );
                line(&[(0.0, -4.0), (0.0, -1.0)]);
            }
            Self::Route => {
                painter.circle_stroke(point((-4.0, 3.0)), 2.0 * scale, stroke);
                painter.circle_stroke(point((4.0, -3.0)), 2.0 * scale, stroke);
                line(&[(-2.5, 1.5), (2.5, -1.5)]);
            }
            Self::Files => {
                line(&[
                    (-6.0, 5.0),
                    (-6.0, -5.0),
                    (-1.0, -5.0),
                    (1.0, -3.0),
                    (6.0, -3.0),
                    (6.0, 5.0),
                    (-6.0, 5.0),
                ]);
            }
            Self::Back => {
                line(&[(-1.0, -4.0), (-5.0, 0.0), (-1.0, 4.0)]);
                line(&[(-5.0, 0.0), (5.0, 0.0)]);
            }
            Self::Fullscreen => {
                for (x, y) in [(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
                    line(&[(2.0 * x, 5.0 * y), (5.0 * x, 5.0 * y), (5.0 * x, 2.0 * y)]);
                }
            }
            Self::Close => {
                line(&[(-4.0, -4.0), (4.0, 4.0)]);
                line(&[(-4.0, 4.0), (4.0, -4.0)]);
            }
            Self::Refresh => {
                line(&[
                    (5.0, 2.0),
                    (2.5, 5.0),
                    (-2.5, 5.0),
                    (-5.0, 2.0),
                    (-5.0, -2.0),
                    (-2.5, -5.0),
                    (2.5, -5.0),
                    (5.0, -2.0),
                ]);
                line(&[(1.5, -2.0), (5.0, -2.0), (5.0, -5.5)]);
            }
            Self::Minimize => line(&[(-5.0, 4.0), (5.0, 4.0)]),
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(super) enum RowStyle {
    #[default]
    Item,
    Navigation,
    Switch,
    Tonal,
    Outlined,
    Filled,
}

pub(super) struct MenuRow<'a> {
    pub(super) icon: Icon,
    pub(super) detail: &'a str,
    pub(super) width: f32,
    pub(super) height: f32,
    pub(super) label_rows: usize,
    pub(super) submenu: bool,
    pub(super) style: RowStyle,
}

impl Default for MenuRow<'_> {
    fn default() -> Self {
        Self {
            icon: Icon::Option,
            detail: "",
            width: f32::INFINITY,
            height: 44.0,
            label_rows: 1,
            submenu: false,
            style: RowStyle::Item,
        }
    }
}

impl MenuRow<'_> {
    pub(super) fn show(
        self,
        ui: &mut Ui,
        label: &str,
        help: &str,
        selected: bool,
        enabled: bool,
    ) -> egui::Response {
        let width = self.width.min(ui.available_width()).max(1.0);
        let response = ui.add_enabled(enabled, |ui: &mut Ui| {
            let (rect, response) =
                ui.allocate_exact_size(egui::vec2(width, self.height), Sense::click());
            response.widget_info(|| {
                if matches!(self.style, RowStyle::Switch) {
                    egui::WidgetInfo::selected(egui::WidgetType::Checkbox, response.enabled(), selected, label)
                } else if selected || matches!(self.style, RowStyle::Navigation) {
                    egui::WidgetInfo::selected(
                        egui::WidgetType::Button,
                        response.enabled(),
                        selected,
                        label,
                    )
                } else {
                    egui::WidgetInfo::labeled(egui::WidgetType::Button, response.enabled(), label)
                }
            });
            if !help.is_empty() {
                ui.ctx()
                    .accesskit_node_builder(response.id, |node| node.set_description(help));
            }
            let keyboard = using_menu_keyboard(ui.ctx());
            if response.clicked() && !keyboard {
                response.request_focus();
            }
            let focused = response.enabled() && keyboard && response.has_focus();
            if focused && response.gained_focus() {
                response.scroll_to_me(None);
            }
            if ui.is_rect_visible(rect) {
                let palette = theme::palette();
                let panel = theme::color(palette.panel);
                let accent = theme::color(palette.accent);
                let enabled = response.enabled();
                let filled = enabled && matches!(self.style, RowStyle::Filled);
                let ink = theme::color(if filled {
                    palette.on_accent
                } else {
                    palette.ink
                });
                let secondary = if filled { ink } else { secondary_ink(palette) };
                let pressed = enabled && response.is_pointer_button_down_on();
                let hovered = enabled && !keyboard && response.hovered();
                let toggle = matches!(self.style, RowStyle::Switch);
                let base = if toggle {
                    theme::color(palette.paper)
                } else if filled {
                    accent
                } else if enabled && (selected || matches!(self.style, RowStyle::Tonal)) {
                    selected_surface(palette)
                } else if matches!(self.style, RowStyle::Navigation) {
                    theme::color(palette.paper)
                } else {
                    panel
                };
                let fill = if pressed {
                    base.lerp_to_gamma(ink, 0.10)
                } else if hovered {
                    base.lerp_to_gamma(ink, 0.07)
                } else {
                    base
                };
                let border = if filled && (focused || pressed) {
                    Stroke::new(2.0_f32, ink)
                } else if focused || pressed {
                    Stroke::new(2.0_f32, theme::color(palette.trace))
                } else if matches!(self.style, RowStyle::Outlined) {
                    Stroke::new(1.0_f32, theme::color(palette.rule))
                } else {
                    Stroke::NONE
                };
                let radius = match self.style {
                    RowStyle::Item | RowStyle::Switch => 10,
                    RowStyle::Navigation => 20,
                    RowStyle::Tonal | RowStyle::Outlined | RowStyle::Filled => {
                        (rect.height() / 2.0).round() as u8
                    }
                };
                let painter = ui.painter().with_clip_rect(rect);
                painter.rect(rect, radius, fill, border, StrokeKind::Inside);
                if toggle {
                    let track = Rect::from_center_size(
                        egui::pos2(rect.right() - 29.0, rect.center().y), egui::vec2(36.0, 20.0),
                    );
                    let on = selected;
                    let color = if on { accent } else { theme::color(palette.rule) };
                    painter.rect_filled(track, 10, color);
                    let thumb = if on { theme::color(palette.on_accent) } else { secondary };
                    painter.circle_filled(track.center() + egui::vec2(if on { 8.0 } else { -8.0 }, 0.0), 7.0, thumb);
                } else if selected && matches!(self.style, RowStyle::Navigation) {
                    let indicator = Rect::from_center_size(
                        egui::pos2(rect.left() + 4.0, rect.center().y),
                        egui::vec2(2.0, 14.0),
                    );
                    painter.rect_filled(indicator, 1, if enabled { accent } else { secondary });
                }
                let icon = egui::pos2(rect.left() + 15.0, rect.center().y);
                if !toggle && !matches!(self.icon, Icon::Option) {
                    self.icon.paint(&painter, icon, secondary, 1.0);
                } else if !toggle && selected {
                    painter.add(egui::Shape::line(vec![
                        icon + egui::vec2(-5.0, 0.0), icon + egui::vec2(-1.5, 3.5),
                        icon + egui::vec2(5.0, -4.0),
                    ], Stroke::new(1.8_f32, accent)));
                }
                if self.submenu {
                    let at = egui::pos2(rect.right() - 9.0, rect.center().y);
                    painter.add(egui::Shape::line(
                        vec![
                            at + egui::vec2(-2.0, -4.0),
                            at + egui::vec2(2.0, 0.0),
                            at + egui::vec2(-2.0, 4.0),
                        ],
                        Stroke::new(1.4_f32, secondary),
                    ));
                }
                let weight = if selected || matches!(self.style, RowStyle::Tonal | RowStyle::Filled)
                {
                    theme::Face::Bold
                } else {
                    theme::Face::Body
                };
                let right = rect.right() - if toggle { 55.0 } else if self.submenu { 16.0 } else { 7.0 };
                let left = rect.left() + if toggle { 12.0 } else { 28.0 };
                self.paint_text(
                    ui,
                    &painter,
                    label,
                    weight,
                    if enabled {
                        ink
                    } else {
                        theme::color(palette.ink2)
                    },
                    secondary,
                    egui::pos2(left, rect.center().y),
                    (right - left).max(0.0),
                );
            }
            response
        });
        if help.is_empty() {
            response
        } else {
            hint(response, help)
        }
    }

    fn paint_text(
        &self,
        ui: &Ui,
        painter: &Painter,
        label: &str,
        weight: theme::Face,
        ink: Color32,
        muted: Color32,
        anchor: Pos2,
        width: f32,
    ) {
        let layout = |text: &str, font, color, max_rows| {
            let mut job = egui::text::LayoutJob::simple(text.to_owned(), font, color, width);
            job.wrap.max_rows = max_rows;
            job.wrap.break_anywhere = max_rows == 1;
            job.break_on_newline = false;
            ui.fonts(|fonts| fonts.layout_job(job))
        };
        let label = layout(label, weight.id(14), ink, self.label_rows);
        let mut label_position = anchor - egui::vec2(0.0, label.size().y / 2.0);
        if !self.detail.is_empty() {
            let detail = layout(self.detail, theme::Face::Body.id(13), muted, 1);
            let detail_position = if !matches!(self.style, RowStyle::Switch) && !label.elided
                && !detail.elided
                && label.size().x + detail.size().x + 8.0 <= width
            {
                anchor + egui::vec2(width - detail.size().x, -detail.size().y / 2.0)
            } else {
                label_position.y -= (detail.size().y + 2.0) / 2.0;
                label_position + Vec2::new(0.0, label.size().y + 2.0)
            };
            painter.galley(detail_position, detail, muted);
        }
        painter.galley(label_position, label, ink);
    }
}
