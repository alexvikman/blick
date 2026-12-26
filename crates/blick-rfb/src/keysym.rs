//! Keyboard translation from GPUI key events to X11 keysyms for macOS Screen Sharing / ARD.
//!
//! Supports:
//! - Full ASCII and Unicode characters (`0x0100_0000 | codepoint`, including Swedish `åäöÅÄÖ`).
//! - Modifier keys (`Shift`, `Control`, `Option/Alt`, `Command/Super`).
//! - Configurable Windows -> macOS modifier remapping (`Ctrl -> Command` or `Win -> Command`).

/// Standard X11 keysym constants used by RFB `KeyEvent` (RFC 6143 §7.5.4).
pub mod x11 {
    pub const BACKSPACE: u32 = 0xff08;
    pub const TAB: u32 = 0xff09;
    pub const RETURN: u32 = 0xff0d;
    pub const ESCAPE: u32 = 0xff1b;
    pub const HOME: u32 = 0xff50;
    pub const LEFT: u32 = 0xff51;
    pub const UP: u32 = 0xff52;
    pub const RIGHT: u32 = 0xff53;
    pub const DOWN: u32 = 0xff54;
    pub const PAGE_UP: u32 = 0xff55;
    pub const PAGE_DOWN: u32 = 0xff56;
    pub const END: u32 = 0xff57;
    pub const INSERT: u32 = 0xff63;
    pub const DELETE: u32 = 0xffff;

    pub const F1: u32 = 0xffbe;
    pub const F2: u32 = 0xffbf;
    pub const F3: u32 = 0xffc0;
    pub const F4: u32 = 0xffc1;
    pub const F5: u32 = 0xffc2;
    pub const F6: u32 = 0xffc3;
    pub const F7: u32 = 0xffc4;
    pub const F8: u32 = 0xffc5;
    pub const F9: u32 = 0xffc6;
    pub const F10: u32 = 0xffc7;
    pub const F11: u32 = 0xffc8;
    pub const F12: u32 = 0xffc9;

    pub const SHIFT_L: u32 = 0xffe1;
    pub const SHIFT_R: u32 = 0xffe2;
    pub const CONTROL_L: u32 = 0xffe3;
    pub const CONTROL_R: u32 = 0xffe4;
    pub const CAPS_LOCK: u32 = 0xffe5;
    pub const META_L: u32 = 0xffe7;
    pub const ALT_L: u32 = 0xffe9;
    pub const ALT_R: u32 = 0xffea;
    pub const SUPER_L: u32 = 0xffeb;
    pub const SUPER_R: u32 = 0xffec;

    // XF86 media & brightness keysyms
    pub const XF86_MON_BRIGHTNESS_UP: u32 = 0x1008_ff02;
    pub const XF86_MON_BRIGHTNESS_DOWN: u32 = 0x1008_ff03;
    pub const XF86_AUDIO_LOWER_VOLUME: u32 = 0x1008_ff11;
    pub const XF86_AUDIO_MUTE: u32 = 0x1008_ff12;
    pub const XF86_AUDIO_RAISE_VOLUME: u32 = 0x1008_ff13;
    pub const XF86_AUDIO_PLAY: u32 = 0x1008_ff14;
    pub const XF86_AUDIO_PREV: u32 = 0x1008_ff16;
    pub const XF86_AUDIO_NEXT: u32 = 0x1008_ff17;
}

