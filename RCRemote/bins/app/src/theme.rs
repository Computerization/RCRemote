//! Palette and GDI primitives for the remote console.

use std::cell::RefCell;
use std::collections::HashMap;
use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;

const fn rgb(r: u32, g: u32, b: u32) -> u32 {
    r | (g << 8) | (b << 16)
}

pub const PAPER: u32 = rgb(244, 243, 236);
pub const WHITE: u32 = rgb(255, 255, 250);
pub const INK: u32 = rgb(23, 24, 22);
pub const DECK: u32 = rgb(36, 37, 33);
pub const MUTED: u32 = rgb(83, 86, 75);
pub const SILVER: u32 = rgb(188, 191, 172);
pub const RULE: u32 = rgb(193, 194, 181);
pub const ACCENT: u32 = rgb(231, 249, 41);
pub const CANVAS: u32 = rgb(8, 9, 8);

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
pub enum Face {
    Label,
    Body,
    Bold,
    Display,
    Mono,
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
                let family = match face {
                    Face::Mono => w!("Consolas"),
                    Face::Label | Face::Display => w!("Bahnschrift"),
                    Face::Body | Face::Bold => w!("Microsoft YaHei UI"),
                };
                let weight = match face {
                    Face::Display | Face::Bold => 700,
                    Face::Label => 600,
                    _ => 400,
                };
                let width = if matches!(face, Face::Display | Face::Label) {
                    size * 3 / 5
                } else {
                    0
                };
                CreateFontW(
                    -size,
                    width,
                    0,
                    0,
                    weight,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET.0 as u32,
                    OUT_TT_PRECIS.0 as u32,
                    CLIP_DEFAULT_PRECIS.0 as u32,
                    CLEARTYPE_QUALITY.0 as u32,
                    0,
                    family,
                )
            })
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

pub fn fill(dc: HDC, rect: RECT, color: u32) {
    unsafe {
        let brush = CreateSolidBrush(COLORREF(color));
        FillRect(dc, &rect, brush);
        let _ = DeleteObject(brush);
    }
}

pub fn type_line(
    dc: HDC,
    mut rect: RECT,
    label: &str,
    color: u32,
    size: i32,
    face: Face,
    align: DRAW_TEXT_FORMAT,
) {
    if rect.right <= rect.left || rect.bottom <= rect.top {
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

pub fn clipped_corner(dc: HDC, rect: RECT, cut: i32, color: u32) {
    let points = [
        POINT {
            x: rect.left,
            y: rect.top,
        },
        POINT {
            x: rect.right - cut,
            y: rect.top,
        },
        POINT {
            x: rect.right,
            y: rect.top + cut,
        },
        POINT {
            x: rect.right,
            y: rect.bottom,
        },
        POINT {
            x: rect.left,
            y: rect.bottom,
        },
    ];
    unsafe {
        let brush = CreateSolidBrush(COLORREF(color));
        let old_brush = SelectObject(dc, brush);
        let old_pen = SelectObject(dc, GetStockObject(NULL_PEN));
        let _ = Polygon(dc, &points);
        SelectObject(dc, old_pen);
        SelectObject(dc, old_brush);
        let _ = DeleteObject(brush);
    }
}

pub fn hatch(dc: HDC, rect: RECT, foreground: u32, background: u32) {
    unsafe {
        let brush = CreateHatchBrush(HS_BDIAGONAL, COLORREF(foreground));
        let old = SetBkColor(dc, COLORREF(background));
        let mode = SetBkMode(dc, OPAQUE);
        FillRect(dc, &rect, brush);
        SetBkMode(dc, BACKGROUND_MODE(mode as u32));
        SetBkColor(dc, old);
        let _ = DeleteObject(brush);
    }
}
