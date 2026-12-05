//! 视觉主题与绘制基元
//!
//! 配色约定（白 / 黄 / 黑，不使用灰色小字）：
//!   * 背景    纯黑 #0E0E0E
//!   * 面板    近黑 #171717，描边 #2A2A2A
//!   * 主文字  纯白 #FFFFFF
//!   * 强调    亮黄 #FFD400
//!   * 悬停/激活 黄色底 + 黑字
//!
//! 所有说明文字一律不进界面，改成"?"角标 + 悬停浮层。

#![cfg(windows)]

use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;

// COLORREF = 0x00BBGGRR
pub const BG: u32 = 0x000E_0E0E;
pub const PANEL: u32 = 0x0017_1717;
pub const PANEL_HI: u32 = 0x0022_2222;
pub const LINE: u32 = 0x002A_2A2A;
pub const WHITE: u32 = 0x00FF_FFFF;
pub const YELLOW: u32 = 0x0000_D4FF; // RGB(255,212,0)
pub const YELLOW_DEEP: u32 = 0x0000_A8C8; // RGB(200,168,0)
pub const BLACK: u32 = 0x0000_0000;
pub const DANGER: u32 = 0x0033_33FF; // RGB(255,51,51) 仅用于错误

pub fn solid(color: u32) -> HBRUSH {
    unsafe { CreateSolidBrush(COLORREF(color)) }
}

pub fn fill(hdc: HDC, r: RECT, color: u32) {
    unsafe {
        let b = solid(color);
        FillRect(hdc, &r, b);
        let _ = DeleteObject(b);
    }
}

pub fn stroke(hdc: HDC, r: RECT, color: u32, width: i32) {
    unsafe {
        let b = solid(color);
        FrameRect(hdc, &r, b);
        let _ = DeleteObject(b);
    }
    if width > 1 {
        let inner = RECT {
            left: r.left + 1,
            top: r.top + 1,
            right: r.right - 1,
            bottom: r.bottom - 1,
        };
        stroke(hdc, inner, color, width - 1);
    }
}

pub fn round_rect(hdc: HDC, r: RECT, radius: i32, fill_color: u32, border: Option<u32>) {
    unsafe {
        let b = solid(fill_color);
        let pen_color = border.unwrap_or(fill_color);
        let pen = CreatePen(PS_SOLID, 1, COLORREF(pen_color));
        let old_b = SelectObject(hdc, b);
        let old_p = SelectObject(hdc, pen);
        let _ = RoundRect(hdc, r.left, r.top, r.right, r.bottom, radius, radius);
        SelectObject(hdc, old_b);
        SelectObject(hdc, old_p);
        let _ = DeleteObject(b);
        let _ = DeleteObject(pen);
    }
}

/// 画一段文字；返回实际占用宽度
pub fn text(
    hdc: HDC,
    s: &str,
    x: i32,
    y: i32,
    color: u32,
    size: i32,
    bold: bool,
) -> i32 {
    text_limit(hdc, s, x, y, color, size, bold, i32::MAX)
}

/// 带最大宽度的文字（超出不换行，直接裁掉）
pub fn text_limit(
    hdc: HDC,
    s: &str,
    x: i32,
    y: i32,
    color: u32,
    size: i32,
    bold: bool,
    max_w: i32,
) -> i32 {
    unsafe {
        let font = CreateFontW(
            size,
            0,
            0,
            0,
            if bold { FW_SEMIBOLD.0 as i32 } else { FW_NORMAL.0 as i32 },
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_TT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            CLEARTYPE_QUALITY.0 as u32,
            (DEFAULT_PITCH.0 | (FF_DONTCARE.0 << 4)) as u32,
            w!("Microsoft YaHei UI"),
        );
        let old = SelectObject(hdc, font);
        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, COLORREF(color));
        let mut r = RECT {
            left: x,
            top: y,
            right: if max_w == i32::MAX { x + 8000 } else { x + max_w },
            bottom: y + size + 14,
        };
        let mut wide: Vec<u16> = s.encode_utf16().collect();
        let mut base = DT_LEFT | DT_SINGLELINE | DT_NOPREFIX;
        if max_w != i32::MAX {
            base |= DT_END_ELLIPSIS;
        }
        DrawTextW(hdc, &mut wide, &mut r, base);
        SelectObject(hdc, old);
        let _ = DeleteObject(font);
        measure(hdc, s, size, bold)
    }
}

