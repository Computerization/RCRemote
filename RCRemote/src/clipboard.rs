//! Windows 文本剪贴板；主控和被控共用。

use windows::core::w;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
};

const CF_UNICODETEXT: u32 = 13;
const MAX_CHARS: usize = 1_000_000;

pub fn get_text() -> Option<String> {
    unsafe {
        OpenClipboard(None).ok()?;
        let text = (|| {
            let h = HGLOBAL(GetClipboardData(CF_UNICODETEXT).ok()?.0);
            let count = (GlobalSize(h) / 2).min(MAX_CHARS + 1);
            let p = GlobalLock(h) as *const u16;
            if p.is_null() {
                return None;
            }
            let slice = std::slice::from_raw_parts(p, count);
            let text = slice
                .iter()
                .position(|&c| c == 0)
                .map(|end| String::from_utf16_lossy(&slice[..end]));
            let _ = GlobalUnlock(h);
            text
        })();
        let _ = CloseClipboard();
        text
    }
}

pub fn set_text(text: &str) -> bool {
    if text.len() > MAX_CHARS * 4 || text.contains('\0') {
        return false;
    }
    let wide: Vec<u16> = text.encode_utf16().take(MAX_CHARS + 1).collect();
    if wide.len() > MAX_CHARS {
        return false;
    }
    let wide: Vec<u16> = wide.into_iter().chain(std::iter::once(0)).collect();
    unsafe {
        // EmptyClipboard 后需要非空的所有者窗口，后台线程同样适用。
        let Ok(owner) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!(""),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            None,
            None,
            None,
        ) else {
            return false;
        };
        let result = (|| {
            OpenClipboard(owner).ok()?;
            let result = (|| {
                let h = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2).ok()?;
                let p = GlobalLock(h) as *mut u16;
                if p.is_null() {
                    let _ = GlobalFree(h);
                    return None;
                }
                std::ptr::copy_nonoverlapping(wide.as_ptr(), p, wide.len());
                let _ = GlobalUnlock(h);
                let result = EmptyClipboard()
                    .and_then(|_| SetClipboardData(CF_UNICODETEXT, HANDLE(h.0)).map(|_| ()));
                if result.is_err() {
                    let _ = GlobalFree(h);
                }
                result.ok()
            })();
            let _ = CloseClipboard();
            result
        })();
        let _ = DestroyWindow(owner);
        result.is_some()
    }
}
