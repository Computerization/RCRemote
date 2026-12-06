//! Windows clipboard snapshots and synchronized writes shared by the controller and host.

use crate::proto::{clipboard_rgba_len, CLIPBOARD_IMAGE_MAX_SIDE};
use image::{
    codecs::{bmp::BmpDecoder, png::PngDecoder},
    DynamicImage, ImageDecoder, Limits, RgbaImage,
};
use std::io::Cursor;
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
const CF_DIB: u32 = 8;
const CF_DIBV5: u32 = 17;
const MAX_CHARS: usize = 1_000_000;
const MAX_NATIVE_IMAGE_BYTES: usize = 40 * 1024 * 1024;
const DIB_V5_HEADER: usize = 124;

pub enum Snapshot {
    Text(String),
    Image(RgbaImage),
}

pub fn sequence_number() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

fn sync_format() -> u32 {
    static FORMAT: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    // Keep the marker used by earlier versions so they suppress synchronized changes too.
    *FORMAT.get_or_init(|| unsafe { RegisterClipboardFormatW(w!("RCRemote.SynchronizedText")) })
}

fn png_format() -> u32 {
    static FORMAT: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *FORMAT.get_or_init(|| unsafe { RegisterClipboardFormatW(w!("PNG")) })
}

pub fn get_text() -> Option<String> {
    match snapshot(false, false)?.1? {
        Snapshot::Text(text) => Some(text),
        Snapshot::Image(_) => None,
    }
}

/// Take the sequence and a copy of clipboard data under the same clipboard lock.
pub fn local_after(sequence: u32, images: bool) -> Option<(u32, Option<Snapshot>)> {
    if sequence == sequence_number() || sync_format() == 0 {
        return None;
    }
    snapshot(true, images)
}

fn snapshot(only_local: bool, images: bool) -> Option<(u32, Option<Snapshot>)> {
    let (sequence, text, image) = unsafe {
        OpenClipboard(None).ok()?;
        let synchronized = only_local && IsClipboardFormatAvailable(sync_format()).is_ok();
        let text = if synchronized {
            None
        } else {
            read_format(CF_UNICODETEXT, (MAX_CHARS + 1) * 2, |bytes| {
                let mut wide = Vec::new();
                for unit in bytes.chunks_exact(2).take(MAX_CHARS + 1) {
                    let ch = u16::from_le_bytes([unit[0], unit[1]]);
                    if ch == 0 {
                        return Some(String::from_utf16_lossy(&wide));
                    }
                    wide.push(ch);
                }
                None
            })
        };
        let image = if images && !synchronized && text.as_ref().is_none_or(String::is_empty) {
            [png_format(), CF_DIBV5, CF_DIB]
                .into_iter()
                .find_map(|format| {
                    read_format(format, MAX_NATIVE_IMAGE_BYTES, |bytes| {
                        let size = if format == png_format() {
                            png_dimensions(bytes)
                        } else {
                            dib_dimensions(bytes)
                        }?;
                        clipboard_rgba_len(size.0, size.1)?;
                        Some((format, bytes.to_vec()))
                    })
                })
        } else {
            None
        };
        let sequence = sequence_number();
        let _ = CloseClipboard();
        (sequence, text, image)
    };
    let value = image
        .and_then(|(format, bytes)| {
            if format == png_format() {
                decode_png(&bytes)
            } else {
                decode_dib(&bytes)
            }
        })
        .map(Snapshot::Image)
        .or_else(|| text.map(Snapshot::Text));
    Some((sequence, value))
}

/// The caller owns the open clipboard. The callback cannot retain the locked bytes.
unsafe fn read_format<T>(
    format: u32,
    max: usize,
    read: impl FnOnce(&[u8]) -> Option<T>,
) -> Option<T> {
    if format == 0 || IsClipboardFormatAvailable(format).is_err() {
        return None;
    }
    let handle = HGLOBAL(GetClipboardData(format).ok()?.0);
    let len = GlobalSize(handle);
    if len == 0 || len > max {
        return None;
    }
    let bytes = GlobalLock(handle).cast::<u8>();
    if bytes.is_null() {
        return None;
    }
    let value = read(std::slice::from_raw_parts(bytes, len));
    let _ = GlobalUnlock(handle);
    value
}

fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.get(..16)? != b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR" {
        return None;
    }
    Some((
        u32::from_be_bytes(bytes.get(16..20)?.try_into().ok()?),
        u32::from_be_bytes(bytes.get(20..24)?.try_into().ok()?),
    ))
}

fn dib_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    // DIB, DIBV4 and DIBV5 all carry signed dimensions at these offsets.
    if u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?) < 40 {
        return None;
    }
    let width = i32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?);
    let height = i32::from_le_bytes(bytes.get(8..12)?.try_into().ok()?);
    Some((width.try_into().ok()?, height.unsigned_abs()))
}

fn decode_png(bytes: &[u8]) -> Option<RgbaImage> {
    let (width, height) = png_dimensions(bytes)?;
    let rgba_len = clipboard_rgba_len(width, height)?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(CLIPBOARD_IMAGE_MAX_SIDE);
    limits.max_image_height = Some(CLIPBOARD_IMAGE_MAX_SIDE);
    limits.max_alloc = Some((rgba_len * 3 + 1024 * 1024) as u64);
    let decoder = PngDecoder::with_limits(Cursor::new(bytes), limits).ok()?;
    Some(DynamicImage::from_decoder(decoder).ok()?.into_rgba8())
}

fn decode_dib(bytes: &[u8]) -> Option<RgbaImage> {
    let (width, height) = dib_dimensions(bytes)?;
    clipboard_rgba_len(width, height)?;
    let header_len = u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?);
    let compression = u32::from_le_bytes(bytes.get(16..20)?.try_into().ok()?);
    let bmp;
    let decoder = if matches!(header_len, 108 | 124) && compression == 3 {
        // V4/V5 hold their bit masks in the header. An explicit pixel offset avoids
        // the decoder's implicit offset, which adds space for a second set of masks.
        let colors = u32::from_le_bytes(bytes.get(32..36)?.try_into().ok()?);
        let pixel_offset = 14u32
            .checked_add(header_len)?
            .checked_add(colors.checked_mul(4)?)?;
        if pixel_offset as usize >= bytes.len() + 14 {
            return None;
        }
        bmp = [
            b"BM".as_slice(),
            &((bytes.len() + 14) as u32).to_le_bytes(),
            &[0; 4],
            &pixel_offset.to_le_bytes(),
            bytes,
        ]
        .concat();
        BmpDecoder::new(Cursor::new(bmp.as_slice())).ok()?
    } else {
        BmpDecoder::new_without_file_header(Cursor::new(bytes)).ok()?
    };
    if decoder.dimensions() != (width, height) {
        return None;
    }
    Some(DynamicImage::from_decoder(decoder).ok()?.into_rgba8())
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
    let mut wide: Vec<u16> = text.encode_utf16().take(MAX_CHARS + 1).collect();
    if wide.len() > MAX_CHARS {
        return false;
    }
    wide.push(0);
    let bytes: Vec<_> = wide.into_iter().flat_map(u16::to_le_bytes).collect();
    write_format(CF_UNICODETEXT, &bytes, sync_sequence)
}

pub fn set_synchronized_image(image: &RgbaImage, sequence: u32) -> bool {
    if sequence != sequence_number() {
        return false;
    }
    encode_dib(image).is_some_and(|dib| write_format(CF_DIBV5, &dib, Some(sequence)))
}

fn encode_dib(image: &RgbaImage) -> Option<Vec<u8>> {
    let (width, height) = image.dimensions();
    let size = clipboard_rgba_len(width, height)?;
    let mut bytes = Vec::with_capacity(DIB_V5_HEADER + size);
    bytes.extend_from_slice(&(DIB_V5_HEADER as u32).to_le_bytes());
    bytes.extend_from_slice(&width.to_le_bytes());
    bytes.extend_from_slice(&height.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes()); // planes
    bytes.extend_from_slice(&32u16.to_le_bytes());
    bytes.extend_from_slice(&3u32.to_le_bytes()); // BI_BITFIELDS
    bytes.extend_from_slice(&(size as u32).to_le_bytes());
    bytes.resize(40, 0);
    for field in [
        0x00ff0000u32,
        0x0000ff00,
        0x000000ff,
        0xff000000,
        0x73524742,
    ] {
        bytes.extend_from_slice(&field.to_le_bytes()); // RGBA masks and sRGB
    }
    bytes.resize(108, 0);
    bytes.extend_from_slice(&4u32.to_le_bytes()); // LCS_GM_IMAGES
    bytes.resize(DIB_V5_HEADER, 0);
    // Bottom-up DIBs also paste into Windows programs that reject top-down DIBs.
    for row in image.as_raw().chunks_exact(width as usize * 4).rev() {
        for pixel in row.chunks_exact(4) {
            bytes.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
        }
    }
    Some(bytes)
}

