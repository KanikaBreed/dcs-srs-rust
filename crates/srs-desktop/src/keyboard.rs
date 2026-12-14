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
pub fn is_escape(key: &Key) -> bool {
    key == &Key::Named(NamedKey::Escape)
}
pub fn matches(key: &Key, binding: u8) -> bool {
    binding
        .checked_sub(1)
        .and_then(|index| KEYS.get(usize::from(index)))
        .is_some_and(|named| key == &Key::Named(*named))
}

/// Fixed direct-select chords (window focused only): Ctrl+1..0. Ctrl is
/// required so plain typing (digits in frequency/name fields) is never
/// intercepted; Shift+digit (usually a symbol) is not a direct-select
/// either. Next/previous selection moved to configurable bindings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RadioShortcut {
    /// Directly select this 1-based radio slot (1..=10).
    Direct(u8),
}
/// Foreground selected-radio adjustment actions (window focused only).
/// Frequency magnitudes follow upstream's MHz step bindings
/// (100/10/1/0.1/0.01/0.001 MHz; we expose the five reachable with
/// modifier chords, 0.001 MHz excluded so plain Shift+arrows stay
/// available for text selection). Alt is required for every arrow chord
/// so plain/Ctrl PageUp/PageDown selection shortcuts keep working.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RadioAction {
    FreqUp(f64),
    FreqDown(f64),
    ToggleGuard,
    ToggleEncryption,
    EncKeyUp,
    EncKeyDown,
    /// Step the selected radio's local receive level up 10%
    /// (unmutes). Local-only: never retunes or transmits.
    VolumeUp,
    /// Step the selected radio's local receive level down 10%.
    VolumeDown,
    /// Step to the next server preset channel on the selected
    /// radio (upstream `RadioChannelUp` binding role).
    ChannelUp,
    /// Step to the previous server preset channel.
    ChannelDown,
}
/// Action resolved from a stored binding table (index order:
/// next, previous, freq-up x5 magnitudes, freq-down x5, guard,
/// encryption toggle, key up, key down, volume up, volume down,
/// intercom PTT, channel up, channel down).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BoundAction {
    Next,
    Previous,
    Adjust(RadioAction),
    /// Dedicated intercom push-to-talk (hold): pressed transmits on
    /// slot 0 while held (upstream `IntercomPTT` binding role).
    /// Unlike the momentary actions it needs release edges.
    IntercomPtt,
}
const FREQ_MAGNITUDES: [f64; 5] = [100e6, 10e6, 1e6, 100e3, 10e3];
pub fn bound_action(
    key: &Key,
    ctrl: bool,
    shift: bool,
    alt: bool,
    bindings: &[Option<crate::profiles::KeyBinding>],
) -> Option<BoundAction> {
    let index = bindings
        .iter()
        .position(|b| b.is_some_and(|b| binding_matches(key, ctrl, shift, alt, &b)))?;
    Some(match index {
        0 => BoundAction::Next,
        1 => BoundAction::Previous,
        2..=6 => BoundAction::Adjust(RadioAction::FreqUp(FREQ_MAGNITUDES[index - 2])),
        7..=11 => BoundAction::Adjust(RadioAction::FreqDown(FREQ_MAGNITUDES[index - 7])),
        12 => BoundAction::Adjust(RadioAction::ToggleGuard),
        13 => BoundAction::Adjust(RadioAction::ToggleEncryption),
        14 => BoundAction::Adjust(RadioAction::EncKeyUp),
        15 => BoundAction::Adjust(RadioAction::EncKeyDown),
        16 => BoundAction::Adjust(RadioAction::VolumeUp),
        17 => BoundAction::Adjust(RadioAction::VolumeDown),
        18 => BoundAction::IntercomPtt,
        19 => BoundAction::Adjust(RadioAction::ChannelUp),
        20 => BoundAction::Adjust(RadioAction::ChannelDown),
        _ => return None,
    })
}
fn binding_matches(
    key: &Key,
    ctrl: bool,
    shift: bool,
    alt: bool,
    binding: &crate::profiles::KeyBinding,
) -> bool {
    binding.ctrl == ctrl
        && binding.shift == shift
        && binding.alt == alt
        && key_matches(&binding.key, key)
}
fn key_matches(stored: &crate::profiles::BindingKey, key: &Key) -> bool {
    use crate::profiles::BindingKey;
    match stored {
        BindingKey::PageUp => key == &Key::Named(NamedKey::PageUp),
        BindingKey::PageDown => key == &Key::Named(NamedKey::PageDown),
        BindingKey::ArrowUp => key == &Key::Named(NamedKey::ArrowUp),
        BindingKey::ArrowDown => key == &Key::Named(NamedKey::ArrowDown),
        BindingKey::ArrowLeft => key == &Key::Named(NamedKey::ArrowLeft),
        BindingKey::ArrowRight => key == &Key::Named(NamedKey::ArrowRight),
        BindingKey::Function(n) => matches(key, *n),
        BindingKey::Char(b) => match key {
            Key::Character(s) => s.len() == 1 && s.as_bytes()[0].eq_ignore_ascii_case(b),
            _ => false,
        },
    }
}
/// Validate a freshly pressed key as a binding candidate: Ctrl or Alt is
/// required so plain typing/Tab traversal can never be captured, and the
/// key must be a named navigation/function key or a single graphic ASCII
/// character (stored lowercase).
pub fn capture_binding(
    key: &Key,
    ctrl: bool,
    shift: bool,
    alt: bool,
) -> Option<crate::profiles::KeyBinding> {
    use crate::profiles::BindingKey;
    if !ctrl && !alt {
        return None;
    }
    let key = match key {
        Key::Named(NamedKey::PageUp) => BindingKey::PageUp,
        Key::Named(NamedKey::PageDown) => BindingKey::PageDown,
        Key::Named(NamedKey::ArrowUp) => BindingKey::ArrowUp,
        Key::Named(NamedKey::ArrowDown) => BindingKey::ArrowDown,
        Key::Named(NamedKey::ArrowLeft) => BindingKey::ArrowLeft,
        Key::Named(NamedKey::ArrowRight) => BindingKey::ArrowRight,
        Key::Named(named) => {
            let index = KEYS.iter().position(|k| k == named)?;
            BindingKey::Function(index as u8 + 1)
        }
        Key::Character(s) if s.len() == 1 => {
            let byte = s.as_bytes()[0];
            if !byte.is_ascii_graphic() || byte.is_ascii_whitespace() {
                return None;
            }
            BindingKey::Char(byte.to_ascii_lowercase())
        }
        _ => return None,
    };
    Some(crate::profiles::KeyBinding {
        key,
        ctrl,
        shift,
        alt,
    })
}

