//! Change-driven clipboard sync for an authenticated session.

use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};
use image::RgbaImage;
use rcremote::proto::{clipboard_rgba_len, MsgType, Reader, Writer, CLIPBOARD_IMAGE_WIRE_MAX};
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAX_TEXT: usize = 1024 * 1024;
const POLL: Duration = Duration::from_millis(65);
const IMAGE_CAPABILITY: &[u8] = &[1];

#[derive(Debug, PartialEq, Eq)]
enum Contents {
    Text(String),
    Image(RgbaImage),
}

enum WriteResult {
    Applied,
    Busy,
    Stale,
}

trait Clipboard {
    fn sequence(&self, images: bool) -> u32;
    fn read_after(
        &self,
        sequence: u32,
        images: bool,
        flush: bool,
    ) -> Option<(u32, Option<Arc<Contents>>)>;
    fn write(&self, sequence: u32, value: &Arc<Contents>, images: bool) -> WriteResult;
}

#[derive(Default)]
pub struct SystemClipboard;

#[cfg(windows)]
impl Clipboard for SystemClipboard {
    fn sequence(&self, _images: bool) -> u32 {
        rcremote::clipboard::sequence_number()
    }

    fn read_after(
        &self,
        sequence: u32,
        images: bool,
        _flush: bool,
    ) -> Option<(u32, Option<Arc<Contents>>)> {
        use rcremote::clipboard::{self, Snapshot};

        let (sequence, value) = clipboard::local_after(sequence, images)?;
        let value = value.map(|value| {
            Arc::new(match value {
                Snapshot::Text(text) => Contents::Text(text),
                Snapshot::Image(image) => Contents::Image(image),
            })
        });
        Some((sequence, value))
    }

    fn write(&self, sequence: u32, value: &Arc<Contents>, _images: bool) -> WriteResult {
        use rcremote::clipboard;

        let applied = match value.as_ref() {
            Contents::Text(text) => clipboard::set_synchronized_text(text, sequence),
            Contents::Image(image) => clipboard::set_synchronized_image(image, sequence),
        };
        if applied {
            WriteResult::Applied
        } else if clipboard::sequence_number() != sequence {
            WriteResult::Stale
        } else {
            WriteResult::Busy
        }
    }
}

#[cfg(not(windows))]
mod shared_clipboard {
    use super::*;
    use std::borrow::Cow;
    use std::sync::{Mutex, OnceLock};