/// macOS Carbon virtual key codes (`CGKeyCode` / `HIToolbox Events.h`) used by
/// Apple `RFB 003.889` `0x17` (`kind = 12`) hardware key events.
pub mod mac_keycode {
    pub const A: u16 = 0x00;
    pub const S: u16 = 0x01;
    pub const D: u16 = 0x02;
    pub const F: u16 = 0x03;
    pub const H: u16 = 0x04;
    pub const G: u16 = 0x05;
    pub const Z: u16 = 0x06;
    pub const X: u16 = 0x07;
    pub const C: u16 = 0x08;
    pub const V: u16 = 0x09;
    pub const B: u16 = 0x0b;
    pub const Q: u16 = 0x0c;
    pub const W: u16 = 0x0d;
    pub const E: u16 = 0x0e;
    pub const R: u16 = 0x0f;
    pub const Y: u16 = 0x10;
    pub const T: u16 = 0x11;
    pub const NUM_1: u16 = 0x12;
    pub const NUM_2: u16 = 0x13;
    pub const NUM_3: u16 = 0x14;
    pub const NUM_4: u16 = 0x15;
    pub const NUM_6: u16 = 0x16;
    pub const NUM_5: u16 = 0x17;
    pub const NUM_9: u16 = 0x19;
    pub const NUM_7: u16 = 0x1a;
    pub const NUM_8: u16 = 0x1c;
    pub const NUM_0: u16 = 0x1d;
    pub const O: u16 = 0x1f;
    pub const U: u16 = 0x20;
    pub const I: u16 = 0x22;
    pub const P: u16 = 0x23;
    pub const RETURN: u16 = 0x24;
    pub const L: u16 = 0x25;
    pub const J: u16 = 0x26;
    pub const K: u16 = 0x28;
    pub const N: u16 = 0x2d;
    pub const M: u16 = 0x2e;
    pub const TAB: u16 = 0x30;
    pub const SPACE: u16 = 0x31;
    pub const BACKSPACE: u16 = 0x33;
    pub const ESCAPE: u16 = 0x35;
    pub const COMMAND_R: u16 = 0x36;
    pub const COMMAND_L: u16 = 0x37;
    pub const SHIFT_L: u16 = 0x38;
    pub const CAPS_LOCK: u16 = 0x39;
    pub const OPTION_L: u16 = 0x3a;
    pub const CONTROL_L: u16 = 0x3b;
    pub const SHIFT_R: u16 = 0x3c;
    pub const OPTION_R: u16 = 0x3d;
    pub const CONTROL_R: u16 = 0x3e;
    pub const VOLUME_UP: u16 = 0x48;
    pub const VOLUME_DOWN: u16 = 0x49;
    pub const MUTE: u16 = 0x4a;

    pub const F5: u16 = 0x60;
    pub const F6: u16 = 0x61;
    pub const F7: u16 = 0x62;
    pub const F3: u16 = 0x63;
    pub const F8: u16 = 0x64;
    pub const F9: u16 = 0x65;
    pub const F11: u16 = 0x67;
    pub const F14: u16 = 0x6b;
    pub const F10: u16 = 0x6d;
    pub const F12: u16 = 0x6f;
    pub const F15: u16 = 0x71;
    pub const HOME: u16 = 0x73;
    pub const PAGE_UP: u16 = 0x74;
    pub const FORWARD_DELETE: u16 = 0x75;
    pub const F4: u16 = 0x76;
    pub const END: u16 = 0x77;
    pub const F2: u16 = 0x78;
    pub const PAGE_DOWN: u16 = 0x79;
    pub const F1: u16 = 0x7a;
    pub const LEFT: u16 = 0x7b;
    pub const RIGHT: u16 = 0x7c;
    pub const DOWN: u16 = 0x7d;
    pub const UP: u16 = 0x7e;
}

