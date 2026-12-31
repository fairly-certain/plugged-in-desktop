//! Pure `rune::PhysicalKeyCode` → USB HID Usage Page `0x07` mapping for physical
//! input-over-video forwarding from the Rune viewer to remote macOS/Linux hosts.

use plugged_in_protocol::hid;
use rune::PhysicalKeyCode;

/// Maps a physical `rune::PhysicalKeyCode` (layout-independent scancode) to its
/// USB HID Usage Page `0x07` usage ID for `InputEvent` (`InputKind::KeyDown` / `KeyUp`).
#[must_use]
pub const fn keycode_to_hid(code: PhysicalKeyCode) -> Option<u8> {
    match code {
        PhysicalKeyCode::KeyA => Some(hid::KEY_A),
        PhysicalKeyCode::KeyB => Some(hid::KEY_B),
        PhysicalKeyCode::KeyC => Some(hid::KEY_C),
        PhysicalKeyCode::KeyD => Some(hid::KEY_D),
        PhysicalKeyCode::KeyE => Some(hid::KEY_E),
        PhysicalKeyCode::KeyF => Some(hid::KEY_F),
        PhysicalKeyCode::KeyG => Some(hid::KEY_G),
        PhysicalKeyCode::KeyH => Some(hid::KEY_H),
        PhysicalKeyCode::KeyI => Some(hid::KEY_I),
        PhysicalKeyCode::KeyJ => Some(hid::KEY_J),
        PhysicalKeyCode::KeyK => Some(hid::KEY_K),
        PhysicalKeyCode::KeyL => Some(hid::KEY_L),
        PhysicalKeyCode::KeyM => Some(hid::KEY_M),
        PhysicalKeyCode::KeyN => Some(hid::KEY_N),
        PhysicalKeyCode::KeyO => Some(hid::KEY_O),
        PhysicalKeyCode::KeyP => Some(hid::KEY_P),
        PhysicalKeyCode::KeyQ => Some(hid::KEY_Q),
        PhysicalKeyCode::KeyR => Some(hid::KEY_R),
        PhysicalKeyCode::KeyS => Some(hid::KEY_S),
        PhysicalKeyCode::KeyT => Some(hid::KEY_T),
        PhysicalKeyCode::KeyU => Some(hid::KEY_U),
        PhysicalKeyCode::KeyV => Some(hid::KEY_V),
        PhysicalKeyCode::KeyW => Some(hid::KEY_W),
        PhysicalKeyCode::KeyX => Some(hid::KEY_X),
        PhysicalKeyCode::KeyY => Some(hid::KEY_Y),
        PhysicalKeyCode::KeyZ => Some(hid::KEY_Z),
        PhysicalKeyCode::Digit1 => Some(hid::KEY_1),
        PhysicalKeyCode::Digit2 => Some(hid::KEY_2),
        PhysicalKeyCode::Digit3 => Some(hid::KEY_3),
        PhysicalKeyCode::Digit4 => Some(hid::KEY_4),
        PhysicalKeyCode::Digit5 => Some(hid::KEY_5),
        PhysicalKeyCode::Digit6 => Some(hid::KEY_6),
        PhysicalKeyCode::Digit7 => Some(hid::KEY_7),
        PhysicalKeyCode::Digit8 => Some(hid::KEY_8),
        PhysicalKeyCode::Digit9 => Some(hid::KEY_9),
        PhysicalKeyCode::Digit0 => Some(hid::KEY_0),
        PhysicalKeyCode::Enter => Some(hid::KEY_ENTER),
        PhysicalKeyCode::Escape => Some(hid::KEY_ESCAPE),
        PhysicalKeyCode::Backspace => Some(hid::KEY_BACKSPACE),
        PhysicalKeyCode::Tab => Some(hid::KEY_TAB),
        PhysicalKeyCode::Space => Some(hid::KEY_SPACE),
        PhysicalKeyCode::Minus => Some(0x2D),
        PhysicalKeyCode::Equal => Some(0x2E),
        PhysicalKeyCode::BracketLeft => Some(0x2F),
        PhysicalKeyCode::BracketRight => Some(0x30),
        PhysicalKeyCode::Backslash => Some(0x31),
        PhysicalKeyCode::Semicolon => Some(0x33),
        PhysicalKeyCode::Quote => Some(0x34),
        PhysicalKeyCode::Backquote => Some(0x35),
        PhysicalKeyCode::Comma => Some(0x36),
        PhysicalKeyCode::Period => Some(0x37),
        PhysicalKeyCode::Slash => Some(0x38),
        PhysicalKeyCode::CapsLock => Some(0x39),
        PhysicalKeyCode::F1 => Some(0x3A),
        PhysicalKeyCode::F2 => Some(0x3B),
        PhysicalKeyCode::F3 => Some(0x3C),
        PhysicalKeyCode::F4 => Some(0x3D),
        PhysicalKeyCode::F5 => Some(0x3E),
        PhysicalKeyCode::F6 => Some(0x3F),
        PhysicalKeyCode::F7 => Some(0x40),
        PhysicalKeyCode::F8 => Some(0x41),
        PhysicalKeyCode::F9 => Some(0x42),
        PhysicalKeyCode::F10 => Some(0x43),
        PhysicalKeyCode::F11 => Some(hid::KEY_F11),
        PhysicalKeyCode::F12 => Some(hid::KEY_F12),
        PhysicalKeyCode::PrintScreen => Some(0x46),
        PhysicalKeyCode::ScrollLock => Some(0x47),
        PhysicalKeyCode::Pause => Some(0x48),
        PhysicalKeyCode::Insert => Some(hid::KEY_INSERT),
        PhysicalKeyCode::Home => Some(hid::KEY_HOME),
        PhysicalKeyCode::PageUp => Some(hid::KEY_PAGE_UP),
        PhysicalKeyCode::Delete => Some(hid::KEY_DELETE),
        PhysicalKeyCode::End => Some(hid::KEY_END),
        PhysicalKeyCode::PageDown => Some(hid::KEY_PAGE_DOWN),
        PhysicalKeyCode::ArrowRight => Some(0x4F),
        PhysicalKeyCode::ArrowLeft => Some(0x50),
        PhysicalKeyCode::ArrowDown => Some(0x51),
        PhysicalKeyCode::ArrowUp => Some(0x52),
        PhysicalKeyCode::NumLock => Some(0x53),
        PhysicalKeyCode::NumpadDivide => Some(0x54),
        PhysicalKeyCode::NumpadMultiply => Some(0x55),
        PhysicalKeyCode::NumpadSubtract => Some(0x56),
        PhysicalKeyCode::NumpadAdd => Some(0x57),
        PhysicalKeyCode::NumpadEnter => Some(0x58),
        PhysicalKeyCode::Numpad1 => Some(0x59),
        PhysicalKeyCode::Numpad2 => Some(0x5A),
        PhysicalKeyCode::Numpad3 => Some(0x5B),
        PhysicalKeyCode::Numpad4 => Some(0x5C),
        PhysicalKeyCode::Numpad5 => Some(0x5D),
        PhysicalKeyCode::Numpad6 => Some(0x5E),
        PhysicalKeyCode::Numpad7 => Some(0x5F),
        PhysicalKeyCode::Numpad8 => Some(0x60),
        PhysicalKeyCode::Numpad9 => Some(0x61),
        PhysicalKeyCode::Numpad0 => Some(0x62),
        PhysicalKeyCode::NumpadDecimal => Some(0x63),
        PhysicalKeyCode::ContextMenu => Some(0x65),
        PhysicalKeyCode::ControlLeft => Some(hid::KEY_LEFT_CTRL),
        PhysicalKeyCode::ShiftLeft => Some(hid::KEY_LEFT_SHIFT),
        PhysicalKeyCode::AltLeft => Some(hid::KEY_LEFT_ALT),
        PhysicalKeyCode::SuperLeft => Some(hid::KEY_LEFT_GUI),
        PhysicalKeyCode::ControlRight => Some(hid::KEY_RIGHT_CTRL),
        PhysicalKeyCode::ShiftRight => Some(hid::KEY_RIGHT_SHIFT),
        PhysicalKeyCode::AltRight => Some(hid::KEY_RIGHT_ALT),
        PhysicalKeyCode::SuperRight => Some(hid::KEY_RIGHT_GUI),
        _ => None,
    }
}