    // All controller sessions observe the same clipboard, including a write made by another session.
    fn native() -> &'static Mutex<NativeClipboard> {
        static NATIVE: OnceLock<Mutex<NativeClipboard>> = OnceLock::new();
        NATIVE.get_or_init(Mutex::default)
    }

    #[derive(Default)]
    struct NativeClipboard {
        handle: Option<arboard::Clipboard>,
        generation: u32,
        contents: Option<Arc<Contents>>,
        remote: bool,
        next_image_probe: Option<Instant>,
    }

    impl NativeClipboard {
        fn observe(&mut self, images: bool, flush: bool) {
            if self.handle.is_none() {
                self.handle = arboard::Clipboard::new().ok();
            }
            let Some(handle) = self.handle.as_mut() else {
                return;
            };
            let contents = match handle.get_text() {
                Ok(text) if !text.is_empty() || !images => Some(Contents::Text(text)),
                Err(arboard::Error::ContentNotAvailable) | Ok(_) => {
                    // Arboard decodes the OS image on every read. Limit background probes and
                    // bypass the interval when the user pastes.
                    if !images
                        || (!flush
                            && self
                                .next_image_probe
                                .is_some_and(|next| Instant::now() < next))
                    {
                        if !matches!(self.contents.as_deref(), Some(Contents::Text(_))) {
                            return;
                        }
                        None
                    } else {
                        self.next_image_probe = Some(Instant::now() + Duration::from_millis(350));
                        match handle.get_image() {
                            Ok(image) => {
                                let width = u32::try_from(image.width).ok();
                                let height = u32::try_from(image.height).ok();
                                width.zip(height).and_then(|(width, height)| {
                                    let expected = clipboard_rgba_len(width, height)?;
                                    if expected != image.bytes.len() {
                                        return None;
                                    }
                                    RgbaImage::from_raw(width, height, image.bytes.into_owned())
                                        .map(Contents::Image)
                                })
                            }
                            Err(
                                arboard::Error::ContentNotAvailable
                                | arboard::Error::ConversionFailure,
                            ) => None,
                            Err(_) => return,
                        }
                    }
                }
                Err(_) => return,
            };
            if contents.as_ref() != self.contents.as_deref() {
                self.generation = self.generation.wrapping_add(1);
                self.contents = contents.map(Arc::new);
                self.remote = false;
            }
        }
    }

    impl Clipboard for SystemClipboard {
        fn sequence(&self, images: bool) -> u32 {
            let mut clipboard = native().lock().unwrap();
            clipboard.observe(images, true);
            clipboard.generation
        }

        fn read_after(
            &self,
            sequence: u32,
            images: bool,
            flush: bool,
        ) -> Option<(u32, Option<Arc<Contents>>)> {
            let mut clipboard = native().lock().unwrap();
            clipboard.observe(images, flush);
            let contents = (!clipboard.remote)
                .then(|| clipboard.contents.clone())
                .flatten();
            (clipboard.generation != sequence).then_some((clipboard.generation, contents))
        }

        fn write(&self, sequence: u32, value: &Arc<Contents>, images: bool) -> WriteResult {
            let mut clipboard = native().lock().unwrap();
            clipboard.observe(images, true);
            if sequence != clipboard.generation {
                return WriteResult::Stale;
            }
            let Some(handle) = clipboard.handle.as_mut() else {
                return WriteResult::Busy;
            };
            let result = match value.as_ref() {
                Contents::Text(text) => handle.set_text(text),
                Contents::Image(image) => handle.set_image(arboard::ImageData {
                    width: image.width() as usize,
                    height: image.height() as usize,
                    bytes: Cow::Borrowed(image.as_raw()),
                }),
            };
            if result.is_err() {
                return WriteResult::Busy;
            }
            clipboard.generation = clipboard.generation.wrapping_add(1);
            clipboard.contents = Some(value.clone());
            clipboard.remote = true;
            WriteResult::Applied
        }
    }
}

pub struct ClipboardSync<C = SystemClipboard> {
    clipboard: C,
    enabled: bool,
    images: bool,
    seen: u32,
    seen_image: u32,
    next: Instant,
    pending: Option<(u32, Arc<Contents>)>,
}

/// One outbound clipboard route for all controller windows in the process.
#[derive(Default)]
pub(crate) struct ControllerClipboard {
    active: Option<u64>,
    forwarded: Option<u32>,
}

#[allow(private_bounds)]
impl ControllerClipboard {
    pub(crate) fn set_active(&mut self, session: u64, active: bool) {
        if active {
            self.active = Some(session);
        } else if self.active == Some(session) {
            self.active = None;
        }
    }

    pub(crate) fn poll<C: Clipboard>(
        &mut self,
        session: u64,
        sync: &mut ClipboardSync<C>,
        paste: bool,
    ) -> Option<(MsgType, Vec<u8>)> {
        // An explicit paste can reuse a copy in this window. Merely focusing a
        // different window should not send a copy already sent elsewhere.
        let skip = if paste { None } else { self.forwarded };
        let (sequence, kind, bytes) =
            sync.poll_outbound(paste, self.active == Some(session), skip)?;
        self.forwarded = Some(sequence);
        Some((kind, bytes))
    }
}

impl ClipboardSync<SystemClipboard> {
    pub fn new(enabled: bool) -> Self {
        Self::with_clipboard(enabled, SystemClipboard)
    }
}

#[allow(private_bounds)]
impl<C: Clipboard> ClipboardSync<C> {
    fn with_clipboard(enabled: bool, clipboard: C) -> Self {
        let seen = if enabled { clipboard.sequence(true) } else { 0 };
        Self {
            enabled,
            images: false,
            seen,
            seen_image: seen,
            clipboard,
            next: Instant::now(),
            pending: None,
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        if self.enabled != enabled {
            self.enabled = enabled;
            self.images = false;
            if enabled {
                self.seen = self.clipboard.sequence(true);
                self.seen_image = self.seen;
            }
            self.next = Instant::now();
            self.pending = None;
        }
    }

    pub fn image_capability(&self) -> Option<&'static [u8]> {
        self.enabled.then_some(IMAGE_CAPABILITY)
    }

