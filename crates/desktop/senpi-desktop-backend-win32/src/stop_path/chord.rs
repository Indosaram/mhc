//! The configured stop chord as `RegisterHotKey` takes it: the `MOD_*` flags
//! of the chord's modifiers plus one layout-independent virtual key, and the
//! matcher the keyboard-hook fallback finds it with. Pure, so both are tested
//! on every host.

use senpi_desktop_core::keys::{parse_key, KeyName};
use senpi_desktop_safety::{Chord, StopPathError};

use crate::input::keys::{latin_fallback, named_virtual_key};

/// Windows spelling of the default stop chord (`computer.stopHotkey`).
pub const DEFAULT_STOP_CHORD: &str = "ctrl+alt+shift+escape";

pub const MOD_ALT: u32 = 0x0001;
pub const MOD_CONTROL: u32 = 0x0002;
pub const MOD_SHIFT: u32 = 0x0004;
pub const MOD_WIN: u32 = 0x0008;
/// Holding the chord down fires once, not once per auto-repeat.
pub const MOD_NOREPEAT: u32 = 0x4000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hotkey {
    /// `MOD_*` flags of the chord's modifiers (without `MOD_NOREPEAT`).
    pub modifiers: u32,
    pub vk: u32,
}

impl Hotkey {
    /// Maps `chord` to `RegisterHotKey`'s modifiers and virtual key.
    ///
    /// # Errors
    /// [`StopPathError::InvalidChord`] unless the chord is at least one
    /// modifier plus exactly one key with a layout-independent virtual key
    /// (a named key, an ASCII letter, or a digit). A hotkey swallows its key
    /// system-wide, so a modifier-less chord would steal a plain key from
    /// every application.
    pub fn parse(chord: &Chord) -> Result<Self, StopPathError> {
        let invalid = || StopPathError::InvalidChord(chord.to_string());
        let mut modifiers = 0;
        let mut trigger = None;
        for name in chord.keys() {
            let key = parse_key(name).map_err(|_| invalid())?;
            match key {
                KeyName::Ctrl => modifiers |= MOD_CONTROL,
                KeyName::Alt => modifiers |= MOD_ALT,
                KeyName::Shift => modifiers |= MOD_SHIFT,
                KeyName::Meta => modifiers |= MOD_WIN,
                other => {
                    let vk = trigger_virtual_key(other).ok_or_else(invalid)?;
                    if trigger.replace(vk).is_some() {
                        return Err(invalid());
                    }
                }
            }
        }
        match (modifiers, trigger) {
            (0, _) | (_, None) => Err(invalid()),
            (modifiers, Some(vk)) => Ok(Self { modifiers, vk }),
        }
    }
}

/// Finds presses of one chord in the key events a keyboard hook sees, with the
/// rules of `RegisterHotKey`: exactly the chord's modifiers are down when its
/// key goes down, and auto-repeat does not count (`MOD_NOREPEAT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChordWatch {
    hotkey: Hotkey,
    held: bool,
}

impl ChordWatch {
    #[must_use]
    pub const fn new(hotkey: Hotkey) -> Self {
        Self {
            hotkey,
            held: false,
        }
    }

    /// Whether this transition of `vk` presses the chord while `modifiers`
    /// (`MOD_*` flags) are down. Any other key event ends the hold, so a
    /// release the hook never saw (a secure desktop, an elevated window in
    /// front) cannot hide the next press.
    pub fn pressed(&mut self, vk: u32, down: bool, modifiers: u32) -> bool {
        let chord = down && vk == self.hotkey.vk && modifiers == self.hotkey.modifiers;
        let repeat = std::mem::replace(&mut self.held, chord);
        chord && !repeat
    }
}

/// Letters and digits have the same virtual key on every layout; other
/// characters move between layouts and are refused.
fn trigger_virtual_key(key: KeyName) -> Option<u32> {
    match key {
        KeyName::Char(character) => latin_fallback(character).map(u32::from),
        named => named_virtual_key(named).map(u32::from),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::keys::{VK_CONTROL, VK_ESCAPE, VK_F1};

    fn parse(chord: &str) -> Result<Hotkey, StopPathError> {
        Hotkey::parse(&Chord::parse(chord).unwrap())
    }

    #[test]
    fn default_chord_maps_to_ctrl_alt_shift_escape() {
        assert_eq!(
            parse(DEFAULT_STOP_CHORD),
            Ok(Hotkey {
                modifiers: MOD_CONTROL | MOD_ALT | MOD_SHIFT,
                vk: u32::from(VK_ESCAPE),
            })
        );
    }

    #[test]
    fn letters_digits_and_named_keys_are_layout_independent_triggers() {
        assert_eq!(parse("ctrl+alt+k").map(|hotkey| hotkey.vk), Ok(0x4B));
        assert_eq!(parse("win+shift+7").map(|hotkey| hotkey.vk), Ok(0x37));
        assert_eq!(
            parse("meta+f1"),
            Ok(Hotkey {
                modifiers: MOD_WIN,
                vk: u32::from(VK_F1)
            })
        );
    }

    const ESCAPE: u32 = VK_ESCAPE as u32;
    const ALL: u32 = MOD_CONTROL | MOD_ALT | MOD_SHIFT;

    fn watch() -> ChordWatch {
        ChordWatch::new(parse(DEFAULT_STOP_CHORD).expect("the default chord is valid"))
    }

    #[test]
    fn the_watch_reports_a_held_chord_once_and_again_after_its_release() {
        let mut watch = watch();
        assert!(watch.pressed(ESCAPE, true, ALL));
        assert!(!watch.pressed(ESCAPE, true, ALL), "auto-repeat");
        assert!(!watch.pressed(ESCAPE, false, ALL));
        assert!(watch.pressed(ESCAPE, true, ALL));
    }

    #[test]
    fn the_watch_needs_exactly_the_chord() {
        let mut watch = watch();
        for (vk, down, modifiers) in [
            (ESCAPE, true, 0),
            (ESCAPE, true, MOD_CONTROL | MOD_SHIFT),
            (ESCAPE, true, ALL | MOD_WIN),
            (ESCAPE, false, ALL),
            (u32::from(VK_F1), true, ALL),
        ] {
            assert!(
                !watch.pressed(vk, down, modifiers),
                "{vk} {down} {modifiers}"
            );
        }
        assert!(watch.pressed(ESCAPE, true, ALL));
    }

    #[test]
    fn a_release_the_watch_never_saw_does_not_hide_the_next_press() {
        let mut watch = watch();
        assert!(watch.pressed(ESCAPE, true, ALL));
        // The releases went to a secure desktop; the user presses it again.
        assert!(!watch.pressed(u32::from(VK_CONTROL), true, 0));
        assert!(watch.pressed(ESCAPE, true, ALL));
    }

    #[test]
    fn chords_registerhotkey_cannot_hold_are_invalid() {
        for chord in [
            "escape",
            "ctrl+alt+shift",
            "ctrl+a+b",
            "ctrl+alt+;",
            "ctrl+alt+bogus",
        ] {
            assert_eq!(
                parse(chord),
                Err(StopPathError::InvalidChord(chord.to_owned())),
                "{chord}"
            );
        }
    }
}