// Ratchet: these two calls only compile while `keycode_to_hid` stays a `const fn`, so a future
// refactor cannot silently push the HID table back into runtime-only code.
const _: Option<u8> = keycode_to_hid(PhysicalKeyCode::KeyA);
const _: Option<u8> = keycode_to_hid(PhysicalKeyCode::F12);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keycode_to_hid_maps_common_keys_and_modifiers() {
        assert_eq!(keycode_to_hid(PhysicalKeyCode::KeyA), Some(hid::KEY_A));
        assert_eq!(keycode_to_hid(PhysicalKeyCode::KeyZ), Some(hid::KEY_Z));
        assert_eq!(keycode_to_hid(PhysicalKeyCode::Enter), Some(hid::KEY_ENTER));
        assert_eq!(keycode_to_hid(PhysicalKeyCode::Space), Some(hid::KEY_SPACE));
        assert_eq!(
            keycode_to_hid(PhysicalKeyCode::Delete),
            Some(hid::KEY_DELETE)
        );
        assert_eq!(keycode_to_hid(PhysicalKeyCode::Home), Some(hid::KEY_HOME));
        assert_eq!(keycode_to_hid(PhysicalKeyCode::End), Some(hid::KEY_END));
        assert_eq!(
            keycode_to_hid(PhysicalKeyCode::PageUp),
            Some(hid::KEY_PAGE_UP)
        );
        assert_eq!(
            keycode_to_hid(PhysicalKeyCode::PageDown),
            Some(hid::KEY_PAGE_DOWN)
        );
        assert_eq!(
            keycode_to_hid(PhysicalKeyCode::Insert),
            Some(hid::KEY_INSERT)
        );
        assert_eq!(
            keycode_to_hid(PhysicalKeyCode::SuperLeft),
            Some(hid::KEY_LEFT_GUI)
        );
        assert_eq!(
            keycode_to_hid(PhysicalKeyCode::ControlLeft),
            Some(hid::KEY_LEFT_CTRL)
        );
    }

    #[test]
    fn keycode_to_hid_maps_digits_numpad_arrows_and_returns_none_for_unmapped() {
        assert_eq!(keycode_to_hid(PhysicalKeyCode::Digit0), Some(hid::KEY_0));
        assert_eq!(keycode_to_hid(PhysicalKeyCode::Digit9), Some(hid::KEY_9));
        assert_eq!(keycode_to_hid(PhysicalKeyCode::Numpad0), Some(0x62));
        assert_eq!(keycode_to_hid(PhysicalKeyCode::NumpadDecimal), Some(0x63));
        assert_eq!(keycode_to_hid(PhysicalKeyCode::ArrowUp), Some(0x52));
        assert_eq!(keycode_to_hid(PhysicalKeyCode::ArrowDown), Some(0x51));
        assert_eq!(keycode_to_hid(PhysicalKeyCode::ArrowLeft), Some(0x50));
        assert_eq!(keycode_to_hid(PhysicalKeyCode::ArrowRight), Some(0x4F));
        assert_eq!(keycode_to_hid(PhysicalKeyCode::F1), Some(0x3A));
        assert_eq!(keycode_to_hid(PhysicalKeyCode::F12), Some(hid::KEY_F12));
        assert_eq!(keycode_to_hid(PhysicalKeyCode::ContextMenu), Some(0x65));
        assert_eq!(keycode_to_hid(PhysicalKeyCode::Fn), None);
    }
}
