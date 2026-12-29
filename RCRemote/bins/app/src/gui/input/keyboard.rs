use eframe::egui::{Event, Key};

#[derive(Default)]
pub(super) struct InputPass {
    suppress_text: bool,
    local_text: bool,
}

impl InputPass {
    pub(super) fn new(local_text: bool) -> Self {
        Self { local_text, ..Self::default() }
    }

    pub(super) fn accepts(&mut self, event: &Event, next: Option<&Event>) -> bool {
        let suppress_text = std::mem::take(&mut self.suppress_text);
        match (event, next) {
            (Event::Ime(_), _) => false,
            (Event::Text(_), _) => (self.local_text || !cfg!(windows)) && !suppress_text,
            (Event::Key { key, physical_key, modifiers, pressed: true, .. }, _) if self.local_text => {
                // Windowed Windows sessions use the controller's layout and IME.
                // A printable key reaches the host only as committed text, except
                // when it is used in a shortcut handled by the remote window.
                let shortcut = modifiers.ctrl || modifiers.command || modifiers.mac_cmd
                    || (modifiers.alt && !matches!(next, Some(Event::Text(_))));
                self.suppress_text = shortcut && matches!(next, Some(Event::Text(_)));
                shortcut || !virtual_key(physical_key.unwrap_or(*key)).is_some_and(is_printable_key)
            }
            (
                Event::Key {
                    key,
                    physical_key,
                    pressed: true,
                    modifiers,
                    ..
                },
                Some(Event::Text(text)),
            ) if !cfg!(windows) && !modifiers.ctrl && !modifiers.command && !modifiers.mac_cmd => {
                // Preserve direct keyboard text on other platforms (e.g. dead-key
                // and Option combinations), sending each key or its text once.
                if virtual_key(physical_key.unwrap_or(*key)).is_some_and(is_printable_key) {
                    self.suppress_text = text.len() == 1 && text.is_ascii();
                    return self.suppress_text;
                }
                true
            }
            _ => true,
        }
    }
}

fn is_printable_key(key: u16) -> bool {
    matches!(key, 0x20 | 0x30..=0x39 | 0x41..=0x5a | 0xba..=0xc0 | 0xdb..=0xde)
}

pub(super) fn virtual_key(key: Key) -> Option<u16> {
    use Key::*;
    let code = match key {
        key if (A..=Z).contains(&key) => u16::from(b'A') + (key as u16 - A as u16),
        key if (Num0..=Num9).contains(&key) => u16::from(b'0') + (key as u16 - Num0 as u16),
        key if (F1..=F24).contains(&key) => 0x70 + (key as u16 - F1 as u16),
        Backspace => 0x08,
        Tab => 0x09,
        Enter => 0x0d,
        Escape => 0x1b,
        Space => 0x20,
        PageUp => 0x21,
        PageDown => 0x22,
        End => 0x23,
        Home => 0x24,
        ArrowLeft => 0x25,
        ArrowUp => 0x26,
        ArrowRight => 0x27,
        ArrowDown => 0x28,
        Insert => 0x2d,
        Delete => 0x2e,
        Colon | Semicolon => 0xba,
        Plus | Equals => 0xbb,
        Comma => 0xbc,
        Minus => 0xbd,
        Period => 0xbe,
        Questionmark | Slash => 0xbf,
        Backtick => 0xc0,
        OpenBracket | OpenCurlyBracket => 0xdb,
        Backslash | Pipe => 0xdc,
        CloseBracket | CloseCurlyBracket => 0xdd,
        Quote => 0xde,
        _ => return None,
    };
    Some(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{ImeEvent, Modifiers};

    fn n(pressed: bool) -> Event {
        Event::Key {
            key: Key::N,
            physical_key: Some(Key::N),
            pressed,
            repeat: false,
            modifiers: Modifiers::NONE,
        }
    }

    fn accepted(events: &[Event]) -> Vec<Event> {
        let mut pass = InputPass::default();
        events
            .iter()
            .enumerate()
            .filter(|(i, event)| pass.accepts(event, events.get(i + 1)))
            .map(|(_, event)| event.clone())
            .collect()
    }

    #[test]
    fn host_gets_the_first_pinyin_key_pair_without_local_text_or_commit() {
        let events = [
            n(true),
            Event::Text("n".into()),
            Event::Ime(ImeEvent::Enabled),
            Event::Ime(ImeEvent::Preedit("ni".into())),
            n(false),
            Event::Ime(ImeEvent::Commit("你".into())),
            Event::Ime(ImeEvent::Disabled),
            Event::Paste("剪贴板".into()),
        ];

        assert_eq!(
            accepted(&events),
            [n(true), n(false), Event::Paste("剪贴板".into())]
        );
    }

    #[test]
    fn direct_non_ascii_keyboard_text_uses_the_platform_input_path() {
        let text = Event::Text("ñ".into());
        if cfg!(windows) {
            assert_eq!(accepted(&[n(true), text]), [n(true)]);
        } else {
            assert_eq!(accepted(&[n(true), text.clone()]), [text]);
        }
    }
}
