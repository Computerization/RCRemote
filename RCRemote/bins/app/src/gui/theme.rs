//! Palette, type and drawing primitives for the shared desktop interface.
//!
//! Endfield and Apple share layout, actions and an egui painter. Style
//! chooses the visual language; appearance chooses light or dark for either.

mod apple;
mod selection;
pub(super) use selection::NativeStyles;
pub use selection::{theme_style, ThemeStyle};

use crate::tr;
use eframe::egui::{self, Color32, FontFamily, FontId, Painter, Pos2, Rect, Shape, Stroke, Vec2};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;

const fn rgb(r: u32, g: u32, b: u32) -> u32 {
    r | (g << 8) | (b << 16)
}

pub const INK: u32 = rgb(0x10, 0x1B, 0x26);
pub const BAR_INK: u32 = rgb(0xF4, 0xF7, 0xF8);

// High-chroma fills always carry dark ink. The strip alone uses magenta.
pub(super) const MAGENTA: u32 = rgb(0xFF, 0x00, 0xF0);
pub(super) const MINT: u32 = rgb(0x00, 0xFF, 0xA2);
pub(super) const ICE: u32 = rgb(0x7D, 0xE6, 0xFF);
pub(super) const AMBER: u32 = rgb(0xFF, 0xB3, 0x1F);

/// The remote picture's letterbox. Near black in both themes so the picture
/// keeps its own black level.
pub const CANVAS: u32 = rgb(0x08, 0x09, 0x08);

pub(super) use apple::reduced_motion;
pub const STRIP_H: i32 = 3;

#[derive(Clone, Copy)]
pub struct Palette {
    /// Screen background.
    pub paper: u32,
    /// Inputs and raised sheets.
    pub panel: u32,
    /// Text and every line that matters.
    pub ink: u32,
    /// Secondary text and field labels.
    pub ink2: u32,
    /// Hairlines.
    pub rule: u32,
    /// Quiet fills: idle buttons, switch tracks.
    pub chip: u32,
    /// Primary action or location. Fill only.
    pub accent: u32,
    pub on_accent: u32,
    /// High-contrast focus outline for the current surface.
    pub trace: u32,
    /// The command bar stays dark in both themes.
    pub bar: u32,
    pub bar_ink: u32,
    pub bar_ink2: u32,
    pub bar_chip: u32,
    pub bar_rule: u32,
}

impl Palette {
    /// Secondary controls and network labels use a deeper blue on light paper.
    pub(super) fn link(self) -> u32 {
        if self.ink == INK { rgb(0x00, 0x56, 0x74) } else { ICE }
    }

    pub(super) fn link_surface(self) -> u32 {
        if self.ink == INK { rgb(0xCD, 0xF2, 0xFB) } else { rgb(0x14, 0x43, 0x55) }
    }

    pub(super) fn online(self) -> u32 {
        if self.ink == INK { rgb(0x00, 0x68, 0x4B) } else { MINT }
    }
}

const fn build(
    paper: u32,
    panel: u32,
    ink: u32,
    ink2: u32,
    rule: u32,
    chip: u32,
    trace: u32,
) -> Palette {
    Palette {
        paper,
        panel,
        ink,
        ink2,
        rule,
        chip,
        accent: rgb(0xFF, 0xFA, 0x00),
        on_accent: INK,
        trace,
        bar: rgb(0x10, 0x18, 0x23),
        bar_ink: BAR_INK,
        bar_ink2: rgb(0xC1, 0xD6, 0xE5),
        bar_chip: rgb(0x20, 0x3C, 0x50),
        bar_rule: rgb(0x3C, 0x59, 0x6D),
    }
}

pub const LIGHT: Palette = build(
    rgb(0xEB, 0xF1, 0xF4),
    rgb(0xFF, 0xFF, 0xFF),
    INK,
    rgb(0x42, 0x55, 0x65),
    rgb(0xC1, 0xD0, 0xD8),
    rgb(0xDA, 0xE4, 0xEA),
    rgb(0x00, 0x59, 0x76),
);

pub const DARK: Palette = build(
    rgb(0x13, 0x20, 0x2C),
    rgb(0x1C, 0x2B, 0x3A),
    BAR_INK,
    rgb(0xBD, 0xCF, 0xDC),
    rgb(0x40, 0x57, 0x6A),
    rgb(0x2B, 0x40, 0x51),
    rgb(0xFF, 0xFA, 0x00),
);

