//! Windows clipboard snapshots and synchronized writes shared by the controller and host.

use crate::proto::{clipboard_rgba_len, CLIPBOARD_IMAGE_MAX_SIDE};
use image::{
    codecs::{
        bmp::BmpDecoder,
        png::{PngDecoder, PngEncoder},
    },
    DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder, Limits, RgbaImage,
};
use std::io::Cursor;
use std::path::PathBuf;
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

mod drop_files;

const CF_UNICODETEXT: u32 = 13;
const CF_DIB: u32 = 8;
const CF_HDROP: u32 = 15;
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Format {
    Png,
    MimePng,
    DibV5,
    Dib,
    Bmp,
    MimeBmp,
    Text,
    FileDrop,
    PreferredDropEffect,
}

impl Format {
    fn id(self) -> u32 {
        static MIME_PNG: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
        static BMP: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
        static MIME_BMP: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
        static DROP_EFFECT: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
        match self {
            Self::Png => png_format(),
            Self::MimePng => {
                *MIME_PNG.get_or_init(|| unsafe { RegisterClipboardFormatW(w!("image/png")) })
            }
            Self::DibV5 => CF_DIBV5,
            Self::Dib => CF_DIB,
            Self::Bmp => *BMP.get_or_init(|| unsafe { RegisterClipboardFormatW(w!("BMP")) }),
            Self::MimeBmp => {
                *MIME_BMP.get_or_init(|| unsafe { RegisterClipboardFormatW(w!("image/bmp")) })
            }
            Self::Text => CF_UNICODETEXT,
            Self::FileDrop => CF_HDROP,
            Self::PreferredDropEffect => *DROP_EFFECT
                .get_or_init(|| unsafe { RegisterClipboardFormatW(w!("Preferred DropEffect")) }),
        }
    }

    fn decode(self, bytes: &[u8]) -> Option<Snapshot> {
        let image = match self {
            Self::Png | Self::MimePng => decode_png(bytes),
            Self::Dib | Self::DibV5 => decode_dib(bytes),
            Self::Bmp | Self::MimeBmp if bytes.starts_with(b"BM") => {
                let (width, height) = dib_dimensions(bytes.get(14..)?)?;
                clipboard_rgba_len(width, height)?;
                let decoder = BmpDecoder::new(Cursor::new(bytes)).ok()?;
                if decoder.dimensions() != (width, height) {
                    return None;
                }
                Some(DynamicImage::from_decoder(decoder).ok()?.into_rgba8())
            }
            Self::Bmp | Self::MimeBmp => decode_dib(bytes),
            Self::Text => {
                let mut wide = Vec::new();
                for unit in bytes.chunks_exact(2).take(MAX_CHARS + 1) {
                    let ch = u16::from_le_bytes([unit[0], unit[1]]);
                    if ch == 0 {
                        return Some(Snapshot::Text(String::from_utf16_lossy(&wide)));
                    }
                    wide.push(ch);
                }
                return None;
            }
            Self::FileDrop | Self::PreferredDropEffect => return None,
        };
        image.map(Snapshot::Image)
    }
}

enum NativeData {
    Absent,
    Unrendered,
    Bytes(Vec<u8>),
}

const IMAGE_FORMATS: [Format; 6] = [
    Format::Png,
    Format::MimePng,
    Format::DibV5,
    Format::Dib,
    Format::Bmp,
    Format::MimeBmp,
];

/// None means "retry", Some(None) means "this generation has nothing to forward".
fn select_snapshot(
    images: bool,
    mut read: impl FnMut(Format) -> Option<NativeData>,
) -> Option<Option<Snapshot>> {
    let mut retry = false;
    if images {
        for format in IMAGE_FORMATS {
            match read(format)? {
                NativeData::Bytes(bytes) => {
                    if let Some(image) = format.decode(&bytes) {
                        return Some(Some(image));
                    }
                }
                NativeData::Unrendered => retry = true,
                NativeData::Absent => {}
            }
        }
        if retry {
            return None;
        }
    }
    match read(Format::Text)? {
        NativeData::Bytes(bytes) => Some(Format::Text.decode(&bytes)),
        NativeData::Absent => Some(None),
        NativeData::Unrendered => None,
    }
}

pub fn get_text() -> Option<String> {
    match snapshot(None, None, false, false)?.1? {
        Snapshot::Text(text) => Some(text),
        Snapshot::Image(_) => None,
    }
}

pub fn local_after(sequence: u32, images: bool) -> Option<(u32, Option<Snapshot>)> {
    local_snapshot(Some(sequence), images)
}

pub fn local_snapshot(since: Option<u32>, images: bool) -> Option<(u32, Option<Snapshot>)> {
    if sync_format() == 0 || since == Some(sequence_number()) {
        return None;
    }
    snapshot(since, None, true, images)
}

