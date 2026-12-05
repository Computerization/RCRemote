//! Palette, type and GDI primitives for the local interface.
//!
//! One accent, used only as a fill under ink text. Pressable shapes lose one
//! corner; everything else is square. Sections are split with hairlines, not
//! cards or shadows. Light and dark are two complete themes; the app follows
//! the system appearance and offers no switch of its own.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::OnceLock;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Registry::*;

const fn rgb(r: u32, g: u32, b: u32) -> u32 {
    r | (g << 8) | (b << 16)
}

/// One channel of `a` moved towards `b` by `t` percent.
const fn blend(a: u32, b: u32, shift: u32, t: u32) -> u32 {
    let x = (a >> shift) & 0xff;
    let y = (b >> shift) & 0xff;
    (x * (100 - t) + y * t + 50) / 100
}

/// `a` moved towards `b` by `t` percent.
const fn mix(a: u32, b: u32, t: u32) -> u32 {
    rgb(blend(a, b, 0, t), blend(a, b, 8, t), blend(a, b, 16, t))
}

pub const INK: u32 = rgb(0x16, 0x16, 0x16);
pub const BAR_INK: u32 = rgb(0xED, 0xED, 0xED);

/// The remote picture's letterbox. Near black in both themes so the picture
/// keeps its own black level.
pub const CANVAS: u32 = rgb(0x08, 0x09, 0x08);

/// Tri-colour strip: magenta / accent / mint. Only under the command bar.
pub const STRIP_A: u32 = rgb(0xFF, 0x00, 0xF0);
pub const STRIP_C: u32 = rgb(0x00, 0xFF, 0xA2);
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
    /// The one accent: here, act on this, look at this. Fill only.
    pub accent: u32,
    pub on_accent: u32,
    /// A line that means "here". Ink on light, accent on dark.
    pub trace: u32,
    /// The command bar stays dark in both themes.
    pub bar: u32,
    pub bar_ink: u32,
    pub bar_ink2: u32,
    pub bar_chip: u32,
    pub bar_rule: u32,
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
        on_accent: rgb(0x16, 0x16, 0x16),
        trace,
        bar: rgb(0x16, 0x16, 0x16),
        bar_ink: rgb(0xED, 0xED, 0xED),
        bar_ink2: rgb(0xA3, 0xA3, 0xA3),
        bar_chip: rgb(0x2E, 0x2E, 0x2E),
        bar_rule: rgb(0x35, 0x35, 0x35),
    }
}

pub const LIGHT: Palette = build(
    rgb(0xF4, 0xF4, 0xF2),
    rgb(0xFF, 0xFF, 0xFF),
    rgb(0x16, 0x16, 0x16),
    rgb(0x5C, 0x5C, 0x5C),
    rgb(0xD9, 0xD9, 0xD6),
    rgb(0xE4, 0xE4, 0xE0),
    rgb(0x16, 0x16, 0x16),
);

pub const DARK: Palette = build(
    rgb(0x19, 0x19, 0x19),
    rgb(0x22, 0x22, 0x22),
    rgb(0xED, 0xED, 0xED),
    rgb(0xA3, 0xA3, 0xA3),
    rgb(0x35, 0x35, 0x35),
    rgb(0x2E, 0x2E, 0x2E),
    rgb(0xFF, 0xFA, 0x00),
);

/// Which appearance the app uses.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum Appearance {
    /// Follow the Windows app appearance. The default.
    #[default]
    System,
    Light,
    Dark,
}

