use super::{apple, Palette};
use eframe::egui;
use std::sync::{atomic::Ordering, Arc};

/// Visual language. Independent of the system/light/dark appearance setting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum ThemeStyle {
    #[default]
    Endfield,
    Apple,
}

impl ThemeStyle {
    pub(super) fn palette(self, dark: bool) -> Palette {
        match (self, dark) {
            (Self::Endfield, false) => super::LIGHT,
            (Self::Endfield, true) => super::DARK,
            (Self::Apple, false) => apple::LIGHT,
            (Self::Apple, true) => apple::DARK,
        }
    }
}

/// The shipped client uses Material under the original style ID, including with legacy profiles.
pub fn theme_style() -> ThemeStyle {
    ThemeStyle::Endfield
}

/// Retain the embedding application's original egui styles across switches.
/// The same Context supplies both the root and remote-session viewports.
#[derive(Default)]
pub(in crate::gui) struct NativeStyles {
    material: bool,
    saved: Option<(egui::ThemePreference, [Arc<egui::Style>; 2])>,
}

impl NativeStyles {
    pub(in crate::gui) fn sync(&mut self, ctx: &egui::Context) {
        super::refresh_system_theme(ctx.system_theme());
        let dark = super::DARK_MODE.load(Ordering::Relaxed);
        let family = theme_style();
        if !self.material {
            for mode in [egui::Theme::Light, egui::Theme::Dark] {
                ctx.style_mut_of(mode, |style| material(style, mode == egui::Theme::Dark));
            }
            self.material = true;
        }
        self.apply(ctx, family, dark);
        let mode = if dark {
            egui::Theme::Dark
        } else {
            egui::Theme::Light
        };
        if ctx.theme() != mode {
            ctx.set_theme(mode);
        }
        if super::reduced_motion() && ctx.style().animation_time != 0.0 {
            ctx.style_mut(|style| style.animation_time = 0.0);
        }
    }

    fn apply(&mut self, ctx: &egui::Context, family: ThemeStyle, dark: bool) {
        use egui::Theme::{Dark, Light};
        if family == ThemeStyle::Apple {
            if self.saved.is_none() {
                let originals = [ctx.style_of(Light), ctx.style_of(Dark)];
                self.saved = Some((ctx.options(|o| o.theme_preference), originals));
                for mode in [Light, Dark] {
                    ctx.style_mut_of(mode, |style| {
                        apple::configure(style, mode == Dark, apple::reduced_motion())
                    });
                }
            }
            let mode = if dark { Dark } else { Light };
            if ctx.theme() != mode {
                ctx.set_theme(mode);
            }
        } else if let Some((preference, [light, dark])) = self.saved.take() {
            ctx.set_style_of(Light, light);
            ctx.set_style_of(Dark, dark);
            ctx.set_theme(preference);
        }
    }
}

fn material(style: &mut egui::Style, dark: bool) {
    use super::color;
    use egui::{Stroke, TextStyle};
    let p = ThemeStyle::Endfield.palette(dark);
    style.animation_time = if super::reduced_motion() { 0.0 } else { 0.105 };
    for (kind, size) in [
        (TextStyle::Body, 15.0),
        (TextStyle::Button, 15.0),
        (TextStyle::Small, 14.0),
        (TextStyle::Heading, 22.0),
    ] {
        if let Some(font) = style.text_styles.get_mut(&kind) {
            font.size = size;
        }
    }
    let v = &mut style.visuals;
    v.panel_fill = color(p.paper);
    v.window_fill = color(p.panel);
    v.faint_bg_color = color(p.chip);
    v.extreme_bg_color = color(p.paper);
    v.hyperlink_color = color(p.trace);
    v.window_corner_radius = 20.into();
    v.menu_corner_radius = 14.into();
    v.window_stroke = Stroke::new(1.0_f32, color(p.rule));
    v.selection.bg_fill = color(p.bar_chip);
    v.selection.stroke = Stroke::new(1.5_f32, color(p.ink));
    v.text_cursor.stroke = Stroke::new(2.0_f32, color(p.trace));
    v.window_shadow = egui::epaint::Shadow {
        offset: [0, 5],
        blur: 18,
        spread: 0,
        color: egui::Color32::from_black_alpha(if dark { 88 } else { 30 }),
    };
    v.popup_shadow = v.window_shadow;
    for (widget, fill, border) in [
        (&mut v.widgets.noninteractive, p.panel, p.rule),
        (&mut v.widgets.inactive, p.chip, p.rule),
        (&mut v.widgets.hovered, p.bar_chip, p.trace),
        (&mut v.widgets.active, p.bar_chip, p.trace),
        (&mut v.widgets.open, p.bar_chip, p.trace),
    ] {
        widget.bg_fill = color(fill);
        widget.weak_bg_fill = color(fill);
        widget.bg_stroke = Stroke::new(1.0_f32, color(border));
        widget.fg_stroke = Stroke::new(1.5_f32, color(p.ink));
        widget.corner_radius = 12.into();
        widget.expansion = 0.0;
    }
}

#[cfg(test)]
#[path = "selection_tests.rs"]
mod tests;