/// Which appearance the app uses.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum Appearance {
    /// Follow the host's appearance. The default.
    #[default]
    System,
    Light,
    Dark,
}

impl Appearance {
    pub fn label(self) -> &'static str {
        match self {
            Self::System => tr!("跟随系统", "System"),
            Self::Light => tr!("浅色", "Light"),
            Self::Dark => tr!("深色", "Dark"),
        }
    }

    pub fn index(self) -> u8 {
        match self {
            Self::System => 0,
            Self::Light => 1,
            Self::Dark => 2,
        }
    }

    pub fn of(index: u8) -> Self {
        match index {
            1 => Self::Light,
            2 => Self::Dark,
            _ => Self::System,
        }
    }
}

static DARK_MODE: AtomicBool = AtomicBool::new(false);
static APPEARANCE: AtomicU8 = AtomicU8::new(0);

/// Whether the host itself is in dark mode.
fn system_is_dark() -> bool {
    #[cfg(windows)]
    {
        use windows::core::w;
        use windows::Win32::Foundation::ERROR_SUCCESS;
        use windows::Win32::System::Registry::*;
        let mut value = 0u32;
        let mut bytes = std::mem::size_of::<u32>() as u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
                w!("AppsUseLightTheme"),
                RRF_RT_REG_DWORD,
                None,
                Some((&mut value as *mut u32).cast()),
                Some(&mut bytes),
            )
        };
        status == ERROR_SUCCESS && value == 0
    }
    #[cfg(not(windows))]
    {
        // A desktop that says nothing about its appearance is taken as light,
        // so the pages read the same as on a default Windows install.
        std::env::var("GTK_THEME")
            .ok()
            .filter(|theme| !theme.trim().is_empty())
            .map(|theme| theme.to_ascii_lowercase().contains("dark"))
            .unwrap_or(false)
    }
}

pub fn palette() -> Palette {
    theme_style().palette(DARK_MODE.load(Ordering::Relaxed))
}

/// The appearance the user saved, or follow the host when none was saved.
pub fn load_appearance() -> Appearance {
    match std::fs::read(crate::paths::data_root().join("appearance")).as_deref() {
        Ok(b"light") => Appearance::Light,
        Ok(b"dark") => Appearance::Dark,
        _ => Appearance::System,
    }
}

pub fn save_appearance(appearance: Appearance) -> std::io::Result<()> {
    let value: &[u8] = match appearance {
        Appearance::System => b"system",
        Appearance::Light => b"light",
        Appearance::Dark => b"dark",
    };
    std::fs::write(crate::paths::data_root().join("appearance"), value)
}

pub fn appearance() -> Appearance {
    Appearance::of(APPEARANCE.load(Ordering::Relaxed))
}

pub fn set_appearance(appearance: Appearance) {
    APPEARANCE.store(appearance.index(), Ordering::Relaxed);
    apply_appearance();
}

fn apply_appearance() {
    let dark = match appearance() {
        Appearance::Light => false,
        Appearance::Dark => true,
        Appearance::System => system_is_dark(),
    };
    DARK_MODE.store(dark, Ordering::Relaxed);
}

pub fn refresh_system_theme(system_theme: Option<egui::Theme>) {
    if let (Appearance::System, Some(system_theme)) = (appearance(), system_theme) {
        DARK_MODE.store(system_theme == egui::Theme::Dark, Ordering::Relaxed);
    }
}

/// The colour of a stored `0xBBGGRR` value.
pub fn color(value: u32) -> Color32 {
    Color32::from_rgb(
        (value & 0xff) as u8,
        ((value >> 8) & 0xff) as u8,
        ((value >> 16) & 0xff) as u8,
    )
}

#[derive(Clone, Copy, Hash, PartialEq, Eq, Debug)]
pub enum Face {
    /// Chinese body text, regular weight.
    Body,
    /// Chinese labels and headings, bold.
    Bold,
    /// Chinese secondary text, regular weight.
    Note,
    /// Wide upper-case Latin label above a Chinese title.
    Eyebrow,
    /// Wide extra-bold Latin wordmark.
    Wordmark,
    /// Latin labels inside buttons.
    Ui,
    /// Figures: ports, counts, frame rates, connection codes.
    Field,
    /// Figures that need weight.
    FieldBold,
}

