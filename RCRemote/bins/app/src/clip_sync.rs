//! Change-driven clipboard sync for an authenticated session.

use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};
use image::RgbaImage;
use rcremote::proto::{clipboard_rgba_len, MsgType, Reader, Writer, CLIPBOARD_IMAGE_WIRE_MAX};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_TEXT: usize = 1024 * 1024;
pub(crate) const POLL: Duration = Duration::from_millis(65);
pub(crate) const MULTIPART_CAPABILITY: &[u8] = &[1, 2];
pub(crate) const BOUND_PASTE_CAPABILITY: &[u8] = &[1, 2, 3];
pub(crate) const MAX_BOUND_TRANSFER: u32 = u32::MAX >> 2;
const IMAGE_CAPABILITY: &[u8] = &[1];

fn follows_transfer(transfer: u32, written: u32) -> bool {
    // Bound transfer IDs cycle through 1..=MAX_BOUND_TRANSFER. Zero is unbound.
    let distance = (transfer + MAX_BOUND_TRANSFER - written) % MAX_BOUND_TRANSFER;
    (1..=MAX_BOUND_TRANSFER / 2).contains(&distance)
}

#[derive(Debug, PartialEq, Eq)]
enum Contents {
    Text(String),
    Image(RgbaImage),
}

enum WriteResult<R> {
    Applied(R),
    Busy,
    Rejected,
}

#[derive(Clone, Copy)]
enum ReadIntent {
    ChangesSince(u32),
    Paste(u32),
}

#[cfg(any(not(windows), test))]
impl ReadIntent {
    fn accepts(self, generation: u32) -> bool {
        match self {
            Self::ChangesSince(seen) => generation != seen,
            Self::Paste(expected) => expected == generation,
        }
    }
}

trait Clipboard {
    type Prepared;
    type Receipt;
    fn prepare(value: Arc<Contents>) -> Option<Self::Prepared>;
    fn sequence(&self, images: bool) -> u32;
    fn read(
        &self,
        intent: ReadIntent,
        images: bool,
        flush: bool,
    ) -> Option<(u32, Option<Arc<Contents>>)>;
    fn write(
        &self,
        sequence: u32,
        value: &Self::Prepared,
        images: bool,
        source: u64,
    ) -> WriteResult<Self::Receipt>;
    #[cfg(any(windows, test))]
    fn is_current(&self, receipt: &Self::Receipt) -> Option<bool>;
}

#[derive(Default)]
pub struct SystemClipboard;

#[cfg(windows)]
impl ClipboardSync {
    pub(crate) fn prepare_remote_paste(
        &mut self,
        transfer: u32,
    ) -> Result<rcremote::clipboard::WriteReceipt, &'static str> {
        self.ready_to_paste(transfer)?;
        match &self.delivery {
            Delivery::Written { receipt, .. } => Ok(receipt.clone()),
            _ => Err("粘贴已取消：剪贴板内容尚未同步。"),
        }
    }
}

impl SystemClipboard {
    pub(crate) fn paste_sequence(&self) -> u32 {
        self.sequence(true)
    }
}

#[cfg(windows)]
impl Clipboard for SystemClipboard {
    type Prepared = rcremote::clipboard::PreparedClipboard;
    type Receipt = rcremote::clipboard::WriteReceipt;

    fn prepare(value: Arc<Contents>) -> Option<Self::Prepared> {
        match value.as_ref() {
            Contents::Text(text) => Self::Prepared::text(text),
            Contents::Image(image) => Self::Prepared::image(image),
        }
    }

    fn sequence(&self, _images: bool) -> u32 {
        rcremote::clipboard::sequence_number()
    }

    fn read(
        &self,
        intent: ReadIntent,
        images: bool,
        _flush: bool,
    ) -> Option<(u32, Option<Arc<Contents>>)> {
        use rcremote::clipboard::{self, Snapshot};

        let (sequence, value) = match intent {
            ReadIntent::ChangesSince(since) => clipboard::local_after(since, images),
            ReadIntent::Paste(expected) => clipboard::paste_snapshot(expected, images),
        }?;
        let value = value.map(|value| {
            Arc::new(match value {
                Snapshot::Text(text) => Contents::Text(text),
                Snapshot::Image(image) => Contents::Image(image),
            })
        });
        Some((sequence, value))
    }

    fn write(
        &self,
        sequence: u32,
        value: &Self::Prepared,
        _images: bool,
        source: u64,
    ) -> WriteResult<Self::Receipt> {
        use rcremote::clipboard::WriteError;

        match value.write_revision(sequence, source) {
            Ok(receipt) => WriteResult::Applied(receipt),
            Err(WriteError::Busy) => WriteResult::Busy,
            Err(WriteError::Stale | WriteError::Failed) => WriteResult::Rejected,
        }
    }

    fn is_current(&self, receipt: &Self::Receipt) -> Option<bool> {
        receipt.is_current()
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
        origin: Option<(u64, u32)>,
        next_image_probe: Option<Instant>,
    }

    impl NativeClipboard {
        fn observe(&mut self, images: bool, flush: bool) -> bool {
            if self.handle.is_none() {
                self.handle = arboard::Clipboard::new().ok();
            }
            let Some(handle) = self.handle.as_mut() else {
                return false;
            };
            if images
                && !flush
                && self
                    .next_image_probe
                    .is_some_and(|next| Instant::now() < next)
            {
                return true;
            }
            let mut contents = None;
            if images {
                self.next_image_probe = Some(Instant::now() + Duration::from_millis(350));
                match handle.get_image() {
                    Ok(image) => {
                        let size = u32::try_from(image.width)
                            .ok()
                            .zip(u32::try_from(image.height).ok());
                        contents = size.and_then(|(w, h)| {
                            if clipboard_rgba_len(w, h)? != image.bytes.len() {
                                return None;
                            }
                            RgbaImage::from_raw(w, h, image.bytes.into_owned()).map(Contents::Image)
                        });
                    }
                    Err(
                        arboard::Error::ContentNotAvailable | arboard::Error::ConversionFailure,
                    ) => {}
                    Err(_) => return false,
                }
            }
            if contents.is_none() {
                match handle.get_text() {
                    Ok(text) => contents = Some(Contents::Text(text)),
                    Err(
                        arboard::Error::ContentNotAvailable | arboard::Error::ConversionFailure,
                    ) => {
                        // A text-only session must not erase the shared image cache or its echo marker.
                        if !images && matches!(self.contents.as_deref(), Some(Contents::Image(_))) {
                            return true;
                        }
                    }
                    Err(_) => return false,
                }
            }
            if contents.as_ref() != self.contents.as_deref() {
                self.generation = self.generation.wrapping_add(1);
                self.contents = contents.map(Arc::new);
                self.origin = None;
            }
            true
        }
    }

