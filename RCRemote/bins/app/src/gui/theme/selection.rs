use super::{apple, color, Face, Palette};
use crate::gui::layout::{scale, Layout};
use crate::tr;
use eframe::egui::{self, pos2, vec2, Rect, RichText};
use std::{
    io,
    path::Path,
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc, LazyLock,
    },
};

/// Visual language. Independent of the system/light/dark appearance setting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum ThemeStyle {
    #[default]
    Endfield,
    Apple,
}

const STYLE_FILE: &str = "interface-style";

impl ThemeStyle {
    fn load(root: &Path) -> Self {
        match std::fs::read(root.join(STYLE_FILE)).as_deref() {
            Ok(b"apple") => Self::Apple,
            _ => Self::Endfield,
        }
    }

    fn save(self, root: &Path) -> io::Result<()> {
        let name = match self {
            Self::Endfield => "endfield",
            Self::Apple => "apple",
        };
        std::fs::write(root.join(STYLE_FILE), name)
    }

    fn label(self) -> &'static str {
        match self {
            Self::Endfield => tr!("终末地", "Endfield"),
            Self::Apple => "Apple",
        }
    }

    pub(super) fn palette(self, dark: bool) -> Palette {
        match (self, dark) {
            (Self::Endfield, false) => super::LIGHT,
            (Self::Endfield, true) => super::DARK,
            (Self::Apple, false) => apple::LIGHT,
            (Self::Apple, true) => apple::DARK,
        }
    }
}

static SELECTED: LazyLock<AtomicU8> =
    LazyLock::new(|| AtomicU8::new(ThemeStyle::load(crate::paths::data_root()) as u8));

pub fn theme_style() -> ThemeStyle {
    if SELECTED.load(Ordering::Relaxed) == ThemeStyle::Apple as u8 {
        ThemeStyle::Apple
    } else {
        ThemeStyle::Endfield
    }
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

fn picker_rect(layout: &Layout, has_status: bool) -> Rect {
    let last = layout.settings_rows.last().expect("settings rows");
    let margin = scale(20, layout.dpi) as f32;
    let top = last.bottom as f32
        + 8.0
        + if has_status {
            scale(48, layout.dpi) as f32
        } else {
            0.0
        };
    let top = top.min(layout.window.bottom as f32 - apple::TOUCH);
    Rect::from_min_max(
        pos2(last.left as f32 + margin, top),
        pos2(last.right as f32 - margin, top + apple::TOUCH),
    )
}

pub(in crate::gui) fn style_picker(
    ui: &mut egui::Ui,
    layout: &Layout,
    has_status: bool,
) -> io::Result<()> {
    let rect = picker_rect(layout, has_status);
    let current = theme_style();
    if let Some(next) = choices(ui, rect, current) {
        next.save(crate::paths::data_root())?;
        SELECTED.store(next as u8, Ordering::Relaxed);
        ui.ctx().request_repaint();
    }
    Ok(())
}

fn choices(ui: &mut egui::Ui, rect: Rect, current: ThemeStyle) -> Option<ThemeStyle> {
    let p = current.palette(super::DARK_MODE.load(Ordering::Relaxed));
    if current == ThemeStyle::Apple {
        let vertical_padding = (ui.clip_rect().bottom() - rect.bottom()).clamp(0.0, 4.0);
        ui.painter().rect_filled(
            rect.expand2(vec2(8.0, vertical_padding)),
            16.0,
            color(p.panel),
        );
    }
    let mut next = None;
    ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
        const WIDTH: f32 = 88.0;
        let title = RichText::new(tr!("界面风格", "Interface Style"))
            .font(Face::Bold.id(17))
            .color(color(p.ink));
        let choices_left = rect.right() - 2.0 * WIDTH - 8.0;
        let title_rect = Rect::from_min_max(
            rect.min + vec2(8.0, 0.0),
            pos2(choices_left - 8.0, rect.bottom()),
        );
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(title_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
            |ui| ui.add(egui::Label::new(title).selectable(false)),
        );
        for (i, family) in [ThemeStyle::Endfield, ThemeStyle::Apple]
            .into_iter()
            .enumerate()
        {
            let slot = Rect::from_min_size(
                pos2(choices_left + i as f32 * (WIDTH + 8.0), rect.top()),
                vec2(WIDTH, apple::TOUCH),
            );
            let selected = current == family;
            let response = choice(ui, slot, family, current, p);
            if response.clicked() && !selected {
                next = Some(family);
            }
        }
    });
    next
}

fn choice(
    ui: &egui::Ui,
    target: Rect,
    option: ThemeStyle,
    current: ThemeStyle,
    p: Palette,
) -> egui::Response {
    let selected = option == current;
    let response = ui.interact(
        target,
        ui.id().with(("interface-style", option as u8)),
        egui::Sense::click(),
    );
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::RadioButton,
            ui.is_enabled(),
            selected,
            option.label(),
        )
    });
    let painter = ui.painter();
    let mut face = target;
    let apple = current == ThemeStyle::Apple;
    if apple && !apple::reduced_motion() {
        let down = ui.ctx().animate_bool_with_time_and_easing(
            response.id.with("press"),
            response.is_pointer_button_down_on(),
            0.1,
            egui::emath::easing::cubic_out,
        );
        face = Rect::from_center_size(target.center(), target.size() * (1.0 - 0.02 * down));
    }
    let fill = if selected { p.accent } else { p.chip };
    let ink = if selected { p.on_accent } else { p.ink };
    let radius = if apple { face.height() / 2.0 } else { 0.0 };
    painter.rect_filled(face, radius, color(fill));
    if response.has_focus() || response.hovered() {
        painter.rect_stroke(
            face.expand(2.0),
            radius,
            egui::Stroke::new(2.0_f32, color(p.trace)),
            egui::StrokeKind::Inside,
        );
    }
    let text = painter.layout_no_wrap(option.label().into(), Face::Body.id(16), color(ink));
    let mut start = face.center() - text.size() / 2.0;
    if selected {
        // Center the whole mark + 8-point gap + label for both scripts.
        start.x += 9.0;
        let mark = pos2(start.x - 13.0, face.center().y);
        painter.add(egui::Shape::line(
            vec![
                mark + vec2(-4.0, 0.0),
                mark + vec2(-1.0, 3.0),
                mark + vec2(5.0, -4.0),
            ],
            egui::Stroke::new(2.0_f32, color(ink)),
        ));
    }
    painter.galley(start, text, color(ink));
    response
}

#[cfg(test)]
#[path = "selection_tests.rs"]
mod tests;