impl Appearance {
    pub fn label(self) -> &'static str {
        match self {
            Self::System => "跟随系统",
            Self::Light => "浅色",
            Self::Dark => "深色",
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

/// Whether the system itself is in dark mode.
fn system_is_dark() -> bool {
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

pub fn palette() -> Palette {
    if DARK_MODE.load(Ordering::Relaxed) {
        DARK
    } else {
        LIGHT
    }
}

/// The appearance the user chose.
pub fn appearance() -> Appearance {
    Appearance::of(APPEARANCE.load(Ordering::Relaxed))
}

/// Sets the appearance and applies it at once.
pub fn set_appearance(appearance: Appearance) {
    APPEARANCE.store(appearance.index(), Ordering::Relaxed);
    apply_appearance();
}

fn apply_appearance() {
    let dark = match appearance() {
        Appearance::System => system_is_dark(),
        Appearance::Light => false,
        Appearance::Dark => true,
    };
    DARK_MODE.store(dark, Ordering::Relaxed);
}

/// Reads the system app appearance and applies the user's choice over it. Call
/// at start-up and whenever Windows broadcasts a settings change.
pub fn refresh_system_theme() {
    apply_appearance();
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

/// Registers the bundled Latin faces for this process. Chinese text falls back
/// to the system sans. Safe to call more than once.
pub fn load_fonts() {
    static LOADED: OnceLock<()> = OnceLock::new();
    LOADED.get_or_init(|| unsafe {
        for data in [
            include_bytes!("../fonts/Saira-Label.ttf").as_slice(),
            include_bytes!("../fonts/Saira-Wordmark.ttf").as_slice(),
            include_bytes!("../fonts/Saira-Field.ttf").as_slice(),
            include_bytes!("../fonts/Saira-FieldBold.ttf").as_slice(),
            include_bytes!("../fonts/Saira-Ui.ttf").as_slice(),
        ] {
            let mut added = 0u32;
            AddFontMemResourceEx(data.as_ptr().cast(), data.len() as u32, None, &mut added);
        }
    });
}

fn family(face: Face) -> PCWSTR {
    match face {
        Face::Body | Face::Bold | Face::Note => w!("Microsoft YaHei UI"),
        Face::Eyebrow => w!("RCR Saira Label"),
        Face::Wordmark => w!("RCR Saira Wordmark"),
        Face::Field => w!("RCR Saira Field"),
        Face::FieldBold => w!("RCR Saira Field Bold"),
        Face::Ui => w!("RCR Saira Ui"),
    }
}

fn weight(face: Face) -> i32 {
    match face {
        Face::Bold | Face::Ui | Face::FieldBold => 700,
        Face::Eyebrow => 600,
        Face::Wordmark => 800,
        _ => 400,
    }
}

#[derive(Default)]
struct Fonts(HashMap<(i32, Face), HFONT>);

impl Drop for Fonts {
    fn drop(&mut self) {
        for font in self.0.values() {
            unsafe {
                let _ = DeleteObject(*font);
            }
        }
    }
}

thread_local! { static FONTS: RefCell<Fonts> = RefCell::default(); }

pub fn font(size: i32, face: Face) -> HFONT {
    FONTS.with(|fonts| {
        *fonts
            .borrow_mut()
            .0
            .entry((size, face))
            .or_insert_with(|| unsafe {
                CreateFontW(
                    -size,
                    0,
                    0,
                    0,
                    weight(face),
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET.0 as u32,
                    OUT_TT_PRECIS.0 as u32,
                    CLIP_DEFAULT_PRECIS.0 as u32,
                    CLEARTYPE_QUALITY.0 as u32,
                    0,
                    family(face),
                )
            })
    })
}

thread_local! {
    static BRUSHES: RefCell<HashMap<u32, HBRUSH>> = RefCell::default();
}

/// A solid brush for a colour. Native controls need a brush that outlives the
/// message that asked for it, so brushes are kept per thread.
pub fn brush(color: u32) -> HBRUSH {
    BRUSHES.with(|brushes| {
        *brushes
            .borrow_mut()
            .entry(color)
            .or_insert_with(|| unsafe { CreateSolidBrush(COLORREF(color)) })
    })
}

pub fn rc(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT {
        left,
        top,
        right,
        bottom,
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
pub fn cut_corner(r: RECT, cut: i32) -> [POINT; 5] {
    let (l, t, rt, b) = (r.left, r.top, r.right, r.bottom);
    // Bottom-right.
    [
        POINT { x: l, y: t },
        POINT { x: rt, y: t },
        POINT { x: rt, y: b - cut },
        POINT { x: rt - cut, y: b },
        POINT { x: l, y: b },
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

fn polygon(dc: HDC, points: &[POINT], color: u32) {
    unsafe {
        let brush = CreateSolidBrush(COLORREF(color));
        let old_brush = SelectObject(dc, brush);
        let old_pen = SelectObject(dc, GetStockObject(NULL_PEN));
        let _ = Polygon(dc, points);
        SelectObject(dc, old_pen);
        SelectObject(dc, old_brush);
        let _ = DeleteObject(brush);
    }
}

pub fn fill(dc: HDC, rect: RECT, color: u32) {
    unsafe {
        let brush = CreateSolidBrush(COLORREF(color));
        FillRect(dc, &rect, brush);
        let _ = DeleteObject(brush);
    }
}

/// Filled block with its bottom-right corner removed. Pressable things use
/// this shape; plain content stays square.
pub fn clipped_corner(dc: HDC, rect: RECT, cut: i32, color: u32) {
    polygon(dc, &cut_corner(rect, cut), color);
}

/// Square outline drawn just inside `rect`, or around the cut shape.
pub fn outline(dc: HDC, rect: RECT, cut: i32, color: u32, width: i32) {
    let points = if cut > 0 {
        cut_corner(rect, cut).to_vec()
    } else {
        vec![
            POINT {
                x: rect.left,
                y: rect.top,
            },
            POINT {
                x: rect.right,
                y: rect.top,
            },
            POINT {
                x: rect.right,
                y: rect.bottom,
            },
            POINT {
                x: rect.left,
                y: rect.bottom,
            },
        ]
    };
    unsafe {
        let pen = CreatePen(PS_SOLID, width, COLORREF(color));
        let old_pen = SelectObject(dc, pen);
        let old_brush = SelectObject(dc, GetStockObject(NULL_BRUSH));
        let _ = Polygon(dc, &points);
        SelectObject(dc, old_brush);
        SelectObject(dc, old_pen);
        let _ = DeleteObject(pen);
    }
}

/// One-pixel horizontal rule.
pub fn hline(dc: HDC, left: i32, right: i32, y: i32, color: u32) {
    if right > left {
        fill(dc, rc(left, y, right, y + 1), color);
    }
}

/// One-pixel vertical rule.
pub fn vline(dc: HDC, x: i32, top: i32, bottom: i32, color: u32) {
    if bottom > top {
        fill(dc, rc(x, top, x + 1, bottom), color);
    }
}

/// Square outline, one pixel inside `rect`.
pub fn frame(dc: HDC, rect: RECT, color: u32) {
    hline(dc, rect.left, rect.right, rect.top, color);
    hline(dc, rect.left, rect.right, rect.bottom - 1, color);
    vline(dc, rect.left, rect.top, rect.bottom, color);
    vline(dc, rect.right - 1, rect.top, rect.bottom, color);
}

/// 45-degree hatch rising to the right. Quiet fill for disabled and empty
/// states; never a shadow.
pub fn hatch(dc: HDC, rect: RECT, color: u32, period: i32) {
    if rect.right <= rect.left || rect.bottom <= rect.top || period <= 1 {
        return;
    }
    unsafe {
        let saved = SaveDC(dc);
        if saved == 0 {
            return;
        }
        IntersectClipRect(dc, rect.left, rect.top, rect.right, rect.bottom);
        let pen = CreatePen(PS_SOLID, 1, COLORREF(color));
        let old = SelectObject(dc, pen);
        let span = rect.bottom - rect.top;
        let mut x = rect.left - span;
        while x < rect.right {
            let _ = MoveToEx(dc, x, rect.bottom, None);
            let _ = LineTo(dc, x + span, rect.top);
            x += period;
        }
        SelectObject(dc, old);
        let _ = DeleteObject(pen);
        let _ = RestoreDC(dc, saved);
    }
}

/// Tri-colour strip drawn across `width` pixels starting at `left`.
pub fn strip(dc: HDC, left: i32, width: i32, y: i32, height: i32) {
    if width <= 0 {
        return;
    }
    let third = width / 3;
    fill(dc, rc(left, y, left + third, y + height), STRIP_A);
    fill(dc, rc(left + third, y, left + third * 2, y + height), palette().accent);
    fill(dc, rc(left + third * 2, y, left + width, y + height), STRIP_C);
}

/// Segmented progress bar for work whose end is not known. A short run of lit
/// segments travels left to right and stops when the work is done.
pub fn segment_bar(dc: HDC, rect: RECT, phase: f32, lit: u32, unlit: u32) {
    const SEGMENTS: i32 = 24;
    let width = rect.right - rect.left;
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
        fill(dc, rc(x, rect.top, x + cell, rect.bottom), color);
    }
}

/// Small downward caret for buttons that open a menu.
pub fn caret(dc: HDC, x: i32, y: i32, size: i32, color: u32) {
    polygon(
        dc,
        &[
            POINT { x, y },
            POINT { x: x + size * 2, y },
            POINT {
                x: x + size,
                y: y + size,
            },
        ],
        color,
    );
}

/// Text width in pixels for the given face and size.
pub fn text_width(dc: HDC, label: &str, size: i32, face: Face) -> i32 {
    if label.is_empty() {
        return 0;
    }
    let units: Vec<u16> = label.encode_utf16().collect();
    let mut extent = SIZE::default();
    unsafe {
        let old = SelectObject(dc, font(size, face));
        let _ = GetTextExtentPoint32W(dc, &units, &mut extent);
        SelectObject(dc, old);
    }
    extent.cx
}

/// Single line, vertically centred, clipped with an ellipsis when too long.
pub fn type_line(
    dc: HDC,
    mut rect: RECT,
    label: &str,
    color: u32,
    size: i32,
    face: Face,
    align: DRAW_TEXT_FORMAT,
) {
    if label.is_empty() || rect.right <= rect.left || rect.bottom <= rect.top {
        return;
    }
    unsafe {
        let old = SelectObject(dc, font(size, face));
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, COLORREF(color));
        DrawTextW(
            dc,
            &mut label.encode_utf16().collect::<Vec<_>>(),
            &mut rect,
            align | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS,
        );
        SelectObject(dc, old);
    }
}

/// Multi-line text, top aligned, wrapped at the rectangle's width.
pub fn type_block(dc: HDC, mut rect: RECT, label: &str, color: u32, size: i32, face: Face) {
    if label.is_empty() || rect.right <= rect.left || rect.bottom <= rect.top {
        return;
    }
    unsafe {
        let old = SelectObject(dc, font(size, face));
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, COLORREF(color));
        DrawTextW(
            dc,
            &mut label.encode_utf16().collect::<Vec<_>>(),
            &mut rect,
            DT_LEFT | DT_TOP | DT_WORDBREAK | DT_NOPREFIX | DT_END_ELLIPSIS,
        );
        SelectObject(dc, old);
    }
}

/// Wide-tracked label, normally upper-case Latin. Drawn one character at a
/// time so the tracking is exact on every Windows version.
pub fn type_tracked(
    dc: HDC,
    rect: RECT,
    label: &str,
    color: u32,
    size: i32,
    face: Face,
    tracking: i32,
    align: DRAW_TEXT_FORMAT,
) {
    if label.is_empty() || rect.right <= rect.left || rect.bottom <= rect.top {
        return;
    }
    unsafe {
        let old = SelectObject(dc, font(size, face));
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, COLORREF(color));
        let chars: Vec<u16> = label.encode_utf16().collect();
        let mut widths = Vec::with_capacity(chars.len());
        let mut total = 0;
        for unit in &chars {
            let mut extent = SIZE::default();
            let _ = GetTextExtentPoint32W(dc, std::slice::from_ref(unit), &mut extent);
            widths.push(extent.cx);
            total += extent.cx;
        }
        total += tracking * chars.len().saturating_sub(1) as i32;
        let mut x = if align == DT_CENTER {
            rect.left + (rect.right - rect.left - total).max(0) / 2
        } else if align == DT_RIGHT {
            rect.right - total
        } else {
            rect.left
        };
        let bottom = rect.bottom;
        for (unit, width) in chars.iter().zip(&widths) {
            let mut one = [*unit];
            let mut cell = rc(x, rect.top, x + *width + tracking, bottom);
            DrawTextW(
                dc,
                &mut one,
                &mut cell,
                DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
            );
            x += width + tracking;
        }
        SelectObject(dc, old);
    }
}

/// Splits a string into runs by script. Latin and digits take the bundled
/// wide face; everything else takes the system Chinese sans. Returns the runs
/// and their measured widths.
fn script_runs(dc: HDC, label: &str, size: i32, latin: Face, cjk: Face) -> Vec<(String, i32, Face)> {
    let mut runs: Vec<(String, i32, Face)> = Vec::new();
    let mut current = String::new();
    let mut current_face: Option<Face> = None;
    for ch in label.chars() {
        let face = if ch.is_ascii() { latin } else { cjk };
        if current_face != Some(face) && !current.is_empty() {
            let width = text_width(dc, &current, size, current_face.unwrap());
            runs.push((std::mem::take(&mut current), width, current_face.unwrap()));
        }
        current_face = Some(face);
        current.push(ch);
    }
    if !current.is_empty() {
        let width = text_width(dc, &current, size, current_face.unwrap());
        runs.push((current, width, current_face.unwrap()));
    }
    runs
}

/// One line of mixed Latin and Chinese, vertically centred. Latin runs use
/// `latin`, Chinese runs use `cjk`, and `tracking` is added between Latin
/// characters. Clipped to `rect`.
pub fn type_mixed(
    dc: HDC,
    rect: RECT,
    label: &str,
    color: u32,
    size: i32,
    latin: Face,
    cjk: Face,
    tracking: i32,
    align: DRAW_TEXT_FORMAT,
) {
    if label.is_empty() || rect.right <= rect.left || rect.bottom <= rect.top {
        return;
    }
    let runs = script_runs(dc, label, size, latin, cjk);
    let total: i32 = runs.iter().map(|(_, width, _)| *width).sum();
    let mut x = if align == DT_CENTER {
        rect.left + (rect.right - rect.left - total).max(0) / 2
    } else if align == DT_RIGHT {
        rect.right - total
    } else {
        rect.left
    };
    unsafe {
        let saved = SaveDC(dc);
        if saved == 0 {
            return;
        }
        IntersectClipRect(dc, rect.left, rect.top, rect.right, rect.bottom);
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, COLORREF(color));
        for (text, width, face) in &runs {
            let old = SelectObject(dc, font(size, *face));
            if *face == latin && tracking != 0 {
                for unit in text.encode_utf16() {
                    let mut one = [unit];
                    let advance = {
                        let mut extent = SIZE::default();
                        let _ = GetTextExtentPoint32W(dc, &one, &mut extent);
                        extent.cx
                    };
                    let mut cell = rc(x, rect.top, x + advance + tracking, rect.bottom);
                    DrawTextW(
                        dc,
                        &mut one,
                        &mut cell,
                        DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
                    );
                    x += advance + tracking;
                }
            } else {
                let mut units: Vec<u16> = text.encode_utf16().collect();
                let mut cell = rc(x, rect.top, x + *width + tracking, rect.bottom);
                DrawTextW(
                    dc,
                    &mut units,
                    &mut cell,
                    DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
                );
                x += *width + tracking;
            }
            SelectObject(dc, old);
        }
        let _ = RestoreDC(dc, saved);
    }
}

/// A rectangle revealed from the left as `amount` goes from 0 to 1. The
/// content slides the last `travel` pixels into place.
pub fn reveal(dc: HDC, rect: RECT, amount: f32, travel: i32, draw: impl FnOnce()) {
    if amount <= 0.0 {
        return;
    }
    if amount >= 1.0 {
        draw();
        return;
    }
    let x = rect.left + ((rect.right - rect.left) as f32 * amount) as i32;
    unsafe {
        let saved = SaveDC(dc);
        if saved == 0 {
            return;
        }
        IntersectClipRect(dc, rect.left, rect.top, x, rect.bottom);
        let shift = ((1.0 - amount) * travel as f32) as i32;
        if shift != 0 {
            let _ = OffsetViewportOrgEx(dc, -shift, 0, None);
        }
        draw();
        let _ = RestoreDC(dc, saved);
    }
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
        }
    }
}