/// 测量文本宽度
pub fn measure(hdc: HDC, s: &str, size: i32, bold: bool) -> i32 {
    unsafe {
        let font = CreateFontW(
            size,
            0,
            0,
            0,
            if bold { FW_SEMIBOLD.0 as i32 } else { FW_NORMAL.0 as i32 },
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_TT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            CLEARTYPE_QUALITY.0 as u32,
            (DEFAULT_PITCH.0 | (FF_DONTCARE.0 << 4)) as u32,
            w!("Microsoft YaHei UI"),
        );
        let old = SelectObject(hdc, font);
        let mut wide: Vec<u16> = s.encode_utf16().collect();
        let mut sz = SIZE::default();
        let _ = GetTextExtentPoint32W(hdc, &wide, &mut sz);
        let _ = &mut wide;
        SelectObject(hdc, old);
        let _ = DeleteObject(font);
        sz.cx
    }
}

pub fn center_text(hdc: HDC, s: &str, r: RECT, color: u32, size: i32, bold: bool) {
    unsafe {
        let font = CreateFontW(
            size,
            0,
            0,
            0,
            if bold { FW_SEMIBOLD.0 as i32 } else { FW_NORMAL.0 as i32 },
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_TT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            CLEARTYPE_QUALITY.0 as u32,
            (DEFAULT_PITCH.0 | (FF_DONTCARE.0 << 4)) as u32,
            w!("Microsoft YaHei UI"),
        );
        let old = SelectObject(hdc, font);
        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, COLORREF(color));
        let mut wide: Vec<u16> = s.encode_utf16().collect();
        let mut rr = r;
        DrawTextW(hdc, &mut wide, &mut rr, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
        SelectObject(hdc, old);
        let _ = DeleteObject(font);
    }
}

/// 画一个 "?" 圆角角标，返回它占用的矩形（供命中检测）
pub fn help_badge(hdc: HDC, x: i32, y: i32, size: i32, active: bool) -> RECT {
    let r = RECT {
        left: x,
        top: y,
        right: x + size,
        bottom: y + size,
    };
    if active {
        round_rect(hdc, r, size, YELLOW, None);
        center_text(hdc, "?", r, BLACK, size - 6, true);
    } else {
        round_rect(hdc, r, size, PANEL_HI, Some(LINE));
        center_text(hdc, "?", r, YELLOW, size - 6, true);
    }
    r
}

/// 悬停浮层：黑底 + 黄边 + 白字，自动避开窗口边界
pub fn tooltip(hdc: HDC, text: &str, anchor: (i32, i32), client: RECT) {
    let pad = 10;
    let size = 14;
    let tw = measure(hdc, text, size, false);
    let mut w = tw + pad * 2;
    let h = size + pad * 2 - 2;
    let max_w = (client.right - client.left) - 24;
    if w > max_w {
        w = max_w;
    }
    let mut x = anchor.0;
    let mut y = anchor.1;
    if x + w > client.right - 8 {
        x = client.right - 8 - w;
    }
    if x < 8 {
        x = 8;
    }
    if y + h > client.bottom - 8 {
        y = anchor.1 - h - 26;
    }
    if y < 8 {
        y = 8;
    }
    let r = RECT {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    };
    round_rect(hdc, r, 8, BLACK, Some(YELLOW));
    text_limit(hdc, text, x + pad, y + pad - 4, WHITE, size, false, w - pad * 2);
}

pub fn rc(l: i32, t: i32, r: i32, b: i32) -> RECT {
    RECT {
        left: l,
        top: t,
        right: r,
        bottom: b,
    }
}

pub fn inside(r: &RECT, p: (i32, i32)) -> bool {
    p.0 >= r.left && p.0 < r.right && p.1 >= r.top && p.1 < r.bottom
}