impl Face {
    /// The registered family name. The bundled Latin faces carry their own
    /// weight; the Chinese sans is asked for bold by name.
    fn family(self) -> &'static str {
        match self {
            Self::Body => "cjk",
            Self::Bold => "cjk-bold",
            Self::Note => "cjk",
            Self::Eyebrow => "saira-label",
            Self::Wordmark => "saira-wordmark",
            Self::Field => "saira-field",
            Self::FieldBold => "saira-field-bold",
            Self::Ui => "saira-ui",
        }
    }

    pub(super) fn id(self, size: i32) -> FontId {
        if theme_style() == ThemeStyle::Apple {
            return apple::font(self, size);
        }
        FontId::new(size as f32, FontFamily::Name(self.family().into()))
    }
}

/// Registers the bundled Latin faces and the system Chinese sans for this
/// process. Safe to call more than once.
pub fn load_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let bundled: [(&str, &[u8]); 5] = [
        ("saira-label", include_bytes!("../../fonts/Saira-Label.ttf")),
        ("saira-wordmark", include_bytes!("../../fonts/Saira-Wordmark.ttf")),
        ("saira-field", include_bytes!("../../fonts/Saira-Field.ttf")),
        ("saira-field-bold", include_bytes!("../../fonts/Saira-FieldBold.ttf")),
        ("saira-ui", include_bytes!("../../fonts/Saira-Ui.ttf")),
    ];
    for (name, bytes) in bundled {
        fonts
            .font_data
            .insert(name.into(), Arc::new(egui::FontData::from_static(bytes)));
        // A bundled Latin face has no Chinese glyphs, so every family falls
        // back to the system sans for them.
        fonts.families.insert(
            FontFamily::Name(name.into()),
            vec![name.into(), "cjk".into(), "cjk-bold".into()],
        );
    }
    let mut db = fontdb::Database::new();
    db.load_system_fonts();
    let families = [
        fontdb::Family::Name("Microsoft YaHei UI"),
        fontdb::Family::Name("PingFang SC"),
        fontdb::Family::Name("Noto Sans CJK SC"),
        fontdb::Family::Name("Noto Sans SC"),
        fontdb::Family::Name("WenQuanYi Zen Hei"),
        fontdb::Family::Name("Noto Serif CJK SC"),
        fontdb::Family::Name("Source Han Sans SC"),
        fontdb::Family::Name("Droid Sans Fallback"),
        // Any sans that covers Chinese, for a desktop with an unusual set.
        fontdb::Family::SansSerif,
    ];
    // The regular and the bold weight of the system Chinese sans, so labels
    // and headings keep the weight the original interface used.
    for (name, weight) in [("cjk", fontdb::Weight::NORMAL), ("cjk-bold", fontdb::Weight::BOLD)] {
        if let Some(font) = db.query(&fontdb::Query {
            families: &families,
            weight,
            ..Default::default()
        }) {
            if let Some(font) = db.with_face_data(font, |data, index| {
                let mut font = egui::FontData::from_owned(data.to_vec());
                font.index = index;
                font
            }) {
                fonts.font_data.insert(name.into(), Arc::new(font));
                fonts
                    .families
                    .insert(FontFamily::Name(name.into()), vec![name.into()]);
            }
        }
    }
    if fonts.font_data.contains_key("cjk") {
        fonts.families.entry(FontFamily::Proportional).or_default().push("cjk".into());
    }
    apple::register_fonts(&db, &mut fonts);
    ctx.set_fonts(fonts);
}

/// An integer rectangle in logical pixels, the same shape the original
/// Windows layout used.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct RECT {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

pub fn rc(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT {
        left,
        top,
        right,
        bottom,
    }
}

impl RECT {
    pub fn rect(self) -> Rect {
        Rect::from_min_max(
            Pos2::new(self.left as f32, self.top as f32),
            Pos2::new(self.right as f32, self.bottom as f32),
        )
    }

    pub fn width(self) -> i32 {
        self.right - self.left
    }

    pub fn height(self) -> i32 {
        self.bottom - self.top
    }
}

pub fn inside(r: RECT, (x, y): (i32, i32)) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

/// The rectangle grown on every side.
pub fn grow(r: RECT, by: i32) -> RECT {
    rc(r.left - by, r.top - by, r.right + by, r.bottom + by)
}

/// The rectangle's outline with its bottom-right corner removed.
pub fn cut_corner(r: RECT, cut: i32) -> [Pos2; 5] {
    let (l, t, rt, b) = (r.left as f32, r.top as f32, r.right as f32, r.bottom as f32);
    let cut = cut as f32;
    // Bottom-right.
    [
        Pos2::new(l, t),
        Pos2::new(rt, t),
        Pos2::new(rt, b - cut),
        Pos2::new(rt - cut, b),
        Pos2::new(l, b),
    ]
}