    pub fn accept_image_capability(&mut self, payload: &[u8]) -> bool {
        if self.image_capability() != Some(payload) {
            return false;
        }
        self.images = true;
        true
    }

    pub fn receive(&mut self, kind: MsgType, payload: &[u8]) {
        if !self.enabled || (kind == MsgType::ClipboardImage && !self.images) {
            return;
        }
        let sequence = self.clipboard.sequence(self.images);
        let value = match kind {
            MsgType::ClipboardSync => decode_text(payload).map(Contents::Text),
            MsgType::ClipboardImage if self.images => decode_image(payload).map(Contents::Image),
            _ => None,
        };
        if let Some(value) = value {
            self.pending = Some((sequence, Arc::new(value)));
            self.apply();
        }
    }

    pub fn apply(&mut self) {
        if let Some((sequence, value)) = &self.pending {
            if !matches!(
                self.clipboard.write(*sequence, value, self.images),
                WriteResult::Busy
            ) {
                self.pending = None;
            }
        }
    }

    #[cfg(any(windows, test))]
    pub fn poll(&mut self, flush: bool) -> Option<(MsgType, Vec<u8>)> {
        let (_, kind, bytes) = self.poll_outbound(flush, true, None)?;
        Some((kind, bytes))
    }

    fn poll_outbound(
        &mut self,
        flush: bool,
        outbound: bool,
        skip: Option<u32>,
    ) -> Option<(u32, MsgType, Vec<u8>)> {
        if !self.enabled || (!flush && Instant::now() < self.next) {
            return None;
        }
        self.next = Instant::now() + POLL;
        self.apply();
        if !outbound {
            return None;
        }
        // A copy just before the image capability reply should still be eligible for sync.
        let since = if self.images {
            self.seen_image
        } else {
            self.seen
        };
        let (sequence, value) =
            self.clipboard
                .read_after(skip.unwrap_or(since), self.images, flush)?;
        if sequence == since || skip == Some(sequence) {
            return None;
        }
        let new_text = sequence != self.seen;
        self.seen = sequence;
        if self.images {
            self.seen_image = sequence;
        }
        match value?.as_ref() {
            Contents::Text(text) if new_text && text.len() <= MAX_TEXT && !text.contains('\0') => {
                let mut writer = Writer::new();
                writer.str(text);
                Some((sequence, MsgType::ClipboardSync, writer.finish()))
            }
            Contents::Image(image) if self.images => {
                Some((sequence, MsgType::ClipboardImage, encode_image(image)?))
            }
            _ => None,
        }
    }
}

pub fn decode_text(payload: &[u8]) -> Option<String> {
    if payload.len() > MAX_TEXT + 4 {
        return None;
    }
    let mut reader = Reader::new(payload);
    let value = reader.str().ok()?;
    (reader.remaining() == 0 && !value.contains('\0')).then_some(value)
}

/// The image payload is little-endian width and height followed by one zlib stream of RGBA8.
fn encode_image(image: &RgbaImage) -> Option<Vec<u8>> {
    let (width, height) = image.dimensions();
    let len = clipboard_rgba_len(width, height)?;
    let capacity = (len + len / 100 + 128).min(CLIPBOARD_IMAGE_WIRE_MAX);
    let mut payload = Vec::with_capacity(capacity);
    payload.extend_from_slice(&width.to_le_bytes());
    payload.extend_from_slice(&height.to_le_bytes());
    let mut compressor = Compress::new(Compression::fast(), true);
    let status = compressor
        .compress_vec(image.as_raw(), &mut payload, FlushCompress::Finish)
        .ok()?;
    (status == Status::StreamEnd && payload.len() <= CLIPBOARD_IMAGE_WIRE_MAX).then_some(payload)
}