/// Map layout-invariant X11 keysyms (modifiers, navigation, editing, function keys, Space)
/// to their exact macOS Carbon `CGKeyCode`.
pub fn keysym_to_mac_keycode(keysym: u32) -> Option<u16> {
    match keysym {
        x11::BACKSPACE => Some(mac_keycode::BACKSPACE),
        x11::TAB => Some(mac_keycode::TAB),
        x11::RETURN => Some(mac_keycode::RETURN),
        x11::ESCAPE => Some(mac_keycode::ESCAPE),
        0x20 => Some(mac_keycode::SPACE),
        x11::DELETE => Some(mac_keycode::FORWARD_DELETE),
        x11::HOME => Some(mac_keycode::HOME),
        x11::END => Some(mac_keycode::END),
        x11::PAGE_UP => Some(mac_keycode::PAGE_UP),
        x11::PAGE_DOWN => Some(mac_keycode::PAGE_DOWN),
        x11::LEFT => Some(mac_keycode::LEFT),
        x11::RIGHT => Some(mac_keycode::RIGHT),
        x11::DOWN => Some(mac_keycode::DOWN),
        x11::UP => Some(mac_keycode::UP),
        x11::XF86_AUDIO_RAISE_VOLUME => Some(mac_keycode::VOLUME_UP),
        x11::XF86_AUDIO_LOWER_VOLUME => Some(mac_keycode::VOLUME_DOWN),
        x11::XF86_AUDIO_MUTE => Some(mac_keycode::MUTE),
        x11::XF86_MON_BRIGHTNESS_DOWN => Some(mac_keycode::F14),
        x11::XF86_MON_BRIGHTNESS_UP => Some(mac_keycode::F15),
        x11::F1 => Some(mac_keycode::F1),
        x11::F2 => Some(mac_keycode::F2),
        x11::F3 => Some(mac_keycode::F3),
        x11::F4 => Some(mac_keycode::F4),
        x11::F5 => Some(mac_keycode::F5),
        x11::F6 => Some(mac_keycode::F6),
        x11::F7 => Some(mac_keycode::F7),
        x11::F8 => Some(mac_keycode::F8),
        x11::F9 => Some(mac_keycode::F9),
        x11::F10 => Some(mac_keycode::F10),
        x11::F11 => Some(mac_keycode::F11),
        x11::F12 => Some(mac_keycode::F12),
        x11::SHIFT_L => Some(mac_keycode::SHIFT_L),
        x11::SHIFT_R => Some(mac_keycode::SHIFT_R),
        x11::CONTROL_L => Some(mac_keycode::CONTROL_L),
        x11::CONTROL_R => Some(mac_keycode::CONTROL_R),
        x11::CAPS_LOCK => Some(mac_keycode::CAPS_LOCK),
        x11::ALT_L => Some(mac_keycode::OPTION_L),
        x11::ALT_R => Some(mac_keycode::OPTION_R),
        x11::SUPER_L | x11::META_L => Some(mac_keycode::COMMAND_L),
        x11::SUPER_R => Some(mac_keycode::COMMAND_R),
        _ => None,
    }
}