/// True when the point is inside the shape with its cut corner removed.
pub fn inside_cut(r: RECT, cut: i32, (x, y): (i32, i32)) -> bool {
    if !inside(r, (x, y)) {
        return false;
    }
    // Bottom-right: the point is outside when it is within `cut` of both edges.
    (r.right - x) + (r.bottom - y) > cut
}

/// Horizontal alignment for one line of text.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
    Right,
}

/// The drawing surface: an `egui` painter plus the fonts and clip state the
/// original theme used. One struct so every primitive takes the same receiver.
/// A clone with an offset draws a picture slid sideways, which is how the
/// reveal animation moves its content.
#[derive(Clone)]
pub struct Canvas {
    painter: Painter,
    fonts: egui::text::Fonts,
    surface_width: i32,
    offset: Vec2,
    grouped_paper: Option<apple::GroupedPaper>,
}

pub(super) fn info_icon(painter: &Painter, c: Pos2, radius: f32, active: bool, pal: Palette) {
    let ink = color_of(if active { pal.on_accent } else { pal.ink2 });
    let tint = color_of(if active { pal.accent } else { pal.panel });
    painter.circle(c, radius, tint, Stroke::new(1.35_f32, ink));
    painter.circle_filled(c - Vec2::new(0.0, radius * 0.42), radius * 0.115, ink);
    painter.rect_filled(egui::Rect::from_center_size(c + Vec2::new(0.0, radius * 0.19), Vec2::new(radius * 0.20, radius * 0.59)), 2, ink);
}

impl Canvas {
    pub fn info(&self, rect: RECT, active: bool, pal: Palette) {
        info_icon(&self.painter, rect.rect().center() + self.offset, rect.width().min(rect.height()) as f32 * 0.34, active, pal);
    }

    pub fn surface(&self, rect: RECT, fill: u32, border: u32, radius: u8) {
        self.painter.rect(rect.rect().translate(self.offset), radius, color_of(fill), Stroke::new(1.0_f32, color_of(border)), egui::StrokeKind::Inside);
    }

    pub fn popover(&self, rect: RECT, pal: Palette) {
        let r = rect.rect().translate(self.offset);
        for (spread, alpha) in [(6.0, 5), (3.0, 9), (1.0, 14)] {
            self.painter.rect_filled(r.expand(spread).translate(Vec2::new(0.0, 3.0)), 15, egui::Color32::from_black_alpha(alpha));
        }
        self.painter.rect(r, 13, color_of(pal.panel), Stroke::new(1.0_f32, color_of(pal.rule)), egui::StrokeKind::Inside);
    }

    pub fn new(painter: Painter, ctx: &egui::Context, surface_width: i32) -> Self {
        Self {
            painter,
            fonts: ctx.fonts(|fonts| fonts.clone()),
            surface_width,
            offset: Vec2::ZERO,
            grouped_paper: None,
        }
    }

    /// Page canvases can decorate the full-window paper under the shared
    /// chrome. Standalone text, overlays and remote pictures keep plain fills.
    pub(super) fn for_page(painter: Painter, ctx: &egui::Context, layout: &super::layout::Layout, organization_home: bool) -> Self {
        let mut canvas = Self::new(painter, ctx, layout.window.width());
        if theme_style() == ThemeStyle::Apple {
            canvas.grouped_paper = apple::GroupedPaper::for_page(layout, organization_home);
        }
        canvas
    }

    /// The width of the drawing surface, used to keep a tooltip on screen.
    pub fn width(&self) -> i32 {
        self.surface_width
    }

    /// A rectangle revealed from the left as `amount` goes from 0 to 1. The
    /// content slides the last `travel` pixels into place.
    pub fn reveal(&self, rect: RECT, amount: f32, travel: i32, draw: impl FnOnce(&Canvas)) {
        if theme_style() == ThemeStyle::Apple {
            if apple::reduced_motion() || amount >= 1.0 || travel == 0 {
                draw(self);
            } else if amount > 0.0 {
                // Fade into position without moving the text or the target.
                let mut faded = self.clone();
                faded.painter.multiply_opacity(amount);
                draw(&faded);
            }
            return;
        }
        if amount <= 0.0 {
            return;
        }
        if amount >= 1.0 {
            draw(self);
            return;
        }
        let x = rect.left + (rect.width() as f32 * amount) as i32;
        let clip = rc(rect.left, rect.top, x, rect.bottom);
        let shift = ((1.0 - amount) * travel as f32) as i32;
        let mut moved = self.clone();
        moved.painter = self.painter.with_clip_rect(clip.rect());
        moved.offset = self.offset + Vec2::new(-shift as f32, 0.0);
        draw(&moved);
    }

