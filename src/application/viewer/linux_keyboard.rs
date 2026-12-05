//! winit physical keys expressed as Windows virtual-key codes.
//!
//! The UU protocol carries Windows VK codes because the controlled device runs
//! Windows. On Windows the codes come from `MapVirtualKeyW`, which follows the
//! active layout; X11 and Wayland have no such call, so the positional mapping
//! lives here. It is keyed by physical position (US layout names in winit),
//! which is what a remote desktop wants: the remote applies its own layout.
#![cfg(not(windows))]
use winit::keyboard::{Key, ModifiersState};

pub(crate) use crate::protocol::keyboard::physical_virtual_key;

/// Winit exposes the layout-resolved letter and the same key with all
/// modifiers removed on both X11 and Wayland. For an ordinary Latin letter,
/// case is Shift XOR Caps Lock. Ignore alternate levels, dead keys and IME
/// text rather than guessing a lock state from an unrelated symbol.
pub(crate) fn caps_lock_from_key(
    logical: &Key,
    unmodified: &Key,
    modifiers: ModifiersState,
) -> Option<bool> {
    // The host applies the state by synthesizing Caps Lock if needed. Do not
    // turn a remote Ctrl/Alt/Super shortcut into a modified Caps Lock chord.
    if modifiers.control_key() || modifiers.alt_key() || modifiers.super_key() {
        return None;
    }
    let (Key::Character(logical), Key::Character(unmodified)) = (logical, unmodified) else {
        return None;
    };
    if logical.len() != 1 || unmodified.len() != 1 {
        return None;
    }
    let letter = logical.as_bytes()[0];
    let base = unmodified.as_bytes()[0];
    if !base.is_ascii_lowercase() || letter.to_ascii_lowercase() != base {
        return None;
    }
    Some(letter.is_ascii_uppercase() ^ modifiers.shift_key())
}

/// Names for the keys whose labels Windows would ask `GetKeyNameTextW` for.
pub(crate) const fn key_name(key: u16) -> Option<&'static str> {
    Some(match key {
        96..=105 => match key {
            96 => "小键盘 0",
            97 => "小键盘 1",
            98 => "小键盘 2",
            99 => "小键盘 3",
            100 => "小键盘 4",
            101 => "小键盘 5",
            102 => "小键盘 6",
            103 => "小键盘 7",
            104 => "小键盘 8",
            _ => "小键盘 9",
        },
        106 => "小键盘 *",
        107 => "小键盘 +",
        109 => "小键盘 -",
        110 => "小键盘 .",
        111 => "小键盘 /",
        186 => ";",
        187 => "=",
        188 => ",",
        189 => "-",
        190 => ".",
        191 => "/",
        192 => "`",
        219 => "[",
        220 => "\\",
        221 => "]",
        222 => "'",
        226 => "\\ (ISO)",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn character(value: &str) -> Key {
        Key::Character(value.into())
    }

    #[test]
    fn caps_lock_accounts_for_shift_and_does_not_modify_control_shortcuts() {
        for (letter, shifted, caps) in [
            ("a", false, false),
            ("A", false, true),
            ("A", true, false),
            ("a", true, true),
        ] {
            for control in [false, true] {
                let mut modifiers = ModifiersState::empty();
                modifiers.set(ModifiersState::SHIFT, shifted);
                modifiers.set(ModifiersState::CONTROL, control);
                assert_eq!(
                    caps_lock_from_key(&character(letter), &character("a"), modifiers),
                    (!control).then_some(caps)
                );
            }
        }
    }

    #[test]
    fn other_layout_levels_and_composed_text_do_not_guess_caps_lock() {
        for (logical, base, modifiers) in [
            (character("ä"), character("a"), ModifiersState::ALT),
            (character("A"), character("a"), ModifiersState::SUPER),
            (character("q"), character("a"), ModifiersState::empty()),
            (character("AA"), character("a"), ModifiersState::empty()),
            (character("1"), character("1"), ModifiersState::empty()),
            (character("é"), character("é"), ModifiersState::empty()),
            (
                Key::Dead(Some('^')),
                character("a"),
                ModifiersState::empty(),
            ),
            (
                Key::Named(winit::keyboard::NamedKey::CapsLock),
                Key::Named(winit::keyboard::NamedKey::CapsLock),
                ModifiersState::empty(),
            ),
        ] {
            assert_eq!(caps_lock_from_key(&logical, &base, modifiers), None);
        }
    }

    #[test]
    fn case_uses_the_active_layout_instead_of_the_us_physical_letter() {
        assert_eq!(
            caps_lock_from_key(&character("Q"), &character("q"), ModifiersState::empty()),
            Some(true)
        );
    }
}