    impl Clipboard for SystemClipboard {
        type Prepared = Arc<Contents>;
        type Receipt = u32;
        fn prepare(value: Arc<Contents>) -> Option<Self::Prepared> {
            Some(value)
        }

        fn sequence(&self, images: bool) -> u32 {
            let mut clipboard = native().lock().unwrap();
            clipboard.observe(images, true);
            clipboard.generation
        }

        fn read(
            &self,
            intent: ReadIntent,
            images: bool,
            flush: bool,
        ) -> Option<(u32, Option<Arc<Contents>>)> {
            let mut clipboard = native().lock().unwrap();
            if !clipboard.observe(images, flush) {
                return None;
            }
            let contents = (matches!(intent, ReadIntent::Paste(_)) || clipboard.origin.is_none())
                .then(|| clipboard.contents.clone())
                .flatten();
            intent
                .accepts(clipboard.generation)
                .then_some((clipboard.generation, contents))
        }

        fn write(
            &self,
            sequence: u32,
            value: &Arc<Contents>,
            images: bool,
            source: u64,
        ) -> WriteResult<Self::Receipt> {
            let mut clipboard = native().lock().unwrap();
            if !clipboard.observe(images, true) {
                return WriteResult::Busy;
            }
            if sequence != clipboard.generation {
                return WriteResult::Rejected;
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
            clipboard.origin = Some((source, clipboard.generation));
            WriteResult::Applied(clipboard.generation)
        }

        #[cfg(test)]
        fn is_current(&self, receipt: &Self::Receipt) -> Option<bool> {
            Some(self.sequence(true) == *receipt)
        }
    }
}

#[allow(private_bounds)]
pub struct ClipboardSync<C: Clipboard = SystemClipboard> {
    clipboard: C,
    enabled: bool,
    source: u64,
    images: bool,
    seen: u32,
    seen_image: u32,
    next: Instant,
    pending: Option<(ClipboardRevision, C::Prepared)>,
    delivery: Delivery<C::Receipt>,
    last_written_transfer: Option<u32>,
    bound_paste: bool,
    controller: Option<(u64, Arc<Mutex<ControllerClipboard>>)>,
    multipart: bool,
    incoming: Option<ImageAssembly>,
    negotiation_deadline: Instant,
}

/// The system clipboard revision when a remote update began.
#[derive(Clone, Copy, Default)]
struct ClipboardRevision {
    sequence: u32,
    transfer: u32,
}

enum Delivery<R> {
    Idle,
    Unwritten { transfer: u32 },
    Written { transfer: u32, receipt: R },
}

/// Shared by the controller windows. Hold its lock through each native write
/// so focus cannot move between selecting the recipient and changing the clipboard.
#[derive(Clone, Copy, Default)]
pub(crate) struct ControllerClipboard {
    active: Option<u64>,
    #[cfg(windows)]
    last_active: Option<u64>,
    forwarded: Option<u32>,
    focus_epoch: u64,
}

#[allow(private_bounds)]
impl ControllerClipboard {
    #[cfg(windows)]
    pub(crate) fn active_epoch(&self, session: u64) -> Option<u64> {
        (self.active == Some(session)).then_some(self.focus_epoch)
    }

    #[cfg(windows)]
    pub(crate) fn can_receive_files(&self, session: u64) -> bool {
        self.last_active == Some(session)
    }

    pub(crate) fn confirm(&mut self, session: u64, observed: Self) -> bool {
        if self.active != Some(session)
            || observed.active != Some(session)
            || self.focus_epoch != observed.focus_epoch
        {
            return false;
        }
        self.forwarded = observed.forwarded;
        true
    }

    pub(crate) fn set_active(&mut self, session: u64, active: bool) {
        if active {
            if self.active != Some(session) {
                self.active = Some(session);
                #[cfg(windows)]
                {
                    self.last_active = Some(session);
                }
                self.focus_epoch = self.focus_epoch.wrapping_add(1);
            }
        } else if self.active == Some(session) {
            self.active = None;
        }
    }

    #[cfg(test)]
    fn paste<C: Clipboard>(
        &mut self,
        session: u64,
        sync: &mut ClipboardSync<C>,
    ) -> Option<Option<(MsgType, Vec<u8>)>> {
        let requested = sync.clipboard.sequence(true);
        self.prepare_paste(session, sync, requested, None)
    }

    pub(crate) fn prepare_paste<C: Clipboard>(
        &mut self,
        session: u64,
        sync: &mut ClipboardSync<C>,
        requested: u32,
        sent_image: Option<u32>,
    ) -> Option<Option<(MsgType, Vec<u8>)>> {
        if self.active != Some(session) || !sync.belongs_to_controller(session) {
            return None;
        }
        let packet = sync.explicit_paste(requested, sent_image)?;
        Some(packet.map(|(sequence, kind, bytes)| {
            self.forwarded = Some(sequence);
            (kind, bytes)
        }))
    }

    pub(crate) fn forwarded_sequence(&self) -> Option<u32> {
        self.forwarded
    }

    pub(crate) fn poll<C: Clipboard>(
        &mut self,
        session: u64,
        sync: &mut ClipboardSync<C>,
    ) -> Option<(MsgType, Vec<u8>)> {
        if !sync.belongs_to_controller(session) {
            return None;
        }
        let (sequence, kind, bytes) =
            sync.poll_outbound(false, self.active == Some(session), self.forwarded)?;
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
            source: 0,
            images: false,
            seen,
            seen_image: seen,
            clipboard,
            next: Instant::now(),
            pending: None,
            bound_paste: false,
            delivery: Delivery::Idle,
            last_written_transfer: None,
            controller: None,
            multipart: false,
            incoming: None,
            negotiation_deadline: Instant::now() + PASTE_WAIT,
        }
    }

    #[cfg(windows)]
    pub(crate) fn for_host(mut self, session: u64) -> Self {
        self.source = session;
        self
    }

    pub(crate) fn for_controller(
        mut self,
        session: u64,
        route: Arc<Mutex<ControllerClipboard>>,
    ) -> Self {
        self.controller = Some((session, route));
        self
    }

    fn belongs_to_controller(&self, session: u64) -> bool {
        self.controller.as_ref().is_none_or(|(owner, _)| *owner == session)
    }

    fn incoming_revision(&self, transfer: u32) -> ClipboardRevision {
        // Record the local sequence at arrival, including when this window is in
        // the background. Refocusing does not give an older copy a new revision.
        ClipboardRevision {
            sequence: self.clipboard.sequence(true),
            transfer,
        }
    }

