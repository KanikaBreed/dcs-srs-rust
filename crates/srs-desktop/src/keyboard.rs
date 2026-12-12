#![forbid(unsafe_code)]
//! Only unmodified foreground function keys are eligible. Text entry never binds.
use slint::winit_030::winit::keyboard::{Key, NamedKey};
const KEYS: [NamedKey; 12] = [
    NamedKey::F1,
    NamedKey::F2,
    NamedKey::F3,
    NamedKey::F4,
    NamedKey::F5,
    NamedKey::F6,
    NamedKey::F7,
    NamedKey::F8,
    NamedKey::F9,
    NamedKey::F10,
    NamedKey::F11,
    NamedKey::F12,
];
pub fn matches(key: &Key, binding: u8) -> bool {
    binding
        .checked_sub(1)
        .and_then(|index| KEYS.get(usize::from(index)))
        .is_some_and(|named| key == &Key::Named(*named))
}

/// Foreground radio-selection chords (window focused only). Ctrl is
/// required for every chord so plain typing (digits in frequency/name
/// fields) and Tab focus traversal are never intercepted; Shift+digit
/// (usually a symbol) is not a direct-select either.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RadioShortcut {
    Next,
    Previous,
    /// Directly select this 1-based radio slot (1..=10).
    Direct(u8),
}
pub fn radio_shortcut(key: &Key, ctrl: bool, shift: bool) -> Option<RadioShortcut> {
    if !ctrl {
        return None;
    }
    match key {
        Key::Named(NamedKey::PageDown) => Some(RadioShortcut::Next),
        Key::Named(NamedKey::PageUp) => Some(RadioShortcut::Previous),
        Key::Character(character) if !shift => match character.as_str() {
            "1" => Some(RadioShortcut::Direct(1)),
            "2" => Some(RadioShortcut::Direct(2)),
            "3" => Some(RadioShortcut::Direct(3)),
            "4" => Some(RadioShortcut::Direct(4)),
            "5" => Some(RadioShortcut::Direct(5)),
            "6" => Some(RadioShortcut::Direct(6)),
            "7" => Some(RadioShortcut::Direct(7)),
            "8" => Some(RadioShortcut::Direct(8)),
            "9" => Some(RadioShortcut::Direct(9)),
            "0" => Some(RadioShortcut::Direct(10)),
            _ => None,
        },
        _ => None,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn radio_shortcuts_require_ctrl_and_never_capture_plain_typing() {
        let page_down = Key::Named(NamedKey::PageDown);
        let page_up = Key::Named(NamedKey::PageUp);
        assert_eq!(
            radio_shortcut(&page_down, true, false),
            Some(RadioShortcut::Next)
        );
        assert_eq!(
            radio_shortcut(&page_up, true, false),
            Some(RadioShortcut::Previous)
        );
        assert_eq!(radio_shortcut(&page_down, false, false), None);
        for (digit, slot) in [("1", 1), ("5", 5), ("9", 9), ("0", 10)] {
            let key = Key::Character(digit.into());
            assert_eq!(
                radio_shortcut(&key, true, false),
                Some(RadioShortcut::Direct(slot)),
                "{digit}"
            );
            assert_eq!(
                radio_shortcut(&key, false, false),
                None,
                "{digit} unmodified"
            );
            assert_eq!(radio_shortcut(&key, true, true), None, "{digit} with shift");
        }
        assert_eq!(
            radio_shortcut(&Key::Character("!".into()), true, true),
            None
        );
        assert_eq!(
            radio_shortcut(&Key::Named(NamedKey::Tab), true, false),
            None,
            "Tab traversal is never consumed"
        );
    }
    #[test]
    fn bindings_are_bounded_and_mouse_only_captures_no_keyboard() {
        assert!(matches(&Key::Named(NamedKey::F8), 8));
        assert!(!matches(&Key::Named(NamedKey::F8), 0));
        assert!(!matches(&Key::Named(NamedKey::F8), 7));
        assert!(!matches(&Key::Character("a".into()), 8));
        assert!(!matches(&Key::Named(NamedKey::F8), 255));
    }
}