fn write_format(format: u32, bytes: &[u8], sync_sequence: Option<u32>) -> bool {
    unsafe {
        // EmptyClipboard requires an owner window even on worker threads.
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
                let value = ClipboardMemory::new(bytes)?;
                let marker = if sync_sequence.is_some() {
                    let format = sync_format();
                    if format == 0 {
                        return None;
                    }
                    Some((format, ClipboardMemory::new(&[1])?))
                } else {
                    None
                };
                EmptyClipboard().ok()?;
                if let Some((format, marker)) = marker {
                    marker.transfer(format)?;
                }
                value.transfer(format)
            })();
            let _ = CloseClipboard();
            result
        })();
        let _ = DestroyWindow(owner);
        result.is_some()
    }
}

struct ClipboardMemory(HGLOBAL);

impl ClipboardMemory {
    unsafe fn new(bytes: &[u8]) -> Option<Self> {
        let memory = Self(GlobalAlloc(GMEM_MOVEABLE, bytes.len()).ok()?);
        let destination = GlobalLock(memory.0).cast::<u8>();
        if destination.is_null() {
            return None;
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), destination, bytes.len());
        let _ = GlobalUnlock(memory.0);
        Some(memory)
    }

    unsafe fn transfer(self, format: u32) -> Option<()> {
        SetClipboardData(format, HANDLE(self.0 .0)).ok()?;
        std::mem::forget(self);
        Some(())
    }
}

impl Drop for ClipboardMemory {
    fn drop(&mut self) {
        let _ = unsafe { GlobalFree(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{codecs::png::PngEncoder, ExtendedColorType, ImageEncoder};

    #[test]
    fn dib_v5_preserves_color_alpha_and_row_order() {
        let original = RgbaImage::from_raw(
            2,
            2,
            vec![
                255, 0, 0, 255, 0, 255, 0, 71, 0, 0, 255, 255, 27, 81, 16, 250,
            ],
        )
        .unwrap();
        let dib = encode_dib(&original).unwrap();
        assert_eq!(decode_dib(&dib), Some(original));
    }

    #[test]
    fn decodes_a_plain_windows_screenshot_dib() {
        let mut dib = vec![0; 40];
        dib[..4].copy_from_slice(&40u32.to_le_bytes());
        dib[4..8].copy_from_slice(&1i32.to_le_bytes());
        dib[8..12].copy_from_slice(&(-1i32).to_le_bytes());
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&24u16.to_le_bytes());
        dib.extend_from_slice(&[10, 70, 255, 0]); // BGR and row padding.
        let pixels = decode_dib(&dib).unwrap();
        assert_eq!(pixels.as_raw(), &[255, 70, 10, 255]);
        dib[8..12].copy_from_slice(&i32::MIN.to_le_bytes());
        assert!(decode_dib(&dib).is_none());
    }

    #[test]
    fn reads_native_png_and_rejects_an_oversized_header() {
        let original = RgbaImage::from_pixel(2, 2, image::Rgba([12, 130, 22, 200]));
        let mut png = Vec::new();
        PngEncoder::new(&mut png)
            .write_image(original.as_raw(), 2, 2, ExtendedColorType::Rgba8)
            .unwrap();
        assert_eq!(decode_png(&png), Some(original));
        png[16..20].copy_from_slice(&(CLIPBOARD_IMAGE_MAX_SIDE + 1).to_be_bytes());
        assert!(decode_png(&png).is_none());
    }
}
