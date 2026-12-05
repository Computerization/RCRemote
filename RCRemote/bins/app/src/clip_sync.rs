//! Change-driven text sync for an authenticated session.

use rcremote::clipboard;
use rcremote::proto::{Reader, Writer};
use std::time::{Duration, Instant};

const MAX_TEXT: usize = 1024 * 1024;
const POLL: Duration = Duration::from_millis(65);

pub trait Clipboard {
    fn sequence(&self) -> u32;
    fn read_after(&self, sequence: u32) -> Option<(u32, Option<String>)>;
    fn write(&mut self, sequence: u32, text: &str) -> bool;
}

pub struct WindowsClipboard;

impl Clipboard for WindowsClipboard {
    fn sequence(&self) -> u32 {
        clipboard::sequence_number()
    }

    fn read_after(&self, sequence: u32) -> Option<(u32, Option<String>)> {
        clipboard::local_text_after(sequence)
    }

    fn write(&mut self, sequence: u32, text: &str) -> bool {
        clipboard::set_synchronized_text(text, sequence)
    }
}

pub struct ClipboardSync<C = WindowsClipboard> {
    clipboard: C,
    enabled: bool,
    seen: u32,
    next: Instant,
    pending: Option<(u32, String)>,
}

impl ClipboardSync<WindowsClipboard> {
    pub fn new(enabled: bool) -> Self {
        Self::with_clipboard(enabled, WindowsClipboard)
    }
}

impl<C: Clipboard> ClipboardSync<C> {
    fn with_clipboard(enabled: bool, clipboard: C) -> Self {
        Self {
            enabled,
            seen: clipboard.sequence(),
            clipboard,
            next: Instant::now(),
            pending: None,
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        if self.enabled != enabled {
            self.enabled = enabled;
            self.seen = self.clipboard.sequence();
            self.next = Instant::now();
            self.pending = None;
        }
    }

    pub fn receive(&mut self, payload: &[u8]) {
        if !self.enabled || payload.len() > MAX_TEXT + 4 {
            return;
        }
        let mut reader = Reader::new(payload);
        if let Ok(value) = reader.str() {
            if reader.remaining() == 0 && !value.contains('\0') {
                self.pending = Some((self.clipboard.sequence(), value));
                self.apply();
            }
        }
    }

    fn apply(&mut self) {
        if let Some((sequence, value)) = &self.pending {
            if *sequence != self.clipboard.sequence() || self.clipboard.write(*sequence, value) {
                self.pending = None;
            }
        }
    }

    pub fn poll(&mut self, flush: bool) -> Option<Vec<u8>> {
        if !self.enabled || (!flush && Instant::now() < self.next) {
            return None;
        }
        self.next = Instant::now() + POLL;
        self.apply();
        let (sequence, text) = self.clipboard.read_after(self.seen)?;
        self.seen = sequence;
        let text = text.filter(|value| value.len() <= MAX_TEXT)?;
        let mut writer = Writer::new();
        writer.str(&text);
        Some(writer.finish())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct MemoryClipboard {
        sequence: u32,
        text: Option<String>,
        remote: bool,
        busy: bool,
    }

    impl MemoryClipboard {
        fn copy(&mut self, text: &str) {
            self.sequence += 1;
            self.text = Some(text.into());
            self.remote = false;
        }
    }

    impl Clipboard for MemoryClipboard {
        fn sequence(&self) -> u32 {
            self.sequence
        }

        fn read_after(&self, sequence: u32) -> Option<(u32, Option<String>)> {
            if self.sequence == sequence || self.busy {
                return None;
            }
            Some((
                self.sequence,
                if self.remote { None } else { self.text.clone() },
            ))
        }

        fn write(&mut self, sequence: u32, text: &str) -> bool {
            if sequence != self.sequence || self.busy {
                return false;
            }
            self.copy(text);
            self.remote = true;
            true
        }
    }

    #[test]
    fn clipboard_synchronizes_both_ways_without_echoing_or_sending_existing_text() {
        let mut clipboard = MemoryClipboard::default();
        clipboard.copy("会话前的文字");
        let mut a = ClipboardSync::with_clipboard(true, clipboard);
        let mut b = ClipboardSync::with_clipboard(true, MemoryClipboard::default());
        assert!(a.poll(true).is_none());
        a.clipboard.copy("主控复制");
        b.receive(&a.poll(true).unwrap());
        assert_eq!(b.clipboard.text.as_deref(), Some("主控复制"));
        assert!(b.poll(true).is_none());
        b.clipboard.copy("被控复制");
        a.receive(&b.poll(true).unwrap());
        assert_eq!(a.clipboard.text.as_deref(), Some("被控复制"));
        assert!(a.poll(true).is_none());
        a.set_enabled(false);
        a.clipboard.copy("断开同步");
        assert!(a.poll(true).is_none());
        a.set_enabled(true);
        assert!(a.poll(true).is_none());
    }

    #[test]
    fn busy_clipboard_retries_and_does_not_overwrite_a_new_local_copy() {
        let mut a = ClipboardSync::with_clipboard(true, MemoryClipboard::default());
        let mut data = Writer::new();
        data.str("被控复制");
        let data = data.finish();
        a.clipboard.busy = true;
        a.receive(&data);
        assert!(a.pending.is_some());
        a.clipboard.busy = false;
        assert!(a.poll(true).is_none());
        assert_eq!(a.clipboard.text.as_deref(), Some("被控复制"));
        a.clipboard.busy = true;
        a.receive(&data);
        a.clipboard.busy = false;
        a.clipboard.copy("后来复制的文字");
        let outbound = a.poll(true).unwrap();
        assert_eq!(Reader::new(&outbound).str().unwrap(), "后来复制的文字");
    }
}
