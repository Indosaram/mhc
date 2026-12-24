//! The handles this process got from its caller on Windows: keeping them out of the processes it starts, and telling a
//! real console from a pipe that only looks like a terminal. Other systems need neither: a child's own stdio replaces
//! descriptors 0 to 2, and a terminal there is always usable.
use std::io;

/// Stops later child processes from receiving the handles of this process's caller behind its back. The caller hands its
/// own over inheritable, and Windows gives every inheritable handle to every child, whatever that child's own stdio is;
/// a long-lived one then keeps the caller's pipe open after this process ends. That goes for the standard handles and
/// for those this process knows nothing of: a shell whose output is captured passes its own output pipe on too.
/// `Stdio::inherit()` still works, because std gives the child an inheritable duplicate, and so does the console, which
/// a child gets without inheriting a handle.
///
/// Call it at startup, before another thread can be starting a process. The launcher and the payload each call it: a
/// payload cannot see the handle its launcher holds. Must not run in the internal roles: `windows_breakaway` in
/// maho-tool-child passes its standard handles on as they are.
pub fn make_inherited_handles_private() -> io::Result<()> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{
            STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
        };
        win32::make_unknown_handles_private();
        // `map` visits all three before the first error is returned.
        [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE]
            .map(|which| win32::std_handle(which).map_or(Ok(()), win32::make_private))
            .into_iter()
            .collect()
    }
    #[cfg(not(windows))]
    {
        Ok(())
    }
}

/// Whether the terminal UI can use stdin and stdout. `is_terminal` also accepts the pipes mintty (Git Bash) uses
/// without ConPTY, on which every console call fails.
pub fn has_console() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
        [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE]
            .into_iter()
            .all(|which| win32::std_handle(which).is_some_and(win32::is_console))
    }
    #[cfg(not(windows))]
    {
        true
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod win32 {
    use std::io;
    use windows_sys::Win32::Foundation::{
        GetHandleInformation, SetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT,
        INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::System::Console::{GetConsoleMode, GetStdHandle, STD_HANDLE};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};

    /// Handle values are multiples of four and are given out from the bottom, so at startup all are far below this.
    const LAST_HANDLE: usize = 0x4_0000;

    /// Best effort: Windows has no documented list of a process's handles, so every value is asked until all open
    /// handles were seen.
    pub(super) fn make_unknown_handles_private() {
        let mut open = 0;
        // SAFETY: the pseudo handle of this process is always valid and `open` is a live output.
        if unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut open) } == 0 {
            open = u32::MAX;
        }
        for value in (4..LAST_HANDLE).step_by(4) {
            if open == 0 {
                break;
            }
            let handle = value as HANDLE;
            let mut flags = 0;
            // SAFETY: `flags` is a live output; the kernel rejects a value that is not an open handle.
            if unsafe { GetHandleInformation(handle, &mut flags) } == 0 {
                continue;
            }
            open -= 1;
            if flags & HANDLE_FLAG_INHERIT != 0 {
                let _ = make_private(handle);
            }
        }
    }

    pub(super) fn std_handle(which: STD_HANDLE) -> Option<HANDLE> {
        // SAFETY: GetStdHandle has no preconditions; the process keeps owning the handle.
        present(unsafe { GetStdHandle(which) })
    }

    /// A process started without a standard stream has a null or invalid handle in its place.
    pub(super) fn present(handle: HANDLE) -> Option<HANDLE> {
        (!handle.is_null() && handle != INVALID_HANDLE_VALUE).then_some(handle)
    }

    pub(super) fn make_private(handle: HANDLE) -> io::Result<()> {
        // SAFETY: the call only changes a flag of the handle; the kernel rejects a value that is not an open handle.
        if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn is_console(handle: HANDLE) -> bool {
        let mut mode = 0;
        // SAFETY: `mode` is a live output; the call fails on a handle that is not a console.
        unsafe { GetConsoleMode(handle, &mut mode) != 0 }
    }
}

#[cfg(all(test, windows))]
#[allow(unsafe_code)]
mod tests {
    use super::*;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{
        GetHandleInformation, SetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT,
        INVALID_HANDLE_VALUE,
    };

    fn inheritable(handle: HANDLE) -> bool {
        let mut flags = 0;
        // SAFETY: the caller's handle is open and `flags` is a live output.
        assert_ne!(unsafe { GetHandleInformation(handle, &mut flags) }, 0);
        flags & HANDLE_FLAG_INHERIT != 0
    }

    #[test]
    fn a_handle_the_caller_left_inheritable_becomes_private_and_a_pipe_is_no_console() {
        let (reader, _writer) = std::io::pipe().expect("pipe");
        let handle = reader.as_raw_handle();
        // SAFETY: `handle` stays open for as long as `reader` lives.
        let marked =
            unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) };
        assert_ne!(marked, 0);
        assert!(inheritable(handle));

        make_inherited_handles_private().expect("private handles");

        assert!(!inheritable(handle));
        assert!(!win32::is_console(handle));
    }

    #[test]
    fn a_missing_standard_stream_is_skipped() {
        assert!(win32::present(std::ptr::null_mut()).is_none());
        assert!(win32::present(INVALID_HANDLE_VALUE).is_none());
    }
}