pub fn radio_shortcut(key: &Key, ctrl: bool, shift: bool) -> Option<RadioShortcut> {
    if !ctrl {
        return None;
    }
    match key {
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
        // Next/previous moved to configurable bindings; fixed matcher is
        // direct-select only and never consumes PageUp/PageDown.
        assert_eq!(
            radio_shortcut(&Key::Named(NamedKey::PageDown), true, false),
            None
        );
        assert_eq!(
            radio_shortcut(&Key::Named(NamedKey::PageUp), true, false),
            None
        );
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
    fn bound_actions_resolve_default_bindings() {
        let bindings = crate::profiles::default_bindings();
        let up = Key::Named(NamedKey::PageUp);
        let down = Key::Named(NamedKey::PageDown);
        assert_eq!(
            bound_action(&down, true, false, false, &bindings),
            Some(BoundAction::Next)
        );
        assert_eq!(
            bound_action(&up, true, false, false, &bindings),
            Some(BoundAction::Previous)
        );
        assert_eq!(
            bound_action(&up, false, false, true, &bindings),
            Some(BoundAction::Adjust(RadioAction::FreqUp(1e6)))
        );
        assert_eq!(
            bound_action(&down, false, false, true, &bindings),
            Some(BoundAction::Adjust(RadioAction::FreqDown(1e6)))
        );
        assert_eq!(
            bound_action(&up, false, true, true, &bindings),
            Some(BoundAction::Adjust(RadioAction::FreqUp(100e3)))
        );
        assert_eq!(
            bound_action(&up, true, false, true, &bindings),
            Some(BoundAction::Adjust(RadioAction::FreqUp(10e6)))
        );
        assert_eq!(
            bound_action(&up, true, true, true, &bindings),
            Some(BoundAction::Adjust(RadioAction::FreqUp(100e6)))
        );
        assert_eq!(
            bound_action(&up, true, true, false, &bindings),
            Some(BoundAction::Adjust(RadioAction::FreqUp(10e3)))
        );
        assert_eq!(bound_action(&up, false, false, false, &bindings), None);
        assert_eq!(
            bound_action(&Key::Character("g".into()), true, false, false, &bindings),
            Some(BoundAction::Adjust(RadioAction::ToggleGuard))
        );
        assert_eq!(
            bound_action(&Key::Character("G".into()), true, false, false, &bindings),
            Some(BoundAction::Adjust(RadioAction::ToggleGuard)),
            "letters match case-insensitively"
        );
        assert_eq!(
            bound_action(&Key::Character("g".into()), false, false, false, &bindings),
            None
        );
        assert_eq!(
            bound_action(&Key::Character("e".into()), true, false, false, &bindings),
            Some(BoundAction::Adjust(RadioAction::ToggleEncryption))
        );
        assert_eq!(
            bound_action(&Key::Character("e".into()), true, true, false, &bindings),
            Some(BoundAction::Adjust(RadioAction::EncKeyUp))
        );
        assert_eq!(
            bound_action(&Key::Character("e".into()), true, false, true, &bindings),
            Some(BoundAction::Adjust(RadioAction::EncKeyDown))
        );
        // Volume actions resolve once assigned (unbound by default).
        let mut volume = crate::profiles::default_bindings();
        assert_eq!(volume.len(), 21);
        assert_eq!(volume[16], None, "volume up unbound by default");
        assert_eq!(volume[17], None, "volume down unbound by default");
        volume[16] = capture_binding(&Key::Character("+".into()), true, false, false);
        volume[17] = capture_binding(&Key::Character("-".into()), true, false, false);
        assert_eq!(
            bound_action(&Key::Character("+".into()), true, false, false, &volume),
            Some(BoundAction::Adjust(RadioAction::VolumeUp))
        );
        assert_eq!(
            bound_action(&Key::Character("-".into()), true, false, false, &volume),
            Some(BoundAction::Adjust(RadioAction::VolumeDown))
        );
        // Intercom PTT (hold-style) resolves at index 18, unbound
        // by default like the volume actions.
        assert_eq!(volume.len(), 21);
        assert_eq!(volume[18], None, "intercom PTT unbound by default");
        volume[18] = capture_binding(&Key::Character("i".into()), true, false, false);
        assert_eq!(
            bound_action(&Key::Character("i".into()), true, false, false, &volume),
            Some(BoundAction::IntercomPtt)
        );
        // Channel steps resolve at indices 19/20, unbound by default.
        assert_eq!(volume[19], None, "channel up unbound by default");
        assert_eq!(volume[20], None, "channel down unbound by default");
        volume[19] = capture_binding(&Key::Character("j".into()), true, false, false);
        volume[20] = capture_binding(&Key::Character("k".into()), true, false, false);
        assert_eq!(
            bound_action(&Key::Character("j".into()), true, false, false, &volume),
            Some(BoundAction::Adjust(RadioAction::ChannelUp))
        );
        assert_eq!(
            bound_action(&Key::Character("k".into()), true, false, false, &volume),
            Some(BoundAction::Adjust(RadioAction::ChannelDown))
        );
        // Unbound actions never fire.
        let mut unbound = crate::profiles::default_bindings();
        unbound[12] = None;
        assert_eq!(
            bound_action(&Key::Character("g".into()), true, false, false, &unbound),
            None
        );
    }
    #[test]
    fn capture_requires_ctrl_or_alt_and_normalizes_keys() {
        use crate::profiles::BindingKey;
        let captured = capture_binding(&Key::Named(NamedKey::PageUp), true, false, false).unwrap();
        assert_eq!(captured.key, BindingKey::PageUp);
        assert!(captured.ctrl && !captured.shift && !captured.alt);
        assert_eq!(
            capture_binding(&Key::Named(NamedKey::PageUp), false, false, false),
            None,
            "plain keys cannot be captured"
        );
        assert_eq!(
            capture_binding(&Key::Named(NamedKey::PageUp), false, true, false),
            None,
            "shift-only cannot be captured"
        );
        let letter = capture_binding(&Key::Character("G".into()), true, false, false).unwrap();
        assert_eq!(letter.key, BindingKey::Char(b'g'), "stored lowercase");
        let fkey = capture_binding(&Key::Named(NamedKey::F8), false, false, true).unwrap();
        assert_eq!(fkey.key, BindingKey::Function(8));
        assert_eq!(
            capture_binding(&Key::Named(NamedKey::Escape), true, false, false),
            None
        );
        assert_eq!(
            capture_binding(&Key::Character(" ".into()), true, false, false),
            None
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