/// Explicit pastes include synchronized content, including copies from another device.
pub fn paste_snapshot(expected: u32, images: bool) -> Option<(u32, Option<Snapshot>)> {
    snapshot(None, Some(expected), false, images)
}

/// Observes the native file list for exactly `expected`. `None` means retry
/// because the clipboard is busy, the sequence changed, or the format has yet
/// to render. `Some(None)` means the generation has no usable file list,
/// including synchronized content skipped when `only_local` is true.
pub fn observe_file_paths(expected: u32, only_local: bool) -> Option<Option<Vec<PathBuf>>> {
    let clipboard = OpenRead::open()?;
    if sequence_number() != expected {
        return None;
    }
    let skip = only_local && {
        let marker = sync_format();
        marker == 0 || unsafe { IsClipboardFormatAvailable(marker).is_ok() }
    };
    let data = if skip {
        NativeData::Absent
    } else {
        unsafe { read_format(CF_HDROP, drop_files::MAX_BYTES) }
    };
    // A delayed render may have advanced the sequence inside GetClipboardData.
    if sequence_number() != expected {
        return None;
    }
    drop(clipboard);
    let paths = decode_file_observation(data)?;
    (sequence_number() == expected).then_some(paths)
}

fn decode_file_observation(data: NativeData) -> Option<Option<Vec<PathBuf>>> {
    match data {
        NativeData::Unrendered => None,
        NativeData::Absent => Some(None),
        NativeData::Bytes(bytes) => Some(drop_files::decode(&bytes)),
    }
}

struct OpenRead;

impl OpenRead {
    fn open() -> Option<Self> {
        unsafe { OpenClipboard(None).ok()? };
        Some(Self)
    }
}