    fn point(&self, x: i32, y: i32) -> Pos2 {
        Pos2::new(x as f32, y as f32) + self.offset
    }

    pub fn fill(&self, rect: RECT, color: u32) {
        if rect.right <= rect.left || rect.bottom <= rect.top {
            return;
        }
        let bounds = rect.rect().translate(self.offset);
        self.painter.rect_filled(bounds, 0.0, color_of(color));
        if let Some(paper) = &self.grouped_paper {
            if paper.bounds == rect && color == paper.base {
                paper.paint(&self.painter, self.offset);
            }
        }
    }

    /// A fill that lets the picture show through, as the parameter plate did
    /// with an alpha blend.
    pub fn fill_alpha(&self, rect: RECT, color: u32, alpha: u8) {
        if rect.right <= rect.left || rect.bottom <= rect.top {
            return;
        }
        let rect = Rect::from_min_max(
            self.point(rect.left, rect.top),
            self.point(rect.right, rect.bottom),
        );
        let base = color_of(color);
        let colour = Color32::from_rgba_unmultiplied(base.r(), base.g(), base.b(), alpha);
        self.painter.rect_filled(rect, 0.0, colour);
    }

    fn polygon(&self, points: &[Pos2], color: u32) {
        self.painter.add(Shape::convex_polygon(
            points.to_vec(),
            color_of(color),
            Stroke::NONE,
        ));
    }

    /// Filled block with its bottom-right corner removed. Pressable things use
    /// this shape; plain content stays square.
    pub fn clipped_corner(&self, rect: RECT, cut: i32, color: u32) {
        if theme_style() == ThemeStyle::Apple {
            self.painter.rect_filled(
                rect.rect().translate(self.offset),
                apple::control_radius(rect, cut),
                color_of(color),
            );
            return;
        }
        let points: Vec<Pos2> = cut_corner(rect, cut)
            .iter()
            .map(|p| *p + self.offset)
            .collect();
        self.polygon(&points, color);
    }

    /// Square outline drawn just inside `rect`, or around the cut shape.
    pub fn outline(&self, rect: RECT, cut: i32, color: u32, width: i32) {
        if theme_style() == ThemeStyle::Apple {
            self.painter.rect_stroke(
                rect.rect().translate(self.offset),
                apple::control_radius(rect, cut),
                Stroke::new(width as f32, color_of(color)),
                egui::StrokeKind::Inside,
            );
            return;
        }
        let points: Vec<Pos2> = if cut > 0 {
            cut_corner(rect, cut).to_vec()
        } else {
            vec![
                Pos2::new(rect.left as f32, rect.top as f32),
                Pos2::new(rect.right as f32, rect.top as f32),
                Pos2::new(rect.right as f32, rect.bottom as f32),
                Pos2::new(rect.left as f32, rect.bottom as f32),
            ]
        };
        let points: Vec<Pos2> = points.iter().map(|p| *p + self.offset).collect();
        self.painter.add(Shape::convex_polygon(
            points,
            Color32::TRANSPARENT,
            Stroke::new(width as f32, color_of(color)),
        ));
    }

    /// One-pixel horizontal rule.
    pub fn hline(&self, left: i32, right: i32, y: i32, color: u32) {
        if right > left {
            self.fill(rc(left, y, right, y + 1), color);
        }
    }

    /// One-pixel vertical rule.
    pub fn vline(&self, x: i32, top: i32, bottom: i32, color: u32) {
        if bottom > top {
            self.fill(rc(x, top, x + 1, bottom), color);
        }
    }

    /// Square outline, one pixel inside `rect`.
    pub fn frame(&self, rect: RECT, color: u32) {
        self.hline(rect.left, rect.right, rect.top, color);
        self.hline(rect.left, rect.right, rect.bottom - 1, color);
        self.vline(rect.left, rect.top, rect.bottom, color);
        self.vline(rect.right - 1, rect.top, rect.bottom, color);
    }

