//! Semantic colors and desktop typography shared by every Apple-style page.

use super::{color, rgb, Face, Palette, RECT};
use eframe::egui::{self, FontFamily, FontId, Stroke};
use std::{collections::HashMap, sync::OnceLock};

pub(super) const TOUCH: f32 = 44.0;
const GRID: f32 = 8.0;

impl super::Canvas {
    pub(in crate::gui) fn app_icon(&self, rect: RECT) {
        crate::gui::paint_app_icon(&self.painter, rect.rect().translate(self.offset));
    }
}

/// Page paper with inset groups. The rectangles come from the same responsive
/// layout as the controls and never change hit testing or content placement.
#[derive(Clone)]
pub(super) struct GroupedPaper {
    pub(super) bounds: RECT,
    pub(super) base: u32,
    surface: u32,
    groups: [Option<egui::Rect>; 2],
}

impl GroupedPaper {
    pub(super) fn for_page(
        layout: &crate::gui::layout::Layout,
        organization_home: bool,
    ) -> Option<Self> {
        use crate::gui::layout::Page;
        let inset = egui::vec2(GRID, 0.0);
        let groups = match layout.page {
            Page::Home if !organization_home => layout.panels.map(|r| Some(r.rect())),
            Page::Settings => {
                let first = layout.settings_rows.first()?.rect();
                let last = layout.settings_rows.last()?.rect();
                [Some(first.union(last).expand2(inset)), None]
            }
            Page::RelayHost | Page::RelayNode => {
                [Some(layout.relay_panel.rect().expand(GRID)), None]
            }
            _ => return None,
        };
        let pal = super::palette();
        Some(Self {
            bounds: layout.window,
            base: pal.paper,
            surface: pal.panel,
            groups,
        })
    }

    pub(super) fn paint(&self, painter: &egui::Painter, offset: egui::Vec2) {
        for group in self.groups.iter().flatten() {
            painter.rect_filled(group.translate(offset), 16.0, color(self.surface));
        }
    }
}

// Use the accessible light system blue for filled actions with white text.
pub(super) const LIGHT: Palette = Palette {
    paper: rgb(0xf2, 0xf2, 0xf7),
    panel: rgb(0xff, 0xff, 0xff),
    ink: rgb(0x1c, 0x1c, 0x1e),
    ink2: rgb(0x55, 0x55, 0x5d),
    rule: rgb(0xc6, 0xc6, 0xc8),
    chip: rgb(0xe5, 0xe5, 0xea),
    accent: rgb(0x00, 0x66, 0xcc),
    on_accent: rgb(0xff, 0xff, 0xff),
    trace: rgb(0x00, 0x66, 0xcc),
    bar: rgb(0xff, 0xff, 0xff),
    bar_ink: rgb(0x1c, 0x1c, 0x1e),
    bar_ink2: rgb(0x55, 0x55, 0x5d),
    bar_chip: rgb(0xe5, 0xe5, 0xea),
    bar_rule: rgb(0xc6, 0xc6, 0xc8),
};

pub(super) const DARK: Palette = Palette {
    paper: rgb(0x00, 0x00, 0x00),
    panel: rgb(0x1c, 0x1c, 0x1e),
    ink: rgb(0xf5, 0xf5, 0xf7),
    ink2: rgb(0xba, 0xba, 0xc3),
    rule: rgb(0x38, 0x38, 0x3a),
    chip: rgb(0x2c, 0x2c, 0x2e),
    accent: rgb(0x0a, 0x84, 0xff),
    on_accent: rgb(0x00, 0x00, 0x00),
    trace: rgb(0x64, 0xb5, 0xff),
    bar: rgb(0x1c, 0x1c, 0x1e),
    bar_ink: rgb(0xf5, 0xf5, 0xf7),
    bar_ink2: rgb(0xba, 0xba, 0xc3),
    bar_chip: rgb(0x2c, 0x2c, 0x2e),
    bar_rule: rgb(0x38, 0x38, 0x3a),
};

pub(super) fn control_radius(rect: RECT, cut: i32) -> f32 {
    let radius = if cut == 0 {
        12.0
    } else {
        (cut as f32 * 1.5).min(16.0)
    };
    radius.min(rect.height().min(rect.width()).max(0) as f32 * 0.5)
}

pub(super) fn font(face: Face, size: i32) -> FontId {
    let strong = matches!(
        face,
        Face::Bold | Face::Eyebrow | Face::Wordmark | Face::FieldBold | Face::Ui
    );
    let name = match (size >= 20, strong) {
        (false, false) => "apple-text",
        (false, true) => "apple-text-semibold",
        (true, false) => "apple-display",
        (true, true) => "apple-display-semibold",
    };
    FontId::new(size as f32, FontFamily::Name(name.into()))
}

