//! Whether the interactive session is behind the lock screen or the UAC
//! prompt. Both move input to another desktop of the window station: only
//! `Default` takes the user's applications, and a normal process is denied the
//! secure one. The mapping is pure and tested on every host.

use std::io;

const DEFAULT_DESKTOP: &str = "Default";
/// `ERROR_ACCESS_DENIED` (winerror.h).
const ACCESS_DENIED: i32 = 5;

/// What the name of the desktop that receives input, or the error of opening
/// it, says about the lock; `None` when the state is unknown.
pub fn is_locked(input_desktop: &io::Result<String>) -> Option<bool> {
    match input_desktop {
        Ok(name) => Some(!name.eq_ignore_ascii_case(DEFAULT_DESKTOP)),
        Err(error) => (error.raw_os_error() == Some(ACCESS_DENIED)).then_some(true),
    }
}

#[cfg(target_os = "windows")]
pub(crate) use probe::screen_locked;

#[cfg(target_os = "windows")]
mod probe {
    use std::io;

    use senpi_desktop_core::error::{CoreResult, DesktopError};
    use windows_sys::Win32::System::StationsAndDesktops::{
        CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, DESKTOP_READOBJECTS, HDESK,
        UOI_NAME,
    };

    /// Longest desktop name read, in UTF-16 units.
    const NAME_UNITS: usize = 256;

    struct Desktop(HDESK);

    impl Drop for Desktop {
        fn drop(&mut self) {
            // SAFETY: [FFI] the handle came from a successful
            // `OpenInputDesktop`, is owned only here, and is closed once. A
            // failed close leaves nothing to recover.
            unsafe { CloseDesktop(self.0) };
        }
    }

    /// # Errors
    /// `Internal` when the input desktop cannot be read, as in a process
    /// outside the interactive window station: the lock state is unknown.
    pub(crate) fn screen_locked() -> CoreResult<bool> {
        let input_desktop = input_desktop_name();
        super::is_locked(&input_desktop).ok_or_else(|| {
            DesktopError::internal(match input_desktop {
                Ok(name) => format!("the lock state of desktop '{name}' is unknown"),
                Err(error) => format!("the input desktop cannot be read: {error}"),
            })
        })
    }

    fn input_desktop_name() -> io::Result<String> {
        // SAFETY: [FFI] plain value arguments; the result is checked for null
        // before use.
        let raw = unsafe { OpenInputDesktop(0, 0, DESKTOP_READOBJECTS) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let desktop = Desktop(raw);
        let mut name = [0_u16; NAME_UNITS];
        let bytes = u32::try_from(size_of_val(&name)).map_err(io::Error::other)?;
        let mut needed = 0_u32;
        // SAFETY: [Out-of-bounds] `desktop` holds a live handle, `name` spans
        // exactly `bytes` writable bytes, and `needed` is a valid out slot.
        let read = unsafe {
            GetUserObjectInformationW(
                desktop.0,
                UOI_NAME,
                name.as_mut_ptr().cast(),
                bytes,
                &raw mut needed,
            )
        };
        if read == 0 {
            return Err(io::Error::last_os_error());
        }
        let units = name
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(NAME_UNITS);
        Ok(String::from_utf16_lossy(&name[..units]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_default_desktop_is_unlocked() {
        for (name, locked) in [
            ("Default", false),
            ("default", false),
            ("Winlogon", true),
            ("Screen-saver", true),
        ] {
            assert_eq!(is_locked(&Ok(name.to_owned())), Some(locked), "{name}");
        }
    }

    #[test]
    fn a_denied_input_desktop_is_locked_and_other_failures_are_unknown() {
        let failed = |code| Err(io::Error::from_raw_os_error(code));
        assert_eq!(is_locked(&failed(ACCESS_DENIED)), Some(true));
        // ERROR_INVALID_FUNCTION: no interactive window station (a service).
        assert_eq!(is_locked(&failed(1)), None);
    }
}