impl Drop for OpenRead {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

fn snapshot(
    since: Option<u32>,
    expected: Option<u32>,
    only_local: bool,
    images: bool,
) -> Option<(u32, Option<Snapshot>)> {
    let lock = OpenRead::open()?;
    let mut generation = sequence_number();
    if since == Some(generation) || expected.is_some_and(|wanted| wanted != generation) {
        return None;
    }
    if only_local && unsafe { IsClipboardFormatAvailable(sync_format()).is_ok() } {
        return Some((generation, None));
    }
    drop(lock);
    let value = select_snapshot(images, |format| {
        let _lock = OpenRead::open()?;
        if generation != sequence_number() {
            return None;
        }
        let max = if format == Format::Text {
            (MAX_CHARS + 1) * 2
        } else {
            MAX_NATIVE_IMAGE_BYTES
        };
        let data = unsafe { read_format(format.id(), max) };
        // GetClipboardData may have asked the owner to render a delayed format.
        generation = sequence_number();
        Some(data)
    })?;
    // Decoding happens outside the clipboard lock. Discard obsolete snapshots.
    (sequence_number() == generation).then_some((generation, value))
}

/// CF_BITMAP itself is a GDI handle. Windows synthesizes CF_DIB for it.
unsafe fn read_format(format: u32, max: usize) -> NativeData {
    if format == 0 || IsClipboardFormatAvailable(format).is_err() {
        return NativeData::Absent;
    }
    let Ok(handle) = GetClipboardData(format) else {
        return NativeData::Unrendered;
    };
    let handle = HGLOBAL(handle.0);
    let len = GlobalSize(handle);
    if len > max {
        return NativeData::Absent;
    }
    if len == 0 {
        return NativeData::Unrendered;
    }
    let bytes = GlobalLock(handle).cast::<u8>();
    if bytes.is_null() {
        return NativeData::Unrendered;
    }
    let data = std::slice::from_raw_parts(bytes, len).to_vec();
    let _ = GlobalUnlock(handle);
    NativeData::Bytes(data)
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

/// Prepared once per incoming update. A busy clipboard can be retried without
/// re-encoding the screenshot while another application holds the lock.
pub struct PreparedClipboard(Vec<(Format, Vec<u8>)>);

pub enum WriteError {
    Busy,
    Stale,
    Failed,
}

/// The native revision and unique marker of a published clipboard write.
#[derive(Clone)]
pub struct WriteReceipt {
    sequence: u32,
    marker: [u8; 24],
}

impl WriteReceipt {
    /// None means the clipboard is busy. Check the sequence and marker under
    /// the same lock because another writer may have won just after CloseClipboard.
    pub fn is_current(&self) -> Option<bool> {
        let _guard = OpenRead::open()?;
        if sequence_number() != self.sequence {
            return Some(false);
        }
        match unsafe { read_format(sync_format(), 64) } {
            NativeData::Bytes(bytes) => Some(bytes.starts_with(&self.marker)),
            NativeData::Absent => Some(false),
            NativeData::Unrendered => None,
        }
    }
}

impl PreparedClipboard {
    pub fn text(text: &str) -> Option<Self> {
        if text.len() > MAX_CHARS * 4 || text.contains('\0') {
            return None;
        }
        let mut wide: Vec<u16> = text.encode_utf16().take(MAX_CHARS + 1).collect();
        if wide.len() > MAX_CHARS {
            return None;
        }
        wide.push(0);
        Some(Self(vec![(
            Format::Text,
            wide.into_iter().flat_map(u16::to_le_bytes).collect(),
        )]))
    }

    pub fn image(image: &RgbaImage) -> Option<Self> {
        let v5 = encode_dib(image)?;
        let mut formats = vec![(Format::DibV5, v5), (Format::Dib, encode_rgb_dib(image))];
        let mut png = Vec::new();
        if PngEncoder::new(&mut png)
            .write_image(
                image.as_raw(),
                image.width(),
                image.height(),
                ExtendedColorType::Rgba8,
            )
            .is_ok()
        {
            formats.push((Format::Png, png));
        }
        Some(Self(formats))
    }

    pub fn write_synchronized(&self, sequence: u32) -> bool {
        self.write_revision(sequence, 0).is_ok()
    }
}

pub fn set_text(text: &str) -> bool {
    PreparedClipboard::text(text).is_some_and(|data| data.write(None).is_ok())
}

pub fn set_synchronized_text(text: &str, sequence: u32) -> bool {
    PreparedClipboard::text(text).is_some_and(|data| data.write_synchronized(sequence))
}

pub fn set_synchronized_image(image: &RgbaImage, sequence: u32) -> bool {
    sequence == sequence_number()
        && PreparedClipboard::image(image).is_some_and(|data| data.write_synchronized(sequence))
}

/// Publishes a native file list if the clipboard still has revision `expected`.
/// Accepts 1 to 16,384 absolute paths and up to 8 MiB of encoded data.
pub fn set_synchronized_files(
    paths: &[PathBuf],
    expected: u32,
    source: u64,
) -> Result<WriteReceipt, WriteError> {
    let bytes = drop_files::encode(paths).ok_or(WriteError::Failed)?;
    const COPY: u32 = 1; // DROPEFFECT_COPY
    PreparedClipboard(vec![
        (Format::FileDrop, bytes),
        (Format::PreferredDropEffect, COPY.to_le_bytes().to_vec()),
    ]).write_revision(expected, source)
}

// Plain bottom-up 24-bit BGR for applications that only accept classic CF_DIB.
// PNG and DIBV5 retain alpha. Composite onto white for the opaque fallback.
fn encode_rgb_dib(image: &RgbaImage) -> Vec<u8> {
    let (w, h) = image.dimensions();
    let stride = (w as usize * 3 + 3) & !3;
    let size = stride * h as usize;
    let mut bytes = vec![0; 40 + size];
    bytes[..4].copy_from_slice(&40u32.to_le_bytes());
    bytes[4..8].copy_from_slice(&w.to_le_bytes());
    bytes[8..12].copy_from_slice(&h.to_le_bytes());
    bytes[12..14].copy_from_slice(&1u16.to_le_bytes());
    bytes[14..16].copy_from_slice(&24u16.to_le_bytes());
    bytes[20..24].copy_from_slice(&(size as u32).to_le_bytes());
    for (src, dst) in image.rows().rev().zip(bytes[40..].chunks_exact_mut(stride)) {
        for (pixel, bgr) in src.zip(dst.chunks_exact_mut(3)) {
            let [r, g, b, a] = pixel.0;
            for (out, channel) in bgr.iter_mut().zip([b, g, r]) {
                *out = (255 - ((255 - u32::from(channel)) * u32::from(a) + 127) / 255) as u8;
            }
        }
    }
    bytes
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

impl PreparedClipboard {
    /// CloseClipboard can notify listeners that immediately open the clipboard.
    /// Record the completed write without reopening it. Paste verifies the receipt.
    pub fn write_revision(&self, expected: u32, source: u64) -> Result<WriteReceipt, WriteError> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SERIAL: AtomicU64 = AtomicU64::new(1);
        let mut marker = [0u8; 24];
        marker[..8].copy_from_slice(&u64::from(std::process::id()).to_le_bytes());
        marker[8..16].copy_from_slice(&source.to_le_bytes());
        marker[16..].copy_from_slice(&SERIAL.fetch_add(1, Ordering::Relaxed).to_le_bytes());
        let sequence = self.write(Some((expected, &marker)))?;
        Ok(WriteReceipt { sequence, marker })
    }

    fn write(&self, sync: Option<(u32, &[u8])>) -> Result<u32, WriteError> {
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
                return Err(WriteError::Failed);
            };
            let result = (|| {
                OpenClipboard(owner).map_err(|_| WriteError::Busy)?;
                let result = (|| {
                    if sync.is_some_and(|(sequence, _)| sequence != sequence_number()) {
                        return Err(WriteError::Stale);
                    }
                    let values = self
                        .0
                        .iter()
                        .filter_map(|(format, bytes)| {
                            let format = format.id();
                            if format == 0 {
                                return None;
                            }
                            Some((format, ClipboardMemory::new(bytes)?))
                        })
                        .collect::<Vec<_>>();
                    let files = self.0.iter().any(|(format, _)| *format == Format::FileDrop);
                    if values.is_empty()
                        || (files && !values.iter().any(|(format, _)| *format == CF_HDROP))
                    {
                        return Err(WriteError::Failed);
                    }
                    let marker = if let Some((_, stamp)) = sync {
                        let format = sync_format();
                        if format == 0 {
                            return Err(WriteError::Failed);
                        }
                        let memory = ClipboardMemory::new(stamp).ok_or(WriteError::Failed)?;
                        Some((format, memory))
                    } else {
                        None
                    };
                    EmptyClipboard().map_err(|_| WriteError::Failed)?;
                    if let Some((format, marker)) = marker {
                        marker.transfer(format).ok_or(WriteError::Failed)?;
                    }
                    let mut published = false;
                    for (format, value) in values {
                        let written = value.transfer(format).is_some();
                        if format == CF_HDROP && !written {
                            return Err(WriteError::Failed);
                        }
                        published |= written;
                    }
                    published.then_some(()).ok_or(WriteError::Failed)
                })();
                let closed = CloseClipboard();
                result?;
                closed.map_err(|_| WriteError::Failed)
            })();
            let _ = DestroyWindow(owner);
            result.map(|()| sequence_number())
        }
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
    fn file_observation_retries_unrendered_data_and_resolves_absent_or_invalid_data() {
        assert_eq!(decode_file_observation(NativeData::Unrendered), None);
        assert_eq!(decode_file_observation(NativeData::Absent), Some(None));
        assert_eq!(
            decode_file_observation(NativeData::Bytes(vec![0])),
            Some(None)
        );
        let paths = vec![PathBuf::from(r"C:\file.txt")];
        let bytes = drop_files::encode(&paths).unwrap();
        assert_eq!(
            decode_file_observation(NativeData::Bytes(bytes)),
            Some(Some(paths))
        );
    }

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

    fn mixed_image(formats: impl FnMut(Format) -> Option<NativeData>) -> Option<RgbaImage> {
        match select_snapshot(true, formats)?? {
            Snapshot::Image(image) => Some(image),
            Snapshot::Text(_) => None,
        }
    }

    #[test]
    fn corrupted_preferred_png_falls_back_to_dib_before_caption_text() {
        let image = RgbaImage::from_pixel(3, 2, image::Rgba([17, 81, 255, 255]));
        let formats = PreparedClipboard::image(&image).unwrap();
        let png = &formats.0.iter().find(|f| f.0 == Format::Png).unwrap().1;
        assert_eq!(decode_png(png), Some(image.clone()));
        let truncated = png[..24].to_vec(); // valid dimensions, invalid pixel stream
        let result = mixed_image(|format| {
            Some(match format {
                Format::Png => NativeData::Bytes(truncated.clone()),
                Format::DibV5 => NativeData::Unrendered,
                Format::Dib => NativeData::Bytes(encode_rgb_dib(&image)),
                Format::Text => panic!("must not prefer the screenshot caption"),
                _ => NativeData::Absent,
            })
        });
        assert_eq!(result, Some(image));
    }

    #[test]
    fn delayed_image_does_not_consume_generation_or_send_incidental_text() {
        assert!(select_snapshot(true, |format| Some(match format {
            Format::Png => NativeData::Unrendered,
            Format::Text => panic!("delayed screenshot still pending"),
            _ => NativeData::Absent,
        }))
        .is_none());
        assert!(matches!(
            select_snapshot(true, |_| Some(NativeData::Absent)),
            Some(None)
        ));
    }

    #[test]
    fn registered_bmp_and_legacy_destination_keep_padding_orientation_and_colors() {
        let image = RgbaImage::from_fn(3, 2, |x, y| image::Rgba([x as u8, y as u8, 65, 255]));
        let dib = encode_rgb_dib(&image);
        assert_eq!(dib.len(), 40 + 12 * 2);
        let mut bmp = b"BM".to_vec();
        bmp.extend_from_slice(&((14 + dib.len()) as u32).to_le_bytes());
        bmp.extend_from_slice(&[0; 4]);
        bmp.extend_from_slice(&54u32.to_le_bytes());
        bmp.extend_from_slice(&dib);
        assert_eq!(
            mixed_image(|format| Some(if format == Format::MimeBmp {
                NativeData::Bytes(bmp.clone())
            } else {
                NativeData::Absent
            })),
            Some(image)
        );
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
