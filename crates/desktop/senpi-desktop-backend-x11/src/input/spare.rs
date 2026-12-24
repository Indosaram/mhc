//! Characters the keyboard layout lacks: a keycode without keysyms carries
//! each one while the text is typed, and is emptied again afterwards. Only
//! empty keycodes are ever changed, so no key of the user's changes meaning.

use senpi_desktop_core::error::{CoreResult, DesktopError};
use xkeysym::Keysym;

use super::keys::{Layout, TextKey};
use super::server::InputServer;
use super::X11Input;

/// A spare keycode and the keysym this backend put on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Binding {
    code: u8,
    keysym: u32,
}

/// Refuses a text that needs a spare keycode when there is none.
///
/// # Errors
/// `InvalidKey` naming the first keysym that has no key.
pub fn check(layout: &Layout, keys: &[TextKey]) -> CoreResult<()> {
    let missing = keys.iter().find_map(|key| match key {
        TextKey::Missing(keysym) => Some(*keysym),
        TextKey::Mapped(_) => None,
    });
    match missing {
        Some(keysym) if layout.spare_codes().is_empty() => Err(no_spare(keysym)),
        _ => Ok(()),
    }
}

fn no_spare(keysym: u32) -> DesktopError {
    DesktopError::invalid_key(format!(
        "the X11 keyboard map has no keycode for keysym {keysym:#x} and no spare keycode to put it on"
    ))
}

impl<S: InputServer> X11Input<S> {
    /// The keycode typing `keysym`, the first of `upcoming`. When it has none
    /// yet, the spare keycodes are given to the next characters in need, as
    /// many as fit.
    ///
    /// # Errors
    /// `InvalidKey` when no keycode is spare any more; `InputFailed` when a
    /// request fails.
    pub(super) fn bound_code(&mut self, keysym: u32, upcoming: &[TextKey]) -> CoreResult<u8> {
        if let Some(code) = self.bound(keysym) {
            return Ok(code);
        }
        self.restore_keymap()?;
        // Read again: another program may have taken a keycode since.
        for code in self.layout()?.spare_codes() {
            let next = upcoming.iter().find_map(|key| match key {
                TextKey::Missing(keysym) if self.bound(*keysym).is_none() => Some(*keysym),
                TextKey::Missing(_) | TextKey::Mapped(_) => None,
            });
            let Some(keysym) = next else {
                break;
            };
            // Recorded first: a request that fails may still have arrived.
            self.bindings.push(Binding { code, keysym });
            // On both levels, so that Shift held by the user changes nothing.
            self.server.set_keysyms(code, &[keysym, keysym])?;
        }
        self.bound(keysym).ok_or_else(|| no_spare(keysym))
    }

    fn bound(&self, keysym: u32) -> Option<u8> {
        self.bindings
            .iter()
            .find(|binding| binding.keysym == keysym)
            .map(|binding| binding.code)
    }

    /// Empties every keycode this backend bound, once clients had time to look
    /// up the keys sent through it. A keycode that carries something else by
    /// now belongs to whoever changed it and is left alone. One that could not
    /// be emptied stays recorded, for `release_all` to try again.
    ///
    /// # Errors
    /// The first request that failed; the rest were still attempted.
    pub(super) fn restore_keymap(&mut self) -> CoreResult<()> {
        if self.bindings.is_empty() {
            return Ok(());
        }
        self.server.await_key_lookups();
        let keymap = self.server.keymap().map_err(still_bound)?;
        let empty = vec![Keysym::NoSymbol.raw(); usize::from(keymap.keysyms_per_keycode).max(1)];
        let mut first_error = None;
        let server = &self.server;
        self.bindings.retain(|binding| {
            if keymap.first_keysym(binding.code) != Some(binding.keysym) {
                return false;
            }
            match server.set_keysyms(binding.code, &empty) {
                Ok(()) => false,
                Err(error) => {
                    first_error.get_or_insert(still_bound(error));
                    true
                }
            }
        });
        first_error.map_or(Ok(()), Err)
    }
}

fn still_bound(mut error: DesktopError) -> DesktopError {
    error.message = format!(
        "a keycode borrowed for typing could not be emptied again: {}",
        error.message
    );
    error
}