    /// 45-degree hatch rising to the right. Quiet fill for disabled and empty
    /// states; never a shadow.
    pub fn hatch(&self, rect: RECT, color: u32, period: i32) {
        if theme_style() == ThemeStyle::Apple {
            let p = palette();
            let outline = if color == p.accent { p.on_accent } else { p.ink2 };
            self.painter.rect_stroke(
                rect.rect().translate(self.offset),
                apple::control_radius(rect, 8),
                Stroke::new(1.0_f32, color_of(outline)),
                egui::StrokeKind::Inside,
            );
            return;
        }
        if rect.right <= rect.left || rect.bottom <= rect.top || period <= 1 {
            return;
        }
        let clip = self.painter.clip_rect().intersect(rect.rect().translate(self.offset));
        let painter = self.painter.with_clip_rect(clip);
        let stroke = Stroke::new(1.0_f32, color_of(color));
        let span = rect.height();
        let mut x = rect.left - span;
        while x < rect.right {
            painter.line_segment(
                [self.point(x, rect.bottom), self.point(x + span, rect.top)],
                stroke,
            );
            x += period;
        }
    }

    pub fn switch_position(&self, action: super::layout::Action, on: bool, animated: bool) -> f32 {
        if !animated {
            return if on { 1.0 } else { 0.0 };
        }
        self.painter.ctx().animate_bool_with_time(egui::Id::new(("setting-knob", action)), on, 0.12)
    }

    /// Segmented progress bar for work whose end is not known. A short run of
    /// lit segments travels left to right and stops when the work is done.
    pub fn segment_bar(&self, rect: RECT, phase: f32, lit: u32, unlit: u32) {
        if theme_style() == ThemeStyle::Apple {
            let track = rect.rect().translate(self.offset);
            let radius = track.height() * 0.5;
            self.painter.rect_filled(track, radius, color_of(unlit));
            let phase = if apple::reduced_motion() { 0.5 } else {
                (1.0 - (phase * std::f32::consts::TAU).cos()) * 0.5
            };
            let width = track.width() / 3.0;
            let start = track.min + Vec2::new((track.width() - width) * phase, 0.0);
            let bar = Rect::from_min_size(start, egui::vec2(width, track.height()));
            self.painter.rect_filled(bar, radius, color_of(lit));
            return;
        }
        const SEGMENTS: i32 = 24;
        let width = rect.width();
        if width < SEGMENTS * 2 || rect.bottom <= rect.top {
            return;
        }
        let gap = (width / SEGMENTS / 4).max(1);
        let cell = (width - gap * (SEGMENTS - 1)) / SEGMENTS;
        let head = (phase.clamp(0.0, 1.0) * (SEGMENTS + 4) as f32) as i32;
        for index in 0..SEGMENTS {
            let x = rect.left + index * (cell + gap);
            let color = if index >= head - 4 && index < head {
                lit
            } else {
                unlit
            };
            self.fill(rc(x, rect.top, x + cell, rect.bottom), color);
        }
    }

    /// Small downward caret for buttons that open a menu.
    pub fn caret(&self, x: i32, y: i32, size: i32, color: u32) {
        self.polygon(
            &[
                self.point(x, y),
                self.point(x + size * 2, y),
                self.point(x + size, y + size),
            ],
            color,
        );
    }

    /// A polyline with the pen weight the original used.
    pub fn polyline(&self, points: &[(i32, i32)], color: u32, width: i32) {
        let points: Vec<Pos2> = points
            .iter()
            .map(|(x, y)| self.point(*x, *y))
            .collect();
        self.painter
            .add(Shape::line(points, Stroke::new(width as f32, color_of(color))));
    }

    /// A filled circle with a ring, as the help button used an ellipse and a
    /// pen.
    pub fn disc(&self, rect: RECT, fill: u32, ring: u32, ring_width: i32) {
        let centre = rect.rect().center() + self.offset;
        let radius = rect.width().min(rect.height()) as f32 / 2.0;
        self.painter.circle_filled(centre, radius, color_of(fill));
        self.painter.circle_stroke(
            centre,
            radius - ring_width as f32 / 2.0,
            Stroke::new(ring_width as f32, color_of(ring)),
        );
    }

    /// Text width in pixels for the given face and size.
    pub fn text_width(&self, label: &str, size: i32, face: Face) -> i32 {
        if label.is_empty() {
            return 0;
        }
        self.fonts
            .layout_no_wrap(label.to_owned(), face.id(size), Color32::WHITE)
            .size()
            .x
            .round() as i32
    }

