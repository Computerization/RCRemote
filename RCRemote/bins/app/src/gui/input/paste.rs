use eframe::egui::{Key, Modifiers};

pub(super) fn is_shortcut(key: Key, modifiers: Modifiers) -> bool {
    key == Key::Paste
        || (key == Key::V && modifiers.command)
        || (key == Key::Insert && modifiers.shift)
}

#[derive(Default)]
pub(super) struct Shortcut {
    observed_press: bool,
}

impl Shortcut {
    pub(super) fn text_event(&mut self) {
        self.observed_press = true;
    }

    pub(super) fn key_event(&mut self, key: Key, pressed: bool, modifiers: Modifiers) -> bool {
        if !matches!(key, Key::V | Key::Insert | Key::Paste) {
            return false;
        }
        if pressed {
            self.observed_press = true;
            return false;
        }
        // egui-winit consumes the paste press even when there was no text to
        // deliver. The release is still visible and identifies the shortcut.
        let observed_press = std::mem::take(&mut self.observed_press);
        !observed_press && is_shortcut(key, modifiers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_only_paste_recovers_the_consumed_press() {
        let mut shortcut = Shortcut::default();
        assert!(shortcut.key_event(Key::V, false, Modifiers::COMMAND));
        assert!(shortcut.key_event(Key::Insert, false, Modifiers::SHIFT));
        assert!(shortcut.key_event(Key::Paste, false, Modifiers::NONE));
        assert!(!shortcut.key_event(Key::V, false, Modifiers::NONE));
    }

    #[test]
    fn text_paste_and_forwarded_keys_do_not_generate_a_second_shortcut() {
        let mut shortcut = Shortcut::default();
        shortcut.text_event();
        assert!(!shortcut.key_event(Key::V, false, Modifiers::COMMAND));
        assert!(!shortcut.key_event(Key::V, true, Modifiers::NONE));
        assert!(!shortcut.key_event(Key::V, false, Modifiers::COMMAND));
        assert!(shortcut.key_event(Key::V, false, Modifiers::COMMAND));
    }
}