    pub(crate) fn can_bind_paste(&self) -> bool {
        self.bound_paste
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        if self.enabled != enabled {
            self.enabled = enabled;
            self.images = false;
            self.multipart = false;
            self.bound_paste = false;
            self.delivery = Delivery::Idle;
            self.last_written_transfer = None;
            self.incoming = None;
            if enabled {
                self.negotiation_deadline = Instant::now() + PASTE_WAIT;
                self.seen = self.clipboard.sequence(true);
                self.seen_image = self.seen;
            }
            self.next = Instant::now();
            self.pending = None;
        }
    }

    pub(crate) fn awaiting_image_reply(&self) -> bool {
        self.enabled && !self.bound_paste && Instant::now() < self.negotiation_deadline
    }

    pub(crate) fn multipart(&self) -> bool {
        self.multipart
    }

    pub fn image_capability(&self) -> Option<&'static [u8]> {
        self.enabled.then_some(IMAGE_CAPABILITY)
    }

    pub fn accept_image_capability(&mut self, payload: &[u8]) -> bool {
        if !self.enabled
            || !matches!(
                payload,
                IMAGE_CAPABILITY | MULTIPART_CAPABILITY | BOUND_PASTE_CAPABILITY
            )
        {
            return false;
        }
        self.bound_paste |= payload == BOUND_PASTE_CAPABILITY;
        self.multipart |= self.bound_paste || payload == MULTIPART_CAPABILITY;
        self.images = true;
        true
    }

    pub fn receive(&mut self, kind: MsgType, payload: &[u8]) {
        self.receive_part(kind, 0, payload);
    }

    pub(crate) fn receive_part(&mut self, kind: MsgType, wire_seq: u32, payload: &[u8]) {
        let transfer = wire_seq >> 2;
        let part = wire_seq & 3;
        if (transfer != 0 && !self.bound_paste) || (part != 0 && kind != MsgType::ClipboardImage) {
            return;
        }
        if !self.enabled || (kind == MsgType::ClipboardImage && !self.images) {
            return;
        }
        // Ignore completed transfers before they can reset a newer assembly or paste receipt.
        if transfer != 0 && self.last_written_transfer.is_some_and(|written| !follows_transfer(transfer, written)) {
            return;
        }
        if part == 0 || part == FIRST {
            if let Delivery::Unwritten { transfer: current } = &self.delivery {
                if transfer != 0 && *current != 0 {
                    if transfer == *current {
                        if self.pending.is_some() || self.incoming.is_some() {
                            return;
                        }
                    } else if !follows_transfer(transfer, *current) {
                        return;
                    }
                }
            }
            self.delivery = Delivery::Unwritten { transfer };
            self.pending = None;
            self.incoming = None;
        }
        if part != 0 && kind == MsgType::ClipboardImage {
            if part != FIRST && !self.incoming.as_ref().is_some_and(|assembly| {
                assembly.revision.transfer == transfer
            }) {
                return;
            }
            if !self.multipart || payload.is_empty() || payload.len() > PART_SIZE {
                self.incoming = None;
                return;
            }
            if part == FIRST {
                self.incoming = ImageAssembly::start(self.incoming_revision(transfer), payload);
            } else if let Some(mut assembly) = self.incoming.take() {
                if !assembly.append(part, payload) {
                    return;
                }
                if part == LAST {
                    if self.controller.is_some()
                        || self.clipboard.sequence(true) == assembly.revision.sequence
                    {
                        let value = decode_image_bounded(&assembly.bytes, assembly.limit)
                            .map(Contents::Image);
                        self.stage(assembly.revision, value);
                    }
                } else {
                    self.incoming = Some(assembly);
                }
            }
            return;
        }
        self.incoming = None;
        let revision = self.incoming_revision(transfer);
        let value = match kind {
            MsgType::ClipboardSync => decode_text(payload).map(Contents::Text),
            MsgType::ClipboardImage => decode_image(payload).map(Contents::Image),
            _ => None,
        };
        self.stage(revision, value);
    }

    fn stage(&mut self, revision: ClipboardRevision, value: Option<Contents>) {
        if let Some(data) = value.and_then(|value| C::prepare(Arc::new(value))) {
            self.pending = Some((revision, data));
            self.apply();
        }
    }

    #[cfg(any(windows, test))]
    pub(crate) fn ready_to_paste(&mut self, transfer: u32) -> Result<(), &'static str> {
        let current = match self.delivery {
            Delivery::Idle => 0,
            Delivery::Written { transfer, .. } | Delivery::Unwritten { transfer } => transfer,
        };
        if current != transfer {
            return Err("粘贴已取消：剪贴板传输已更换。");
        }
        let result = retry_for_paste(|| {
            self.apply();
            if self.pending.is_some() {
                return None;
            }
            let ready = match &self.delivery {
                Delivery::Idle => transfer == 0,
                Delivery::Written { receipt, .. } => self.clipboard.is_current(receipt)?,
                Delivery::Unwritten { .. } => false,
            };
            Some(if ready {
                Ok(())
            } else {
                Err("粘贴已取消：被控端剪贴板已更改，或本次内容未成功写入。")
            })
        })
        .unwrap_or(Err("粘贴已取消：被控端剪贴板正被占用，请重试。"));
        // The same verified image may be pasted repeatedly while that native revision is current.
        if transfer != 0 && result.is_err() {
            self.delivery = Delivery::Unwritten { transfer };
            self.pending = None;
            self.incoming = None;
        }
        result
    }

    pub fn apply(&mut self) {
        let Some((revision, value)) = &self.pending else {
            return;
        };
        let result = if let Some((session, route)) = &self.controller {
            let route = route.lock().unwrap();
            if route.active != Some(*session) {
                return;
            }
            self.clipboard
                .write(revision.sequence, value, true, *session)
        } else {
            self.clipboard
                .write(revision.sequence, value, self.images, self.source)
        };
        if !matches!(result, WriteResult::Busy) {
            if let WriteResult::Applied(receipt) = result {
                if revision.transfer != 0 {
                    self.last_written_transfer = Some(revision.transfer);
                }
                self.delivery = Delivery::Written {
                    transfer: revision.transfer,
                    receipt,
                };
            }
            self.pending = None;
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
        if !outbound || self.pending.is_some() {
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
                .read(ReadIntent::ChangesSince(since), self.images, flush)?;
        let new_text = sequence != self.seen;
        self.seen = sequence;
        if self.images {
            self.seen_image = sequence;
        }
        if skip == Some(sequence) {
            return None;
        }
        self.encode(value.as_deref()?, new_text)
            .map(|(kind, bytes)| (sequence, kind, bytes))
    }

    /// A user-initiated paste includes a local copy made before the session
    /// started or received from another session. Only polling suppresses echoes.
    fn explicit_paste(
        &mut self,
        requested: u32,
        sent_image: Option<u32>,
    ) -> Option<Option<(u32, MsgType, Vec<u8>)>> {
        if !self.enabled {
            return Some(None);
        }
        // The ordered writer has already flushed this exact revision to this
        // peer. The clipboard may even have changed *after* the shortcut.
        if Some(requested) == sent_image && self.pending.is_none() {
            return Some(None);
        }
        let (sequence, value) = retry_for_paste(|| {
            self.clipboard
                .read(ReadIntent::Paste(requested), self.images, true)
        })?;
        let value = value?;
        let packet = self.encode(&value, true)?;
        // The user explicitly chose the clipboard that was visible at key-down.
        // A buffered update from this peer must not replace it during the tap.
        self.pending = None;
        self.incoming = None;
        self.seen = sequence;
        if self.images {
            self.seen_image = sequence;
        }
        Some(Some((sequence, packet.0, packet.1)))
    }

    fn encode(&self, value: &Contents, send_text: bool) -> Option<(MsgType, Vec<u8>)> {
        match value {
            Contents::Text(text) if send_text && text.len() <= MAX_TEXT && !text.contains('\0') => {
                let mut writer = Writer::new();
                writer.str(text);
                Some((MsgType::ClipboardSync, writer.finish()))
            }
            Contents::Image(image) if self.images => Some((
                MsgType::ClipboardImage,
                encode_image_for_peer(image, self.multipart)?,
            )),
            _ => None,
        }
    }
}

// Clipboard access is exclusive on Windows. Back off only on a transient
// failure, and never inject a paste of unrelated data after the deadline.
const PASTE_WAIT: Duration = Duration::from_millis(400);

pub(crate) fn retry_for_paste<T>(mut attempt: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + PASTE_WAIT;
    loop {
        if let Some(value) = attempt() {
            return Some(value);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(12));
    }
}

// Extended peers use the existing reliable, ordered clipboard frame type.
// Normal single-frame images retain the original wire representation (seq=0).
const PART_SIZE: usize = 256 * 1024;
const FIRST: u32 = 1;
const MORE: u32 = 2;
const LAST: u32 = 3;

pub(crate) fn send_parts<E>(
    kind: MsgType,
    bytes: Vec<u8>,
    send: impl FnMut(u32, Vec<u8>) -> Result<(), E>,
) -> Result<(), E> {
    send_scheduled_parts(kind, bytes, false, send)
}

pub(crate) fn send_scheduled_parts<E>(
    kind: MsgType,
    bytes: Vec<u8>,
    multipart: bool,
    mut send: impl FnMut(u32, Vec<u8>) -> Result<(), E>,
) -> Result<(), E> {
    let single_frame_limit = if multipart {
        PART_SIZE
    } else {
        CLIPBOARD_IMAGE_WIRE_MAX
    };
    if kind != MsgType::ClipboardImage || bytes.len() <= single_frame_limit {
        return send(0, bytes);
    }
    let mut chunks = bytes.chunks(PART_SIZE).enumerate().peekable();
    while let Some((index, chunk)) = chunks.next() {
        let part = if index == 0 {
            FIRST
        } else if chunks.peek().is_none() {
            LAST
        } else {
            MORE
        };
        send(part, chunk.to_vec())?;
    }
    Ok(())
}

struct ImageAssembly {
    revision: ClipboardRevision,
    limit: usize,
    bytes: Vec<u8>,
}

impl ImageAssembly {
    fn start(revision: ClipboardRevision, bytes: &[u8]) -> Option<Self> {
        if bytes.len() != PART_SIZE {
            return None;
        }
        let w = u32::from_le_bytes(bytes[..4].try_into().ok()?);
        let h = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
        let limit = compressed_bound(clipboard_rgba_len(w, h)?);
        (bytes.len() < limit).then(|| Self {
            revision,
            limit,
            bytes: bytes.to_vec(),
        })
    }
    fn append(&mut self, part: u32, bytes: &[u8]) -> bool {
        if !(part == LAST || (part == MORE && bytes.len() == PART_SIZE))
            || self.bytes.len() + bytes.len() > self.limit
        {
            return false;
        }
        self.bytes.extend_from_slice(bytes);
        true
    }
}

fn compressed_bound(raw: usize) -> usize {
    raw + raw / 100 + 128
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
#[cfg(test)]
fn encode_image(image: &RgbaImage) -> Option<Vec<u8>> {
    encode_image_for_peer(image, false)
}

fn encode_image_for_peer(image: &RgbaImage, multipart: bool) -> Option<Vec<u8>> {
    let (width, height) = image.dimensions();
    let len = clipboard_rgba_len(width, height)?;
    let mut capacity = compressed_bound(len);
    if !multipart {
        capacity = capacity.min(CLIPBOARD_IMAGE_WIRE_MAX);
    }
    let mut payload = Vec::with_capacity(capacity);
    payload.extend_from_slice(&width.to_le_bytes());
    payload.extend_from_slice(&height.to_le_bytes());
    let mut compressor = Compress::new(Compression::fast(), true);
    let status = compressor
        .compress_vec(image.as_raw(), &mut payload, FlushCompress::Finish)
        .ok()?;
    (status == Status::StreamEnd && payload.len() <= capacity).then_some(payload)
}

fn decode_image(payload: &[u8]) -> Option<RgbaImage> {
    decode_image_bounded(payload, CLIPBOARD_IMAGE_WIRE_MAX)
}

fn decode_image_bounded(payload: &[u8], limit: usize) -> Option<RgbaImage> {
    if !(9..=limit).contains(&payload.len()) {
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
        origin: Option<(u64, u32)>,
        busy: bool,
        busy_reads: usize,
        busy_writes: usize,
        busy_verifications: usize,
    }

    impl MemoryClipboard {
        fn copy(&self, value: Contents) {
            let mut contents = self.0.borrow_mut();
            contents.sequence += 1;
            contents.value = Some(Arc::new(value));
            contents.origin = None;
        }
    }

    impl Clipboard for MemoryClipboard {
        type Prepared = Arc<Contents>;
        type Receipt = u32;
        fn prepare(value: Arc<Contents>) -> Option<Self::Prepared> {
            Some(value)
        }

        fn sequence(&self, _images: bool) -> u32 {
            self.0.borrow().sequence
        }

        fn read(
            &self,
            intent: ReadIntent,
            _images: bool,
            _flush: bool,
        ) -> Option<(u32, Option<Arc<Contents>>)> {
            let mut contents = self.0.borrow_mut();
            if contents.busy_reads > 0 {
                contents.busy_reads -= 1;
                return None;
            }
            if !intent.accepts(contents.sequence) || contents.busy {
                return None;
            }
            let value =
                if matches!(intent, ReadIntent::ChangesSince(_)) && contents.origin.is_some() {
                    None
                } else {
                    contents.value.clone()
                };
            Some((contents.sequence, value))
        }

        fn write(
            &self,
            sequence: u32,
            value: &Arc<Contents>,
            _images: bool,
            source: u64,
        ) -> WriteResult<Self::Receipt> {
            let mut contents = self.0.borrow_mut();
            if sequence != contents.sequence {
                return WriteResult::Rejected;
            }
            if contents.busy_writes > 0 {
                contents.busy_writes -= 1;
                return WriteResult::Busy;
            }
            if contents.busy {
                return WriteResult::Busy;
            }
            contents.sequence += 1;
            contents.value = Some(value.clone());
            contents.origin = Some((source, contents.sequence));
            WriteResult::Applied(contents.sequence)
        }

        fn is_current(&self, receipt: &Self::Receipt) -> Option<bool> {
            let mut contents = self.0.borrow_mut();
            if contents.busy_verifications > 0 {
                contents.busy_verifications -= 1;
                return None;
            }
            (!contents.busy).then_some(contents.sequence == *receipt)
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

    fn noisy_screenshot(width: u32, height: u32) -> RgbaImage {
        let mut seed = 0x823f_a78du32;
        RgbaImage::from_fn(width, height, |_, _| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            image::Rgba(seed.to_le_bytes())
        })
    }

    fn multipart_screenshot() -> RgbaImage {
        noisy_screenshot(512, 256)
    }

    fn screenshot_parts() -> Vec<(u32, Vec<u8>)> {
        let bytes = encode_image_for_peer(&multipart_screenshot(), true).unwrap();
        let mut parts = Vec::new();
        send_scheduled_parts(MsgType::ClipboardImage, bytes, true, |part, bytes| {
            parts.push((part, bytes));
            Ok::<_, ()>(())
        })
        .unwrap();
        assert!(parts.len() > 2);
        parts
    }

    fn receive_screenshot_parts(
        host: &mut ClipboardSync<MemoryClipboard>,
        transfer: u32,
        parts: &[(u32, Vec<u8>)],
    ) {
        for (part, bytes) in parts {
            host.receive_part(MsgType::ClipboardImage, (transfer << 2) | part, bytes);
        }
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
        assert!(a.clipboard.0.borrow().origin.is_none());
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

        assert!(route.poll(2, &mut b).is_none());
        let (kind, payload) = route.poll(1, &mut a).unwrap();
        assert_eq!(kind, MsgType::ClipboardSync);
        assert_eq!(decode_text(&payload).as_deref(), Some("first local copy"));

        route.set_active(2, true);
        route.set_active(1, false); // Blur may arrive after the new focus.
        b.next = Instant::now();
        assert!(route.poll(2, &mut b).is_none());
        assert!(route.paste(1, &mut a).flatten().is_none());
        assert_eq!(
            route.paste(2, &mut b).flatten().unwrap().0,
            MsgType::ClipboardSync
        );

        clipboard.copy(Contents::Image(screenshot()));
        let (kind, payload) = route.paste(2, &mut b).flatten().unwrap();
        assert_eq!(kind, MsgType::ClipboardImage);
        assert_eq!(decode_image(&payload), Some(screenshot()));
        route.set_active(2, false);
        clipboard.copy(text("no active viewport"));
        assert!(route.paste(2, &mut b).flatten().is_none());
    }

    #[test]
    fn background_updates_preserve_the_active_screenshot_and_apply_only_the_latest_on_focus() {
        let clipboard = MemoryClipboard::default();
        let route = Arc::new(Mutex::new(ControllerClipboard::default()));
        let session = |id| {
            ClipboardSync::with_clipboard(true, clipboard.clone()).for_controller(id, route.clone())
        };
        let (mut a, mut b) = (session(1), session(2));
        a.accept_image_capability(IMAGE_CAPABILITY); // B is a legacy text-only peer.
        route.lock().unwrap().set_active(1, true);
        clipboard.copy(Contents::Image(screenshot()));
        let mut previous_focus = *route.lock().unwrap();
        for update in ["B first", "B latest"] {
            let mut writer = Writer::new();
            writer.str(update);
            b.receive(MsgType::ClipboardSync, &writer.finish());
            assert!(previous_focus.poll(2, &mut b).is_none());
        }
        let (kind, bytes) = previous_focus.paste(1, &mut a).unwrap().unwrap();
        assert_eq!(kind, MsgType::ClipboardImage);
        assert_eq!(decode_image(&bytes), Some(screenshot()));

        route.lock().unwrap().set_active(2, true);
        route.lock().unwrap().set_active(1, false);
        let mut focus = *route.lock().unwrap();
        b.apply(); // Ordinary focus restoration applies the newest eligible update.
        assert_eq!(
            focus.paste(2, &mut b).unwrap().unwrap().0,
            MsgType::ClipboardSync
        );
        assert_eq!(
            clipboard.0.borrow().value.as_deref(),
            Some(&text("B latest"))
        );
        assert!(clipboard.0.borrow().origin.is_some());
        route.lock().unwrap().set_active(1, true);
        assert!(!route.lock().unwrap().confirm(1, previous_focus));
        assert!(a.poll(true).is_none()); // B's write is not sent to A.
    }

    #[test]
    fn background_copy_then_local_screenshot_then_refocus_keeps_the_screenshot() {
        let clipboard = MemoryClipboard::default();
        let route = Arc::new(Mutex::new(ControllerClipboard::default()));
        let mut b =
            ClipboardSync::with_clipboard(true, clipboard.clone()).for_controller(2, route.clone());
        b.accept_image_capability(BOUND_PASTE_CAPABILITY);
        route.lock().unwrap().set_active(1, true);
        let mut w = Writer::new();
        w.str("earlier background text");
        b.receive(MsgType::ClipboardSync, &w.finish());
        clipboard.copy(Contents::Image(screenshot()));
        route.lock().unwrap().set_active(2, true);
        let mut focus = *route.lock().unwrap();
        let (kind, bytes) = focus.paste(2, &mut b).unwrap().unwrap();
        assert_eq!(kind, MsgType::ClipboardImage);
        assert_eq!(decode_image(&bytes), Some(screenshot()));
        assert!(clipboard.0.borrow().origin.is_none());
    }

    #[test]
    fn explicit_paste_to_b_sends_the_image_from_a_while_polling_stays_silent() {
        let clipboard = MemoryClipboard::default();
        let route = Arc::new(Mutex::new(ControllerClipboard::default()));
        let session = |id| {
            ClipboardSync::with_clipboard(true, clipboard.clone()).for_controller(id, route.clone())
        };
        let (mut a, mut b) = (session(1), session(2));
        let mut host_b = ClipboardSync::with_clipboard(true, MemoryClipboard::default());
        for peer in [&mut a, &mut b, &mut host_b] {
            peer.accept_image_capability(BOUND_PASTE_CAPABILITY);
        }
        route.lock().unwrap().set_active(1, true);
        a.receive(
            MsgType::ClipboardImage,
            &encode_image(&screenshot()).unwrap(),
        );
        assert_eq!(
            clipboard.0.borrow().origin,
            Some((1, clipboard.sequence(true)))
        );
        assert!(a.poll(true).is_none());
        assert!(b.poll(true).is_none());
        let mut w = Writer::new();
        w.str("B background copy");
        b.receive(MsgType::ClipboardSync, &w.finish());
        route.lock().unwrap().set_active(2, true);
        let mut focus = *route.lock().unwrap();
        let (kind, bytes) = focus.paste(2, &mut b).unwrap().unwrap();
        b.apply();
        assert_eq!(
            clipboard.0.borrow().value.as_deref(),
            Some(&Contents::Image(screenshot()))
        );
        host_b.clipboard.copy(text("old device B contents"));
        host_b.receive_part(kind, 17 << 2, &bytes);
        assert!(host_b.ready_to_paste(17).is_ok());
        assert_eq!(
            host_b.clipboard.0.borrow().value.as_deref(),
            Some(&Contents::Image(screenshot()))
        );
        assert!(host_b.poll(true).is_none());
        assert!(host_b.ready_to_paste(18).is_err());
        assert!(host_b.ready_to_paste(17).is_ok());
        // A stale or missing transfer never falls through to the system clipboard.
        host_b.receive_part(kind, 19 << 2, &bytes);
        host_b.clipboard.copy(text("changed after the write"));
        assert!(host_b.ready_to_paste(19).is_err());
    }

    #[test]
    fn a_busy_write_cannot_escape_its_session_or_overwrite_a_copy_after_refocus() {
        let clipboard = MemoryClipboard::default();
        let route = Arc::new(Mutex::new(ControllerClipboard::default()));
        let mut a =
            ClipboardSync::with_clipboard(true, clipboard.clone()).for_controller(1, route.clone());
        a.accept_image_capability(IMAGE_CAPABILITY);
        route.lock().unwrap().set_active(1, true);
        clipboard.0.borrow_mut().busy_writes = 1;
        a.receive(
            MsgType::ClipboardImage,
            &encode_image(&screenshot()).unwrap(),
        );
        assert!(a.pending.is_some());
        let mut stale_focus = *route.lock().unwrap();
        route.lock().unwrap().set_active(2, true);
        clipboard.copy(text("local while B is active"));
        // The writer may already hold an old outbound focus snapshot.
        assert!(stale_focus.poll(1, &mut a).is_none());
        assert_eq!(
            clipboard.0.borrow().value.as_deref(),
            Some(&text("local while B is active"))
        );
        assert!(a.pending.is_some());
        route.lock().unwrap().set_active(1, true);
        clipboard.copy(text("new local copy in A"));
        route.lock().unwrap().set_active(1, true); // repeated UI frame
        a.apply();
        assert!(a.pending.is_none());
        assert_eq!(
            clipboard.0.borrow().value.as_deref(),
            Some(&text("new local copy in A"))
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires an isolated clipboard (Xvfb)"]
    fn x11_clipboard_round_trip_and_cross_session_anti_echo() {
        let mut arboard = arboard::Clipboard::new().unwrap();
        arboard.set_text("before connection").unwrap();
        let route = Arc::new(Mutex::new(ControllerClipboard::default()));
        let mut a = ClipboardSync::new(true).for_controller(1, route.clone());
        let mut b = ClipboardSync::new(true).for_controller(2, route.clone());
        route.lock().unwrap().set_active(1, true);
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
        let mut writer = Writer::new();
        writer.str("B clipboard");
        b.receive(MsgType::ClipboardSync, &writer.finish());
        assert_eq!(
            arboard.get_image().unwrap().bytes.as_ref(),
            local_image.as_raw()
        );
        let (kind, payload) = a.poll(true).unwrap();
        assert_eq!(kind, MsgType::ClipboardImage);
        assert_eq!(decode_image(&payload).as_ref(), Some(&local_image));

        route.lock().unwrap().set_active(2, true);
        assert!(b.poll(true).is_none());
        assert_eq!(arboard.get_text().unwrap(), "B clipboard");
        assert!(a.poll(true).is_none());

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
    fn paste_rereads_a_pre_session_screenshot_waits_for_the_host_and_does_not_echo() {
        let local = MemoryClipboard::default();
        local.copy(Contents::Image(screenshot()));
        let mut source = ClipboardSync::with_clipboard(true, local.clone());
        let target = MemoryClipboard::default();
        target.copy(text("old host clipboard"));
        let mut host = ClipboardSync::with_clipboard(true, target.clone());
        let mut focus = ControllerClipboard::default();
        focus.set_active(7, true);
        for endpoint in [&mut source, &mut host] {
            endpoint.accept_image_capability(IMAGE_CAPABILITY);
        }
        assert!(focus.poll(7, &mut source).is_none());
        local.0.borrow_mut().busy_reads = 2;
        let (kind, bytes) = focus.paste(7, &mut source).unwrap().unwrap();
        target.0.borrow_mut().busy_writes = 3;
        host.receive_part(kind, 0, &bytes);
        assert!(host.pending.is_some());
        assert_eq!(
            target.0.borrow().value.as_deref(),
            Some(&text("old host clipboard"))
        );
        assert!(host.ready_to_paste(0).is_ok());
        assert_eq!(target.0.borrow().value, local.0.borrow().value);
        assert!(host.poll(true).is_none());
        assert_eq!(
            focus.paste(7, &mut host).unwrap().unwrap().0,
            MsgType::ClipboardImage
        );
    }

    #[test]
    fn host_waits_for_a_clipboard_listener_after_publishing_a_screenshot() {
        let clipboard = MemoryClipboard::default();
        let mut host = ClipboardSync::with_clipboard(true, clipboard.clone());
        host.accept_image_capability(BOUND_PASTE_CAPABILITY);
        clipboard.copy(text("old host clipboard"));
        let initial = clipboard.sequence(true);
        clipboard.0.borrow_mut().busy_verifications = 2;

        host.receive_part(
            MsgType::ClipboardImage,
            17 << 2,
            &encode_image(&screenshot()).unwrap(),
        );
        assert_eq!(clipboard.sequence(true), initial + 1);
        assert!(host.pending.is_none());
        assert!(host.ready_to_paste(17).is_ok());
        assert_eq!(clipboard.0.borrow().busy_verifications, 0);
        assert_eq!(clipboard.sequence(true), initial + 1);
        assert_eq!(
            clipboard.0.borrow().value.as_deref(),
            Some(&Contents::Image(screenshot()))
        );

        clipboard.copy(text("new host clipboard"));
        assert!(host.ready_to_paste(17).is_err());
        assert_eq!(
            clipboard.0.borrow().value.as_deref(),
            Some(&text("new host clipboard"))
        );
    }

    #[test]
    fn paste_reuses_only_the_image_sent_to_this_peer_at_the_requested_revision() {
        let clipboard = MemoryClipboard::default();
        let mut sync = ClipboardSync::with_clipboard(true, clipboard.clone());
        sync.accept_image_capability(MULTIPART_CAPABILITY);
        let mut focus = ControllerClipboard::default();
        focus.set_active(1, true);
        clipboard.copy(Contents::Image(screenshot()));
        assert_eq!(focus.poll(1, &mut sync).unwrap().0, MsgType::ClipboardImage);
        let flushed = focus.forwarded_sequence().unwrap();

        // A completed image transfer needs neither another native read nor another compression.
        clipboard.0.borrow_mut().busy_reads = 2;
        assert!(focus
            .prepare_paste(1, &mut sync, flushed, Some(flushed))
            .unwrap()
            .is_none());
        assert_eq!(clipboard.0.borrow().busy_reads, 2);
        let mut other = ClipboardSync::with_clipboard(true, clipboard.clone());
        other.accept_image_capability(MULTIPART_CAPABILITY);
        focus.set_active(2, true);
        assert_eq!(
            focus
                .prepare_paste(2, &mut other, flushed, None)
                .unwrap()
                .unwrap()
                .0,
            MsgType::ClipboardImage
        );

        clipboard.copy(text("copied while the image was being sent"));
        let latest = clipboard.sequence(true);
        assert!(focus.prepare_paste(2, &mut other, flushed, None).is_none());
        let (_, bytes) = focus
            .prepare_paste(2, &mut other, latest, Some(flushed))
            .unwrap()
            .unwrap();
        assert_eq!(
            decode_text(&bytes).as_deref(),
            Some("copied while the image was being sent")
        );
    }

    #[test]
    fn host_does_not_allow_paste_of_the_previous_clipboard_when_write_stays_busy() {
        let mut host = ClipboardSync::with_clipboard(true, MemoryClipboard::default());
        host.accept_image_capability(IMAGE_CAPABILITY);
        host.clipboard.copy(text("old host text"));
        host.clipboard.0.borrow_mut().busy = true;
        host.receive(
            MsgType::ClipboardImage,
            &encode_image(&screenshot()).unwrap(),
        );
        assert!(host.ready_to_paste(0).is_err());
        assert_eq!(
            host.clipboard.0.borrow().value.as_deref(),
            Some(&text("old host text"))
        );
        host.clipboard.0.borrow_mut().busy = false;
        assert!(host.ready_to_paste(0).is_ok());
        assert_eq!(
            host.clipboard.0.borrow().value.as_deref(),
            Some(&Contents::Image(screenshot()))
        );
    }

    #[test]
    fn completed_screenshot_replay_preserves_the_local_copy_and_next_transfer() {
        let parts = screenshot_parts();
        let mut host = ClipboardSync::with_clipboard(true, MemoryClipboard::default());
        assert!(host.accept_image_capability(BOUND_PASTE_CAPABILITY));

        receive_screenshot_parts(&mut host, 23, &parts);
        assert!(host.ready_to_paste(23).is_ok());

        host.clipboard.copy(text("new local copy"));
        let local_revision = host.clipboard.sequence(true);
        assert!(host.ready_to_paste(23).is_err());
        receive_screenshot_parts(&mut host, 23, &parts);
        assert_eq!(host.clipboard.sequence(true), local_revision);

        receive_screenshot_parts(&mut host, 24, &parts[..1]);
        receive_screenshot_parts(&mut host, 23, &parts[parts.len() - 1..]);
        receive_screenshot_parts(&mut host, 24, &parts[1..]);
        assert!(host.ready_to_paste(24).is_ok());
        assert_eq!(host.clipboard.sequence(true), local_revision + 1);

        receive_screenshot_parts(&mut host, 23, &parts);
        assert!(host.ready_to_paste(24).is_ok());
        assert_eq!(host.clipboard.sequence(true), local_revision + 1);
    }

    #[test]
    fn bound_transfer_order_wraps_and_keeps_zero_reserved() {
        assert!(follows_transfer(1, MAX_BOUND_TRANSFER));
        assert!(!follows_transfer(MAX_BOUND_TRANSFER, 1));
        assert!(!follows_transfer(1, 1));
    }

    #[test]
    fn delayed_text_and_screenshot_parts_do_not_interrupt_a_newer_screenshot() {
        let parts = screenshot_parts();
        let clipboard = MemoryClipboard::default();
        let mut host = ClipboardSync::with_clipboard(true, clipboard.clone());
        host.accept_image_capability(BOUND_PASTE_CAPABILITY);
        let (_, stale_text) = host.encode(&text("old device text"), true).unwrap();

        receive_screenshot_parts(&mut host, 10, &parts[..1]);
        receive_screenshot_parts(&mut host, 11, &parts[..1]);
        host.receive_part(MsgType::ClipboardSync, 9 << 2, &stale_text);
        receive_screenshot_parts(&mut host, 10, &parts[1..]);
        assert_eq!(clipboard.sequence(true), 0);

        receive_screenshot_parts(&mut host, 11, &parts[1..]);
        assert!(host.ready_to_paste(11).is_ok());
        let current = clipboard.0.borrow();
        let Some(Contents::Image(received)) = current.value.as_deref() else {
            panic!("transfer 11 did not write a screenshot");
        };
        let expected = multipart_screenshot();
        assert_eq!(received.dimensions(), expected.dimensions());
        assert!(
            received == &expected,
            "transfer 11 screenshot pixels differ from the multipart fixture"
        );
    }

    #[test]
    fn duplicate_first_part_cannot_rebase_a_screenshot_over_a_new_local_copy() {
        let parts = screenshot_parts();
        let clipboard = MemoryClipboard::default();
        let mut host = ClipboardSync::with_clipboard(true, clipboard.clone());
        host.accept_image_capability(BOUND_PASTE_CAPABILITY);

        receive_screenshot_parts(&mut host, 1, &parts[..1]);
        clipboard.copy(text("new local text"));
        receive_screenshot_parts(&mut host, 1, &parts);
        assert!(host.ready_to_paste(1).is_err());
        assert!(host.ready_to_paste(0).is_err());
        assert_eq!(
            clipboard.0.borrow().value.as_deref(),
            Some(&text("new local text"))
        );
    }

    #[test]
    fn reconnect_starts_with_no_paste_receipt_or_partial_screenshot() {
        let parts = screenshot_parts();
        let clipboard = MemoryClipboard::default();
        let mut old = ClipboardSync::with_clipboard(true, clipboard.clone());
        old.accept_image_capability(BOUND_PASTE_CAPABILITY);
        receive_screenshot_parts(&mut old, 1, &parts);
        assert!(old.ready_to_paste(1).is_ok());
        receive_screenshot_parts(&mut old, 2, &parts[..1]);
        drop(old);

        let mut reconnected = ClipboardSync::with_clipboard(true, clipboard.clone());
        reconnected.accept_image_capability(BOUND_PASTE_CAPABILITY);
        let revision = clipboard.sequence(true);
        receive_screenshot_parts(&mut reconnected, 2, &parts[1..]);
        assert!(reconnected.ready_to_paste(1).is_err());
        assert!(reconnected.ready_to_paste(2).is_err());
        assert_eq!(clipboard.sequence(true), revision);

        let (kind, payload) = reconnected.encode(&text("new connection"), true).unwrap();
        reconnected.receive_part(kind, 1 << 2, &payload);
        assert!(reconnected.ready_to_paste(1).is_ok());
        assert_eq!(
            clipboard.0.borrow().value.as_deref(),
            Some(&text("new connection"))
        );
    }

    #[test]
    fn focus_change_and_reconnect_reject_stale_or_mismatched_clipboard_work() {
        let clipboard = MemoryClipboard::default();
        let shared_focus = Arc::new(Mutex::new(ControllerClipboard::default()));
        let mut old = ClipboardSync::with_clipboard(true, clipboard.clone())
            .for_controller(1, shared_focus.clone());
        let mut new = ClipboardSync::with_clipboard(true, clipboard.clone())
            .for_controller(2, shared_focus.clone());
        let mut focus = ControllerClipboard::default();
        focus.set_active(1, true);
        clipboard.copy(text("local text"));
        let mut observed = focus;
        assert!(observed.poll(1, &mut old).is_some());

        focus.set_active(1, false);
        focus.set_active(2, true);
        focus.set_active(1, false);
        assert!(!focus.confirm(1, observed));
        assert!(!focus.confirm(2, observed));
        assert!(focus.poll(2, &mut old).is_none());
        assert!(focus.paste(2, &mut old).is_none());
        let (kind, bytes) = focus.poll(2, &mut new).unwrap();
        assert_eq!(kind, MsgType::ClipboardSync);
        assert_eq!(decode_text(&bytes).as_deref(), Some("local text"));
    }

    #[test]
    fn screenshot_with_a_rejected_clipboard_write_can_retry_the_same_transfer() {
        let parts = screenshot_parts();
        let mut host = ClipboardSync::with_clipboard(true, MemoryClipboard::default());
        assert!(host.accept_image_capability(BOUND_PASTE_CAPABILITY));

        host.clipboard.0.borrow_mut().busy = true;
        receive_screenshot_parts(&mut host, 23, &parts);
        assert!(host.pending.is_some());
        host.clipboard.copy(text("new local copy"));
        let local_revision = host.clipboard.sequence(true);
        host.clipboard.0.borrow_mut().busy = false;
        assert!(host.ready_to_paste(23).is_err());
        assert!(host.pending.is_none());
        assert_eq!(host.clipboard.sequence(true), local_revision);

        receive_screenshot_parts(&mut host, 23, &parts);
        assert!(host.ready_to_paste(23).is_ok());
        assert_eq!(host.clipboard.sequence(true), local_revision + 1);
    }

    #[test]
    fn crowded_screenshot_exceeding_legacy_wire_limit_arrives_whole_or_not_at_all() {
        let image = noisy_screenshot(1600, 1440);
        assert!(encode_image(&image).is_none());
        let expected = Contents::Image(image);
        let source_cb = MemoryClipboard::default();
        let mut source = ClipboardSync::with_clipboard(true, source_cb.clone());
        let mut host = ClipboardSync::with_clipboard(true, MemoryClipboard::default());
        let mut changed = ClipboardSync::with_clipboard(true, MemoryClipboard::default());
        let mut legacy = ClipboardSync::with_clipboard(true, MemoryClipboard::default());
        let controller_cb = MemoryClipboard::default();
        let route = Arc::new(Mutex::new(ControllerClipboard::default()));
        let mut background = ClipboardSync::with_clipboard(true, controller_cb.clone())
            .for_controller(2, route.clone());
        route.lock().unwrap().set_active(1, true);
        for endpoint in [&mut source, &mut host, &mut changed, &mut background] {
            assert!(endpoint.accept_image_capability(BOUND_PASTE_CAPABILITY));
        }
        assert!(legacy.accept_image_capability(IMAGE_CAPABILITY));
        host.clipboard.0.borrow_mut().busy = true;
        host.receive(
            MsgType::ClipboardImage,
            &encode_image(&screenshot()).unwrap(),
        );
        assert!(host.pending.is_some());
        host.clipboard.0.borrow_mut().busy = false;
        source_cb.copy(expected);
        let (kind, bytes) = source.poll(true).unwrap();
        assert!(bytes.len() > CLIPBOARD_IMAGE_WIRE_MAX);
        send_parts(kind, bytes, |part, bytes| {
            assert!(bytes.len() <= PART_SIZE);
            if part == LAST {
                route.lock().unwrap().set_active(1, true);
            }
            for target in [&mut host, &mut changed, &mut legacy, &mut background] {
                target.receive_part(kind, (23 << 2) | part, &bytes);
            }
            if part == FIRST {
                host.apply();
                changed.clipboard.copy(text("newer local copy"));
                controller_cb.copy(text("copied in A during B's transfer"));
                route.lock().unwrap().set_active(2, true);
            }
            if part != LAST {
                assert!(host.clipboard.0.borrow().value.is_none());
                background.apply();
                assert!(controller_cb.0.borrow().origin.is_none());
            }
            Ok::<_, ()>(())
        })
        .unwrap();
        assert!(host.ready_to_paste(23).is_ok());
        assert!(changed
            .ready_to_paste(23)
            .unwrap_err()
            .contains("粘贴已取消"));
        assert_eq!(host.clipboard.0.borrow().value, source_cb.0.borrow().value);
        assert_eq!(
            changed.clipboard.0.borrow().value.as_deref(),
            Some(&text("newer local copy"))
        );
        assert!(legacy.clipboard.0.borrow().value.is_none());
        assert!(host.poll(true).is_none());
        assert_eq!(
            controller_cb.0.borrow().value.as_deref(),
            Some(&text("copied in A during B's transfer"))
        );
        route.lock().unwrap().set_active(2, true);
        let mut focus = *route.lock().unwrap();
        assert_eq!(
            focus.poll(2, &mut background).unwrap().0,
            MsgType::ClipboardSync
        );
        assert_eq!(
            controller_cb.0.borrow().value.as_deref(),
            Some(&text("copied in A during B's transfer"))
        );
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
