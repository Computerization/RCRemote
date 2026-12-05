//! Windows 文本剪贴板；主控和被控共用。

use windows::core::w;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
};

const CF_UNICODETEXT: u32 = 13;
const MAX_CHARS: usize = 1_000_000;

pub fn sequence_number() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

fn sync_format() -> u32 {
    static FORMAT: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *FORMAT.get_or_init(|| unsafe { RegisterClipboardFormatW(w!("RCRemote.SynchronizedText")) })
}

pub fn get_text() -> Option<String> {
    snapshot(false)?.1
}

/// Snapshot the sequence and contents within the same clipboard lock.
pub fn local_text_after(sequence: u32) -> Option<(u32, Option<String>)> {
    if sequence == sequence_number() || sync_format() == 0 {
        return None;
    }
    snapshot(true)
}

fn snapshot(only_local: bool) -> Option<(u32, Option<String>)> {
    unsafe {
        OpenClipboard(None).ok()?;
        let sequence = sequence_number();
        let text = (|| {
            if only_local && IsClipboardFormatAvailable(sync_format()).is_ok() {
                return None;
            }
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
        Some((sequence, text))
    }
}

pub fn set_text(text: &str) -> bool {
    write_text(text, None)
}

pub fn set_synchronized_text(text: &str, sequence: u32) -> bool {
    write_text(text, Some(sequence))
}

fn write_text(text: &str, sync_sequence: Option<u32>) -> bool {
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
                if sync_sequence.is_some_and(|sequence| sequence != sequence_number()) {
                    return None;
                }
                let h = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2).ok()?;
                let p = GlobalLock(h) as *mut u16;
                if p.is_null() {
                    let _ = GlobalFree(h);
                    return None;
                }
                std::ptr::copy_nonoverlapping(wide.as_ptr(), p, wide.len());
                let _ = GlobalUnlock(h);
                let marker = if sync_sequence.is_some() {
                    let format = sync_format();
                    let allocation = (format != 0)
                        .then(|| GlobalAlloc(GMEM_MOVEABLE, 1).ok())
                        .flatten();
                    match allocation {
                        Some(marker) => Some((format, marker)),
                        None => {
                            let _ = GlobalFree(h);
                            return None;
                        }
                    }
                } else {
                    None
                };

                if EmptyClipboard().is_err() {
                    let _ = GlobalFree(h);
                    if let Some((_, marker)) = marker {
                        let _ = GlobalFree(marker);
                    }
                    return None;
                }
                if let Some((format, marker)) = marker {
                    if SetClipboardData(format, HANDLE(marker.0)).is_err() {
                        let _ = GlobalFree(marker);
                        let _ = GlobalFree(h);
                        return None;
                    }
                }
                if SetClipboardData(CF_UNICODETEXT, HANDLE(h.0)).is_err() {
                    let _ = GlobalFree(h);
                    return None;
                }
                Some(())
            })();
            let _ = CloseClipboard();
            result
        })();
        let _ = DestroyWindow(owner);
        result.is_some()
    }
}