/// Map a GPUI `key` name to a layout-safe macOS `CGKeyCode` for `0x17` (`kind = 12`) hardware
/// key delivery.
///
/// Always maps non-printable control/navigation/function/modifier keys. Maps QWERTY alphanumeric
/// keys (`a-z`, `0-9`) only during shortcut chords (`Cmd`/`Ctrl`/`Option`) so normal text entry
/// (including Swedish `åäö` and AltGr punctuation) continues to deliver exact Unicode characters
/// regardless of whether the remote Mac's layout differs from the local keyboard.
pub fn gpui_key_to_mac_keycode(key: &str, shortcut_chord: bool) -> Option<u16> {
    let named = match key {
        "backspace" => Some(mac_keycode::BACKSPACE),
        "tab" => Some(mac_keycode::TAB),
        "enter" | "return" => Some(mac_keycode::RETURN),
        "escape" => Some(mac_keycode::ESCAPE),
        "space" => Some(mac_keycode::SPACE),
        "delete" => Some(mac_keycode::FORWARD_DELETE),
        "home" => Some(mac_keycode::HOME),
        "end" => Some(mac_keycode::END),
        "pageup" => Some(mac_keycode::PAGE_UP),
        "pagedown" => Some(mac_keycode::PAGE_DOWN),
        "left" => Some(mac_keycode::LEFT),
        "right" => Some(mac_keycode::RIGHT),
        "down" => Some(mac_keycode::DOWN),
        "up" => Some(mac_keycode::UP),
        "f1" => Some(mac_keycode::F1),
        "f2" => Some(mac_keycode::F2),
        "f3" => Some(mac_keycode::F3),
        "f4" => Some(mac_keycode::F4),
        "f5" => Some(mac_keycode::F5),
        "f6" => Some(mac_keycode::F6),
        "f7" => Some(mac_keycode::F7),
        "f8" => Some(mac_keycode::F8),
        "f9" => Some(mac_keycode::F9),
        "f10" => Some(mac_keycode::F10),
        "f11" => Some(mac_keycode::F11),
        "f12" => Some(mac_keycode::F12),
        "capslock" => Some(mac_keycode::CAPS_LOCK),
        _ => None,
    };
    if named.is_some() {
        return named;
    }

    if !shortcut_chord {
        return None;
    }

    match key.to_ascii_lowercase().as_str() {
        "a" => Some(mac_keycode::A),
        "b" => Some(mac_keycode::B),
        "c" => Some(mac_keycode::C),
        "d" => Some(mac_keycode::D),
        "e" => Some(mac_keycode::E),
        "f" => Some(mac_keycode::F),
        "g" => Some(mac_keycode::G),
        "h" => Some(mac_keycode::H),
        "i" => Some(mac_keycode::I),
        "j" => Some(mac_keycode::J),
        "k" => Some(mac_keycode::K),
        "l" => Some(mac_keycode::L),
        "m" => Some(mac_keycode::M),
        "n" => Some(mac_keycode::N),
        "o" => Some(mac_keycode::O),
        "p" => Some(mac_keycode::P),
        "q" => Some(mac_keycode::Q),
        "r" => Some(mac_keycode::R),
        "s" => Some(mac_keycode::S),
        "t" => Some(mac_keycode::T),
        "u" => Some(mac_keycode::U),
        "v" => Some(mac_keycode::V),
        "w" => Some(mac_keycode::W),
        "x" => Some(mac_keycode::X),
        "y" => Some(mac_keycode::Y),
        "z" => Some(mac_keycode::Z),
        "0" => Some(mac_keycode::NUM_0),
        "1" => Some(mac_keycode::NUM_1),
        "2" => Some(mac_keycode::NUM_2),
        "3" => Some(mac_keycode::NUM_3),
        "4" => Some(mac_keycode::NUM_4),
        "5" => Some(mac_keycode::NUM_5),
        "6" => Some(mac_keycode::NUM_6),
        "7" => Some(mac_keycode::NUM_7),
        "8" => Some(mac_keycode::NUM_8),
        "9" => Some(mac_keycode::NUM_9),
        _ => None,
    }
}

/// Modifier key state snapshot used to keep the remote Mac's modifiers synchronized.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModifierState {
    pub shift: bool,
    pub control: bool,
    pub alt: bool,
    pub super_key: bool,
}

impl ModifierState {
    /// Remap local Windows modifiers onto macOS remote modifiers if desired.
    ///
    /// When `ctrl_to_command` is true on Windows, local `Ctrl` drives remote `Super_L` (`Cmd`)
    /// and local `Super` drives remote `Control_L`, making `Ctrl+C/V/W/T/Tab` feel natural.
    pub fn map_for_remote_mac(self, is_windows_client: bool, ctrl_to_command: bool) -> Self {
        if is_windows_client && ctrl_to_command {
            Self {
                shift: self.shift,
                control: self.super_key,
                alt: self.alt,
                super_key: self.control,
            }
        } else {
            self
        }
    }

    /// Compute the modifier key transitions (`(keysym, down)`) required to move from `prev` to `self`.
    pub fn diff_events(prev: Self, next: Self) -> Vec<(u32, bool)> {
        let mut events = Vec::new();
        if prev.shift != next.shift {
            events.push((x11::SHIFT_L, next.shift));
        }
        if prev.control != next.control {
            events.push((x11::CONTROL_L, next.control));
        }
        if prev.alt != next.alt {
            events.push((x11::ALT_L, next.alt));
        }
        if prev.super_key != next.super_key {
            events.push((x11::SUPER_L, next.super_key));
        }
        events
    }
}