    /// One line of text, vertically centred in `rect`.
    fn line_at(&self, rect: RECT, label: &str, color: u32, size: i32, face: Face, x: i32) {
        let font = face.id(size);
        let row = self.fonts.row_height(&font);
        let pos = self.point(x, rect.top)
            + Vec2::new(0.0, (rect.height() as f32 - row) / 2.0 + row);
        self.painter
            .text(pos, egui::Align2::LEFT_BOTTOM, label, font, color_of(color));
    }

    /// Single line, vertically centred, clipped with an ellipsis when too long.
    pub fn type_line(
        &self,
        rect: RECT,
        label: &str,
        color: u32,
        size: i32,
        face: Face,
        align: Align,
    ) {
        if label.is_empty() || rect.right <= rect.left || rect.bottom <= rect.top {
            return;
        }
        let clip = self
            .painter
            .clip_rect()
            .intersect(rect.rect().translate(self.offset));
        let painter = self.painter.with_clip_rect(clip);
        let canvas = Canvas {
            painter,
            fonts: self.fonts.clone(),
            surface_width: self.surface_width,
            offset: self.offset,
            grouped_paper: None,
        };
        let width = canvas.text_width(label, size, face);
        let x = match align {
            Align::Left => rect.left,
            Align::Center => rect.left + (rect.width() - width).max(0) / 2,
            Align::Right => rect.right - width,
        };
        canvas.line_at(rect, label, color, size, face, x);
    }

    /// Multi-line text, top aligned, wrapped at the rectangle's width.
    pub fn type_block(&self, rect: RECT, label: &str, color: u32, size: i32, face: Face) {
        if label.is_empty() || rect.right <= rect.left || rect.bottom <= rect.top {
            return;
        }
        let clip = self
            .painter
            .clip_rect()
            .intersect(rect.rect().translate(self.offset));
        let painter = self.painter.with_clip_rect(clip);
        let job = egui::text::LayoutJob::simple(
            label.to_owned(),
            face.id(size),
            color_of(color),
            rect.width() as f32,
        );
        let galley = self.fonts.layout_job(job);
        painter.galley(self.point(rect.left, rect.top), galley, color_of(color));
    }

    /// How tall a wrapped block of text will be at the given width.
    pub fn block_height(&self, text: &str, width: i32, size: i32, face: Face) -> i32 {
        if width <= 0 || text.is_empty() {
            return size;
        }
        let job = egui::text::LayoutJob::simple(
            text.to_owned(),
            face.id(size),
            Color32::WHITE,
            width as f32,
        );
        self.fonts.layout_job(job).size().y.round() as i32
    }

    /// Wide-tracked label, normally upper-case Latin. Drawn one character at a
    /// time so the tracking is exact on every platform.
    pub fn type_tracked(
        &self,
        rect: RECT,
        label: &str,
        color: u32,
        size: i32,
        face: Face,
        tracking: i32,
        align: Align,
    ) {
        if theme_style() == ThemeStyle::Apple {
            self.type_line(rect, label.trim_start_matches("// "), color, size, face, align);
            return;
        }
        if label.is_empty() || rect.right <= rect.left || rect.bottom <= rect.top {
            return;
        }
        let chars: Vec<char> = label.chars().collect();
        let widths: Vec<i32> = chars
            .iter()
            .map(|ch| self.text_width(&ch.to_string(), size, face))
            .collect();
        let mut total: i32 = widths.iter().sum();
        total += tracking * chars.len().saturating_sub(1) as i32;
        let mut x = match align {
            Align::Center => rect.left + (rect.width() - total).max(0) / 2,
            Align::Right => rect.right - total,
            Align::Left => rect.left,
        };
        for (ch, width) in chars.iter().zip(&widths) {
            let cell = rc(x, rect.top, x + *width + tracking, rect.bottom);
            self.type_line(cell, &ch.to_string(), color, size, face, Align::Left);
            x += width + tracking;
        }
    }