fn decode_image(payload: &[u8]) -> Option<RgbaImage> {
    if !(9..=CLIPBOARD_IMAGE_WIRE_MAX).contains(&payload.len()) {
        return None;
    }
    let width = u32::from_le_bytes(payload[..4].try_into().ok()?);
    let height = u32::from_le_bytes(payload[4..8].try_into().ok()?);
    let len = clipboard_rgba_len(width, height)?;
    let compressed = &payload[8..];
    // An extra byte distinguishes correctly sized output from an overlong stream.
    let mut pixels = vec![0; len + 1];
    let mut decoder = Decompress::new(true);
    let status = decoder
        .decompress(compressed, &mut pixels, FlushDecompress::Finish)
        .ok()?;
    if status != Status::StreamEnd
        || decoder.total_out() != len as u64
        || decoder.total_in() != compressed.len() as u64
    {
        return None;
    }
    pixels.truncate(len);
    RgbaImage::from_raw(width, height, pixels)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Clone, Default)]
    struct MemoryClipboard(Rc<RefCell<MemoryContents>>);

    #[derive(Default)]
    struct MemoryContents {
        sequence: u32,
        value: Option<Arc<Contents>>,
        remote: bool,
        busy: bool,
    }

    impl MemoryClipboard {
        fn copy(&self, value: Contents) {
            let mut contents = self.0.borrow_mut();
            contents.sequence += 1;
            contents.value = Some(Arc::new(value));
            contents.remote = false;
        }
    }

    impl Clipboard for MemoryClipboard {
        fn sequence(&self, _images: bool) -> u32 {
            self.0.borrow().sequence
        }

        fn read_after(
            &self,
            sequence: u32,
            _images: bool,
            _flush: bool,
        ) -> Option<(u32, Option<Arc<Contents>>)> {
            let contents = self.0.borrow();
            if contents.sequence == sequence || contents.busy {
                return None;
            }
            let value = if contents.remote {
                None
            } else {
                contents.value.clone()
            };
            Some((contents.sequence, value))
        }

        fn write(&self, sequence: u32, value: &Arc<Contents>, _images: bool) -> WriteResult {
            let mut contents = self.0.borrow_mut();
            if sequence != contents.sequence {
                return WriteResult::Stale;
            }
            if contents.busy {
                return WriteResult::Busy;
            }
            contents.sequence += 1;
            contents.value = Some(value.clone());
            contents.remote = true;
            WriteResult::Applied
        }
    }

    fn text(value: &str) -> Contents {
        Contents::Text(value.into())
    }

    fn screenshot() -> RgbaImage {
        RgbaImage::from_fn(32, 16, |x, y| {
            image::Rgba([x as u8, y as u8, 12, x as u8 + 181])
        })
    }

    fn sync_copy(
        source: &mut ClipboardSync<MemoryClipboard>,
        target: &mut ClipboardSync<MemoryClipboard>,
        kind: MsgType,
        contents: Contents,
    ) {
        source.clipboard.copy(contents);
        let (sent_kind, bytes) = source.poll(true).unwrap();
        assert_eq!(kind, sent_kind);
        target.receive(sent_kind, &bytes);
        assert_eq!(
            target.clipboard.0.borrow().value,
            source.clipboard.0.borrow().value
        );
        assert!(target.poll(true).is_none());
    }

    #[test]
    fn legacy_peers_keep_bidirectional_text_without_echo() {
        let clipboard = MemoryClipboard::default();
        clipboard.copy(text("会话前的文字"));
        let mut a = ClipboardSync::with_clipboard(true, clipboard);
        let mut b = ClipboardSync::with_clipboard(true, MemoryClipboard::default());
        assert!(a.poll(true).is_none());
        sync_copy(&mut a, &mut b, MsgType::ClipboardSync, text("主控复制"));
        sync_copy(&mut b, &mut a, MsgType::ClipboardSync, text("被控复制"));

        a.clipboard.copy(Contents::Image(screenshot()));
        assert!(a.poll(true).is_none());
        a.receive(
            MsgType::ClipboardImage,
            &encode_image(&screenshot()).unwrap(),
        );
        assert!(!a.clipboard.0.borrow().remote);
        assert!(!a.accept_image_capability(&[2]));
        a.set_enabled(false);
        a.clipboard.copy(text("断开同步"));
        assert!(a.poll(true).is_none());
        assert!(!a.accept_image_capability(IMAGE_CAPABILITY));
        a.set_enabled(true);
        assert!(a.poll(true).is_none());
    }

    #[test]
    fn negotiated_images_travel_both_ways_without_echo_and_text_still_works() {
        let mut a = ClipboardSync::with_clipboard(true, MemoryClipboard::default());
        let mut b = ClipboardSync::with_clipboard(true, MemoryClipboard::default());
        assert!(b.accept_image_capability(a.image_capability().unwrap()));
        assert!(a.accept_image_capability(b.image_capability().unwrap()));
        sync_copy(
            &mut a,
            &mut b,
            MsgType::ClipboardImage,
            Contents::Image(screenshot()),
        );
        sync_copy(&mut b, &mut a, MsgType::ClipboardSync, text("文字"));
        sync_copy(
            &mut b,
            &mut a,
            MsgType::ClipboardImage,
            Contents::Image(screenshot()),
        );
        a.set_enabled(false);
        a.set_enabled(true);
        a.clipboard.copy(Contents::Image(screenshot()));
        assert!(a.poll(true).is_none());
    }

    #[test]
    fn opening_image_negotiation_does_not_lose_a_copy_or_repeat_text() {
        let mut sync = ClipboardSync::with_clipboard(true, MemoryClipboard::default());
        sync.clipboard.copy(Contents::Image(screenshot()));
        assert!(sync.poll(true).is_none());
        assert!(sync.accept_image_capability(IMAGE_CAPABILITY));
        assert_eq!(sync.poll(true).unwrap().0, MsgType::ClipboardImage);

        sync.set_enabled(false);
        sync.set_enabled(true);
        sync.clipboard.copy(text("发送一次"));
        assert_eq!(sync.poll(true).unwrap().0, MsgType::ClipboardSync);
        assert!(sync.accept_image_capability(IMAGE_CAPABILITY));
        assert!(sync.poll(true).is_none());
    }

    #[test]
    fn only_the_active_controller_sends_and_switching_does_not_replay() {
        let clipboard = MemoryClipboard::default();
        let mut a = ClipboardSync::with_clipboard(true, clipboard.clone());
        let mut b = ClipboardSync::with_clipboard(true, clipboard.clone());
        let mut route = ControllerClipboard::default();
        a.accept_image_capability(IMAGE_CAPABILITY);
        b.accept_image_capability(IMAGE_CAPABILITY);
        route.set_active(1, true);
        clipboard.copy(text("first local copy"));

        assert!(route.poll(2, &mut b, false).is_none());
        let (kind, payload) = route.poll(1, &mut a, false).unwrap();
        assert_eq!(kind, MsgType::ClipboardSync);
        assert_eq!(decode_text(&payload).as_deref(), Some("first local copy"));

        route.set_active(2, true);
        route.set_active(1, false); // The old viewport can report blur after the new focus.
        b.next = Instant::now();
        assert!(route.poll(2, &mut b, false).is_none());
        assert!(route.poll(1, &mut a, true).is_none());
        assert_eq!(
            route.poll(2, &mut b, true).unwrap().0,
            MsgType::ClipboardSync
        );

        clipboard.copy(Contents::Image(screenshot()));
        let (kind, payload) = route.poll(2, &mut b, true).unwrap();
        assert_eq!(kind, MsgType::ClipboardImage);
        assert_eq!(decode_image(&payload), Some(screenshot()));
        route.set_active(2, false);
        clipboard.copy(text("no active viewport"));
        assert!(route.poll(2, &mut b, true).is_none());
    }

    #[test]
    fn inactive_controller_still_applies_incoming_clipboard_updates_without_echo() {
        let clipboard = MemoryClipboard::default();
        let mut sync = ClipboardSync::with_clipboard(true, clipboard.clone());
        let mut active = ClipboardSync::with_clipboard(true, clipboard.clone());
        let mut route = ControllerClipboard::default();
        route.set_active(2, true);
        clipboard.0.borrow_mut().busy = true;
        let mut writer = Writer::new();
        writer.str("from the host");
        sync.receive(MsgType::ClipboardSync, &writer.finish());
        assert!(sync.pending.is_some());

        clipboard.0.borrow_mut().busy = false;
        assert!(route.poll(1, &mut sync, false).is_none());
        assert_eq!(
            clipboard.0.borrow().value.as_deref(),
            Some(&text("from the host"))
        );
        assert!(route.poll(2, &mut active, true).is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires an isolated clipboard (Xvfb)"]
    fn x11_clipboard_round_trip_and_cross_session_anti_echo() {
        let mut arboard = arboard::Clipboard::new().unwrap();
        arboard.set_text("before connection").unwrap();
        let mut a = ClipboardSync::new(true);
        let mut b = ClipboardSync::new(true);
        assert!(a.accept_image_capability(IMAGE_CAPABILITY));
        assert!(b.accept_image_capability(IMAGE_CAPABILITY));

        let remote_image = screenshot();
        a.receive(
            MsgType::ClipboardImage,
            &encode_image(&remote_image).unwrap(),
        );
        let native = arboard.get_image().unwrap();
        assert_eq!(native.bytes.as_ref(), remote_image.as_raw());
        assert!(a.poll(true).is_none());
        assert!(b.poll(true).is_none());

        let local_image = RgbaImage::from_pixel(8, 4, image::Rgba([255, 30, 100, 255]));
        arboard
            .set_image(arboard::ImageData {
                width: local_image.width() as usize,
                height: local_image.height() as usize,
                bytes: std::borrow::Cow::Borrowed(local_image.as_raw()),
            })
            .unwrap();
        for sync in [&mut a, &mut b] {
            let (kind, payload) = sync.poll(true).unwrap();
            assert_eq!(kind, MsgType::ClipboardImage);
            assert_eq!(decode_image(&payload).as_ref(), Some(&local_image));
        }

        arboard.set_text("local text after image").unwrap();
        let (kind, payload) = b.poll(true).unwrap();
        assert_eq!(kind, MsgType::ClipboardSync);
        assert_eq!(
            decode_text(&payload).as_deref(),
            Some("local text after image")
        );
    }

    #[test]
    fn busy_clipboard_retries_and_preserves_a_new_local_copy() {
        let mut a = ClipboardSync::with_clipboard(true, MemoryClipboard::default());
        a.accept_image_capability(IMAGE_CAPABILITY);
        let image = screenshot();
        let bytes = encode_image(&image).unwrap();
        a.clipboard.0.borrow_mut().busy = true;
        a.receive(MsgType::ClipboardImage, &bytes);
        assert!(a.pending.is_some());
        a.clipboard.0.borrow_mut().busy = false;
        a.apply();
        assert_eq!(
            a.clipboard.0.borrow().value.as_deref(),
            Some(&Contents::Image(image))
        );
        assert!(a.poll(true).is_none());

        a.clipboard.0.borrow_mut().busy = true;
        a.receive(MsgType::ClipboardImage, &bytes);
        a.clipboard.0.borrow_mut().busy = false;
        a.clipboard.copy(text("后来复制的文字"));
        let (kind, payload) = a.poll(true).unwrap();
        assert_eq!(kind, MsgType::ClipboardSync);
        assert_eq!(decode_text(&payload).as_deref(), Some("后来复制的文字"));
        assert!(a.pending.is_none());
    }

    #[test]
    fn rejects_bad_dimensions_overlong_streams_and_large_packets() {
        let mut payload = encode_image(&screenshot()).unwrap();
        assert!(decode_image(&payload[..payload.len() - 1]).is_none());
        payload.push(0);
        assert!(decode_image(&payload).is_none());
        payload.pop();

        payload[0..4].copy_from_slice(&16u32.to_le_bytes());
        assert!(decode_image(&payload).is_none()); // more decoded pixels than declared
        payload[0..4].copy_from_slice(&64u32.to_le_bytes());
        assert!(decode_image(&payload).is_none()); // fewer decoded pixels than declared
        payload[0..4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode_image(&payload).is_none());
        assert!(decode_image(&vec![0; CLIPBOARD_IMAGE_WIRE_MAX + 1]).is_none());
        assert!(encode_image(&RgbaImage::new(8193, 1)).is_none());
    }

    #[test]
    fn transfers_a_4k_screenshot_at_native_size() {
        let image = RgbaImage::from_fn(3840, 2160, |x, y| {
            image::Rgba([(x / 8) as u8, (y / 8) as u8, 82, 255])
        });
        let encoded = encode_image(&image).unwrap();
        assert!(encoded.len() < CLIPBOARD_IMAGE_WIRE_MAX);
        assert_eq!(decode_image(&encoded), Some(image));
    }
}