/// Convert a single Unicode character to its X11 keysym (RFC 6143 / X11 Unicode convention).
pub fn char_to_keysym(ch: char) -> Option<u32> {
    let cp = ch as u32;
    if (0x20..=0x7e).contains(&cp) || (0xa0..=0xff).contains(&cp) {
        // Printable ASCII and Latin-1 (includes `å`, `ä`, `ö`, `Å`, `Ä`, `Ö`, `§`, `´`, `¨`, `£`, `¥`).
        Some(cp)
    } else if cp > 0xff && cp <= 0x0010_ffff {
        // Unicode keysym convention supported by macOS screensharingd.
        Some(0x0100_0000 | cp)
    } else {
        None
    }
}

/// Map a GPUI `key` name and optional produced `key_char` into an X11 keysym.
pub fn gpui_key_to_keysym(key: &str, key_char: Option<&str>) -> Option<u32> {
    gpui_key_to_keysym_for_mode(key, key_char, false)
}

/// Map a GPUI `key` name and optional produced `key_char` into an X11 keysym.
///
/// When `shortcut_chord` is `true` (e.g. `Cmd+C`, `Ctrl+C`, `Cmd+Shift+Z`), prefer the logical
/// base key (`'c'`, `'z'`) rather than ASCII control characters or Option-composed glyphs so
/// remote macOS shortcut matching receives the expected key.
pub fn gpui_key_to_keysym_for_mode(
    key: &str,
    key_char: Option<&str>,
    shortcut_chord: bool,
) -> Option<u32> {
    // 1. Named non-printable / control / navigation / function keys first.
    let named = match key {
        "backspace" => Some(x11::BACKSPACE),
        "tab" => Some(x11::TAB),
        "enter" | "return" => Some(x11::RETURN),
        "escape" => Some(x11::ESCAPE),
        "space" => Some(0x20),
        "delete" => Some(x11::DELETE),
        "insert" => Some(x11::INSERT),
        "home" => Some(x11::HOME),
        "end" => Some(x11::END),
        "pageup" => Some(x11::PAGE_UP),
        "pagedown" => Some(x11::PAGE_DOWN),
        "left" => Some(x11::LEFT),
        "up" => Some(x11::UP),
        "right" => Some(x11::RIGHT),
        "down" => Some(x11::DOWN),
        "f1" => Some(x11::F1),
        "f2" => Some(x11::F2),
        "audiovolumeup" => Some(x11::XF86_AUDIO_RAISE_VOLUME),
        "audiovolumedown" => Some(x11::XF86_AUDIO_LOWER_VOLUME),
        "audiovolumemute" => Some(x11::XF86_AUDIO_MUTE),
        "mediaplaypause" => Some(x11::XF86_AUDIO_PLAY),
        "mediatracknext" => Some(x11::XF86_AUDIO_NEXT),
        "mediatrackprevious" => Some(x11::XF86_AUDIO_PREV),
        "brightnessdown" => Some(x11::XF86_MON_BRIGHTNESS_DOWN),
        "brightnessup" => Some(x11::XF86_MON_BRIGHTNESS_UP),
        "f3" => Some(x11::F3),
        "f4" => Some(x11::F4),
        "f5" => Some(x11::F5),
        "f6" => Some(x11::F6),
        "f7" => Some(x11::F7),
        "f8" => Some(x11::F8),
        "f9" => Some(x11::F9),
        "f10" => Some(x11::F10),
        "f11" => Some(x11::F11),
        "f12" => Some(x11::F12),
        "capslock" => Some(x11::CAPS_LOCK),
        _ => None,
    };
    if named.is_some() {
        return named;
    }

    // 2. For Cmd/Ctrl shortcut chords, prefer the logical single-character key name (e.g. `c`, `v`,
    // `k`, `z`, `1`, `,`, `.`) rather than control chars (`\x03`) or Option-composed symbols.
    if shortcut_chord {
        let mut chars = key.chars();
        if let (Some(ch), None) = (chars.next(), chars.next())
            && !ch.is_control()
        {
            return char_to_keysym(ch);
        }
    }

    // 3. For normal text entry (including Swedish `åäö`, Shift+numbers `!@#$`, and AltGr/Option
    // composed characters `@`, `{`, `[`, `]`, `}`, `\`, `€`), prefer the produced OS character.
    if let Some(kc) = key_char {
        let mut chars = kc.chars();
        if let (Some(ch), None) = (chars.next(), chars.next())
            && !ch.is_control()
        {
            return char_to_keysym(ch);
        }
    }

    // 4. Fallback to the logical key name when it is a single character.
    let mut chars = key.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        return char_to_keysym(ch);
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_swedish_and_unicode_characters() {
        assert_eq!(gpui_key_to_keysym("å", Some("å")), Some('å' as u32));
        assert_eq!(gpui_key_to_keysym("ö", Some("Ö")), Some('Ö' as u32));
        assert_eq!(gpui_key_to_keysym("e", Some("€")), Some(0x0100_20ac));
    }

    #[test]
    fn maps_navigation_and_function_keys() {
        assert_eq!(gpui_key_to_keysym("enter", Some("\r")), Some(x11::RETURN));
        assert_eq!(gpui_key_to_keysym("escape", None), Some(x11::ESCAPE));
        assert_eq!(gpui_key_to_keysym("f12", None), Some(x11::F12));
        assert_eq!(gpui_key_to_keysym("c", None), Some(b'c' as u32));
    }

    #[test]
    fn remaps_windows_ctrl_to_macos_command() {
        let local = ModifierState {
            shift: false,
            control: true,
            alt: false,
            super_key: false,
        };
        let mapped = local.map_for_remote_mac(true, true);
        assert!(mapped.super_key);
        assert!(!mapped.control);
    }

    #[test]
    fn option_modifier_uses_alt_l_and_shortcut_chord_prefers_base_letter() {
        let evs = ModifierState::diff_events(
            ModifierState::default(),
            ModifierState {
                alt: true,
                super_key: true,
                ..Default::default()
            },
        );
        assert!(evs.contains(&(x11::ALT_L, true)));
        assert!(evs.contains(&(x11::SUPER_L, true)));

        // Ctrl+C with ETX control char should still map to 'c' in shortcut mode.
        assert_eq!(
            gpui_key_to_keysym_for_mode("c", Some("\u{0003}"), true),
            Some(b'c' as u32)
        );
        // Option+Cmd+z producing Ω should still map to 'z' in shortcut mode.
        assert_eq!(
            gpui_key_to_keysym_for_mode("z", Some("Ω"), true),
            Some(b'z' as u32)
        );
    }

    #[test]
    fn mac_keycode_maps_modifiers_specials_and_shortcut_alphanumerics_only() {
        assert_eq!(keysym_to_mac_keycode(x11::SUPER_L), Some(mac_keycode::COMMAND_L));
        assert_eq!(keysym_to_mac_keycode(x11::SHIFT_L), Some(mac_keycode::SHIFT_L));
        assert_eq!(keysym_to_mac_keycode(x11::CAPS_LOCK), Some(mac_keycode::CAPS_LOCK));
        assert_eq!(keysym_to_mac_keycode(x11::RETURN), Some(mac_keycode::RETURN));
        assert_eq!(keysym_to_mac_keycode(x11::F12), Some(mac_keycode::F12));
        // Non-shortcut letter returns None so normal text entry preserves exact Unicode/layout.
        assert_eq!(gpui_key_to_mac_keycode("c", false), None);
        assert_eq!(gpui_key_to_mac_keycode("å", false), None);
        // Shortcut chord maps QWERTY alphanumerics cleanly.
        assert_eq!(gpui_key_to_mac_keycode("c", true), Some(mac_keycode::C));
        assert_eq!(gpui_key_to_mac_keycode("9", true), Some(mac_keycode::NUM_9));
        // Named navigation & editing keys always map.
        assert_eq!(gpui_key_to_mac_keycode("delete", false), Some(mac_keycode::FORWARD_DELETE));
        assert_eq!(gpui_key_to_mac_keycode("left", false), Some(mac_keycode::LEFT));
    }
}