    /// Splits a string into runs by script. Latin and digits take the bundled
    /// wide face; everything else takes the system Chinese sans. Returns the
    /// runs and their measured widths.
    fn script_runs(&self, label: &str, size: i32, latin: Face, cjk: Face) -> Vec<(String, i32, Face)> {
        let mut runs: Vec<(String, i32, Face)> = Vec::new();
        let mut current = String::new();
        let mut current_face: Option<Face> = None;
        for ch in label.chars() {
            let face = if ch.is_ascii() { latin } else { cjk };
            if current_face != Some(face) && !current.is_empty() {
                let width = self.text_width(&current, size, current_face.unwrap());
                runs.push((std::mem::take(&mut current), width, current_face.unwrap()));
            }
            current_face = Some(face);
            current.push(ch);
        }
        if !current.is_empty() {
            let width = self.text_width(&current, size, current_face.unwrap());
            runs.push((current, width, current_face.unwrap()));
        }
        runs
    }

    /// One line of mixed Latin and Chinese, vertically centred. Latin runs use
    /// `latin`, Chinese runs use `cjk`, and `tracking` is added between Latin
    /// characters. Clipped to `rect`.
    pub fn type_mixed(
        &self,
        rect: RECT,
        label: &str,
        color: u32,
        size: i32,
        latin: Face,
        cjk: Face,
        tracking: i32,
        align: Align,
    ) {
        if theme_style() == ThemeStyle::Apple {
            self.type_line(rect, label, color, size, cjk, align);
            return;
        }
        if label.is_empty() || rect.right <= rect.left || rect.bottom <= rect.top {
            return;
        }
        let runs = self.script_runs(label, size, latin, cjk);
        let total: i32 = runs.iter().map(|(_, width, _)| *width).sum();
        let mut x = match align {
            Align::Center => rect.left + (rect.width() - total).max(0) / 2,
            Align::Right => rect.right - total,
            Align::Left => rect.left,
        };
        let clip = self
            .painter
            .clip_rect()
            .intersect(rect.rect().translate(self.offset));
        let painter = self.painter.with_clip_rect(clip);
        let canvas = Canvas {
            painter,
            fonts: self.fonts.clone(),
            surface_width: self.surface_width,
            offset: self.offset,
            grouped_paper: None,
        };
        for (text, width, face) in &runs {
            if *face == latin && tracking != 0 {
                for ch in text.chars() {
                    let advance = canvas.text_width(&ch.to_string(), size, *face);
                    let cell = rc(x, rect.top, x + advance + tracking, rect.bottom);
                    canvas.type_line(cell, &ch.to_string(), color, size, *face, Align::Left);
                    x += advance + tracking;
                }
            } else {
                let cell = rc(x, rect.top, x + *width + tracking, rect.bottom);
                canvas.type_line(cell, text, color, size, *face, Align::Left);
                x += *width + tracking;
            }
        }
    }
}

fn color_of(value: u32) -> Color32 {
    color(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cut_corner_removes_only_the_named_corner() {
        let r = rc(10, 20, 110, 70);
        let cut = 8;
        assert!(inside_cut(r, cut, (100, 66)));
        assert!(!inside_cut(r, cut, (107, 69)));
        assert!(!inside_cut(r, cut, (9, 40)));
    }

    #[test]
    fn grow_expands_on_every_side() {
        assert_eq!(grow(rc(1, 2, 3, 4), 2), rc(-1, 0, 5, 6));
    }

    #[test]
    fn accent_text_contrast_meets_the_floor() {
        fn luminance(c: u32) -> f64 {
            let ch = |s: u32| {
                let v = ((c >> s) & 0xff) as f64 / 255.0;
                if v <= 0.03928 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * ch(0) + 0.7152 * ch(8) + 0.0722 * ch(16)
        }
        let ratio = |a: u32, b: u32| {
            let (x, y) = (luminance(a), luminance(b));
            (x.max(y) + 0.05) / (x.min(y) + 0.05)
        };
        for pal in [LIGHT, DARK] {
            assert!(ratio(pal.on_accent, pal.accent) >= 7.0);
            assert!(ratio(pal.ink2, pal.panel) >= 4.5);
            assert!(ratio(pal.ink2, pal.paper) >= 4.5);
            assert!(ratio(pal.ink, pal.paper) >= 7.0);
            assert!(ratio(pal.bar_ink2, pal.bar) >= 4.5);
            for fill in [ICE, MINT, AMBER] {
                assert!(ratio(INK, fill) >= 7.0);
            }
            for surface in [pal.panel, pal.paper, pal.link_surface()] {
                assert!(ratio(pal.link(), surface) >= 4.5);
                assert!(ratio(pal.online(), surface) >= 4.5);
                assert!(ratio(pal.trace, surface) >= 3.0);
            }
            assert!(ratio(pal.ink2, pal.chip) >= 4.5);
        }
    }
}