pub(super) fn register_fonts(db: &fontdb::Database, fonts: &mut egui::FontDefinitions) {
    use fontdb::{Family::Name, Weight};
    let mut loaded = HashMap::new();
    for (name, optical_family, weight, cjk) in [
        ("apple-text", "SF Pro Text", Weight::NORMAL, "cjk"),
        (
            "apple-text-semibold",
            "SF Pro Text",
            Weight::SEMIBOLD,
            "cjk-bold",
        ),
        ("apple-display", "SF Pro Display", Weight::NORMAL, "cjk"),
        (
            "apple-display-semibold",
            "SF Pro Display",
            Weight::SEMIBOLD,
            "cjk-bold",
        ),
    ] {
        let mut chain = Vec::new();
        let families = [
            Name(optical_family),
            Name("SF Pro"),
            Name(".AppleSystemUIFont"),
            Name(".SF NS"),
            Name("Segoe UI"),
            Name("Helvetica Neue"),
            Name("Noto Sans"),
            Name("DejaVu Sans"),
        ];
        if let Some(id) = db.query(&fontdb::Query {
            families: &families,
            weight,
            ..Default::default()
        }) {
            // Text and Display commonly resolve to one local face outside macOS.
            if let Some(first) = loaded.get(&id) {
                chain.push(String::clone(first));
            } else if let Some(data) = db.with_face_data(id, |bytes, index| {
                let mut data = egui::FontData::from_owned(bytes.to_vec());
                data.index = index;
                data
            }) {
                fonts.font_data.insert(name.into(), data.into());
                loaded.insert(id, name.to_owned());
                chain.push(name.to_owned());
            }
        }
        if fonts.font_data.contains_key(cjk) {
            chain.push(cjk.to_owned());
        }
        if let Some(fallback) = fonts.families.get(&FontFamily::Proportional) {
            for face in fallback {
                if !chain.contains(face) {
                    chain.push(face.clone());
                }
            }
        }
        fonts.families.insert(FontFamily::Name(name.into()), chain);
    }
}

pub(super) fn configure(style: &mut egui::Style, dark: bool, reduce_motion: bool) {
    let p = if dark { DARK } else { LIGHT };
    style.spacing.interact_size = egui::Vec2::splat(TOUCH);
    style.spacing.item_spacing = egui::Vec2::splat(GRID);
    style.spacing.button_padding = egui::vec2(12.0, GRID);
    style.spacing.window_margin = egui::Margin::same(16);
    style.spacing.menu_margin = egui::Margin::same(8);
    style.animation_time = if reduce_motion { 0.0 } else { 0.1 };
    style.text_styles.extend([
        (egui::TextStyle::Body, font(Face::Body, 17)),
        (egui::TextStyle::Button, font(Face::Bold, 17)),
        (egui::TextStyle::Small, font(Face::Note, 13)),
        (egui::TextStyle::Heading, font(Face::Bold, 22)),
    ]);
    let v = &mut style.visuals;
    v.panel_fill = color(p.paper);
    v.window_fill = color(p.panel);
    v.faint_bg_color = color(p.chip);
    v.extreme_bg_color = color(p.panel);
    v.hyperlink_color = color(p.trace);
    v.window_corner_radius = 16.into();
    v.menu_corner_radius = 12.into();
    v.window_stroke = Stroke::new(1.0_f32, color(p.rule));
    v.selection.bg_fill = color(p.accent);
    v.selection.stroke = Stroke::new(1.0_f32, color(p.on_accent));
    v.text_cursor.stroke = Stroke::new(2.0_f32, color(p.trace));
    let shadow = egui::epaint::Shadow {
        offset: [0, 2],
        blur: 8,
        spread: 0,
        color: egui::Color32::from_black_alpha(if dark { 64 } else { 24 }),
    };
    v.window_shadow = shadow;
    v.popup_shadow = shadow;
    for (widget, fill, border) in [
        (&mut v.widgets.noninteractive, p.panel, p.rule),
        (&mut v.widgets.inactive, p.chip, p.rule),
        (&mut v.widgets.hovered, p.chip, p.trace),
        (&mut v.widgets.active, p.panel, p.trace),
        (&mut v.widgets.open, p.panel, p.trace),
    ] {
        widget.bg_fill = color(fill);
        widget.weak_bg_fill = color(fill);
        widget.fg_stroke = Stroke::new(1.5_f32, color(p.ink));
        widget.bg_stroke = Stroke::new(
            if border == p.trace { 2.0_f32 } else { 1.0_f32 },
            color(border),
        );
        widget.corner_radius = 8.into();
        widget.expansion = 0.0;
    }
}

/// egui 0.31 does not expose the OS animation preference. Read it once per
/// launch, shared by all native pages.
pub(in crate::gui) fn reduced_motion() -> bool {
    static REDUCED: OnceLock<bool> = OnceLock::new();
    *REDUCED.get_or_init(system_reduced_motion)
}

#[cfg(windows)]
fn system_reduced_motion() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        SystemParametersInfoW, SPI_GETCLIENTAREAANIMATION,
    };
    let mut enabled = 1i32;
    // SPI_GETCLIENTAREAANIMATION writes a Win32 BOOL to pvParam.
    let read = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&mut enabled as *mut i32).cast()),
            Default::default(),
        )
        .is_ok()
    };
    read && enabled == 0
}

#[cfg(not(windows))]
fn system_reduced_motion() -> bool {
    #[cfg(target_os = "macos")]
    let (tool, args, disabled) = (
        "defaults",
        ["read", "com.apple.universalaccess", "reduceMotion"],
        "1",
    );
    #[cfg(not(target_os = "macos"))]
    let (tool, args, disabled) = (
        "gsettings",
        ["get", "org.gnome.desktop.interface", "enable-animations"],
        "false",
    );
    std::process::Command::new(tool)
        .args(args)
        .output()
        .is_ok_and(|output| {
            output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == disabled
        })
}
