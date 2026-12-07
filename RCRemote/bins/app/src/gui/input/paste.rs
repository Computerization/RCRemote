use eframe::egui::{Key, Modifiers};

pub(super) fn is_shortcut(key: Key, modifiers: Modifiers) -> bool {
    let ctrl = modifiers.command || modifiers.ctrl;
    key == Key::Paste
        || (!modifiers.alt
            && ((key == Key::V && ctrl) || (key == Key::Insert && modifiers.shift && !ctrl)))
}

#[derive(Default)]
pub(super) struct Shortcut {
    pressed: [bool; 3],
    delivered: bool,
}

impl Shortcut {
    pub(super) fn text_event(&mut self) -> bool {
        let handled_at_press = self.delivered && self.pressed.iter().any(|p| *p);
        self.delivered = true;
        !handled_at_press
    }

    pub(super) fn key_event(&mut self, key: Key, pressed: bool, modifiers: Modifiers) -> bool {
        let slot = match key {
            Key::V => 0,
            Key::Insert => 1,
            Key::Paste => 2,
            _ => return false,
        };
        if pressed {
            self.pressed[slot] = true;
            self.delivered = is_shortcut(key, modifiers);
            return key == Key::Paste;
        }
        let had_press = std::mem::take(&mut self.pressed[slot]);
        let delivered = std::mem::take(&mut self.delivered);
        #[cfg(windows)]
        if key == Key::V && super::windows::is_watching() {
            // Down was handled before translation. An orphan up could belong
            // to an editor that owned focus before the current canvas.
            return false;
        }
        // Other backends consume V down only for paste. A normal V always has
        // a matching down; the consumed key's release may have no modifiers left.
        !had_press && !delivered && (key == Key::V || is_shortcut(key, modifiers))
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
        assert!(shortcut.key_event(Key::V, false, Modifiers::NONE));
    }

    #[test]
    fn forwarded_press_is_one_paste_for_images_or_text_in_either_release_order() {
        for modifiers_at_release in [Modifiers::NONE, Modifiers::CTRL] {
            for has_text in [false, true] {
                let mut shortcut = Shortcut::default();
                assert!(!shortcut.key_event(Key::V, true, Modifiers::CTRL));
                let mut taps = 1;
                if has_text && shortcut.text_event() {
                    taps += 1;
                }
                if shortcut.key_event(Key::V, false, modifiers_at_release) {
                    taps += 1;
                }
                assert_eq!(taps, 1);
                assert!(!shortcut.key_event(Key::V, true, Modifiers::NONE));
                assert!(!shortcut.key_event(Key::V, false, Modifiers::NONE));
            }
        }
    }

    #[test]
    fn dedicated_paste_press_and_overlapping_insert_do_not_swallow_image_paste() {
        let mut shortcut = Shortcut::default();
        assert!(shortcut.key_event(Key::Paste, true, Modifiers::NONE));
        assert!(!shortcut.key_event(Key::Paste, false, Modifiers::NONE));
        assert!(!shortcut.key_event(Key::Insert, true, Modifiers::NONE));
        assert!(shortcut.key_event(Key::V, false, Modifiers::CTRL));
        assert!(!shortcut.key_event(Key::Insert, false, Modifiers::NONE));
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
