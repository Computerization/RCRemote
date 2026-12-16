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

/// The shipped client always uses Endfield, including with legacy profiles.
pub fn theme_style() -> ThemeStyle {
    ThemeStyle::Endfield
}

/// Retain the embedding application's original egui styles across switches.
/// The same Context supplies both the root and remote-session viewports.
#[derive(Default)]
pub(in crate::gui) struct NativeStyles {
    saved: Option<(egui::ThemePreference, [Arc<egui::Style>; 2])>,
}

impl NativeStyles {
    pub(in crate::gui) fn sync(&mut self, ctx: &egui::Context) {
        super::refresh_system_theme(ctx.system_theme());
        self.apply(ctx, theme_style(), super::DARK_MODE.load(Ordering::Relaxed));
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

#[cfg(test)]
#[path = "selection_tests.rs"]
mod tests;
