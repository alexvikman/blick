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
}
