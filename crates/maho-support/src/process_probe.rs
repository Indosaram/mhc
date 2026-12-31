//! Whether a process runs and when it started, read in process (no ps, tasklist or PowerShell).
//!
//! A pid alone does not identify a process, because systems reuse pids. A record that must find its
//! process again stores the pid with the start token of [`probe`].

#[cfg(any(windows, test))]
use std::io;

/// What [`probe`] found out about a pid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessProbe {
    /// No process has this pid.
    Dead,
    /// A process has this pid. On Unix this includes an exited process that its parent has not
    /// waited for; on Windows an exited process is [`Dead`](Self::Dead) even while a handle keeps
    /// its pid.
    Alive {
        /// Tells this process from a later one with the same pid. Compare the exact text, and only
        /// with a token of the same system: clock ticks since boot on Linux (field 22 of
        /// `/proc/<pid>/stat`), `<seconds>.<microseconds>` since the Unix epoch on macOS, a
        /// FILETIME in whole microseconds on Windows. `None` when the system does not tell, for
        /// example about another user's process.
        start: Option<String>,
        /// The start in milliseconds since the Unix epoch. On Linux it moves when the clock is set,
        /// so compare it with a tolerance.
        started_ms: Option<u64>,
    },
    /// The system did not answer. This is no proof of an exit: never delete or take over what the
    /// process owns.
    Unknown,
}

/// One process, told apart from a later one with the same pid by its start token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownProcess {
    pub pid: u32,
    /// The start token of [`probe`].
    pub start: String,
}

impl KnownProcess {
    /// The process that has `pid` now; `None` when there is none or the system does not tell its start.
    pub fn find(pid: u32) -> Option<Self> {
        match probe(pid) {
            ProcessProbe::Alive { start, .. } => start.map(|start| Self { pid, start }),
            ProcessProbe::Dead | ProcessProbe::Unknown => None,
        }
    }

    /// Whether the pid still names this process. On Unix an exited one counts until its parent
    /// waited for it.
    pub fn is_running(&self) -> bool {
        Self::find(self.pid).as_ref() == Some(self)
    }
}

/// Looks up `pid`. Pid 0 names no single process and is [`ProcessProbe::Unknown`].
pub fn probe(pid: u32) -> ProcessProbe {
    if pid == 0 {
        return ProcessProbe::Unknown;
    }
    #[cfg(unix)]
    {
        // A pid that does not fit the system's signed type cannot exist.
        let Ok(raw) = i32::try_from(pid) else {
            return ProcessProbe::Dead;
        };
        // Signal 0 is only checked, never sent.
        let signalled = nix::sys::signal::kill(nix::unistd::Pid::from_raw(raw), None);
        from_signal_check(signalled, || start_of(raw))
    }
    #[cfg(windows)]
    {
        probe_windows(pid)
    }
}

/// The start token and the start in milliseconds since the Unix epoch.
type Start = (Option<String>, Option<u64>);

fn alive((start, started_ms): Start) -> ProcessProbe {
    ProcessProbe::Alive { start, started_ms }
}

#[cfg(unix)]
fn from_signal_check(result: nix::Result<()>, start: impl FnOnce() -> Start) -> ProcessProbe {
    use nix::errno::Errno;
    match result {
        // EPERM: the process exists but belongs to another user.
        Ok(()) | Err(Errno::EPERM) => alive(start()),
        Err(Errno::ESRCH) => ProcessProbe::Dead,
        Err(_) => ProcessProbe::Unknown,
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn start_of(pid: i32) -> Start {
    let Some(ticks) = std::fs::read(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| start_ticks(&String::from_utf8_lossy(&stat)))
    else {
        return (None, None);
    };
    let started_ms = ticks.parse().ok().and_then(ticks_to_epoch_ms);
    (Some(ticks), started_ms)
}

/// Field 22 of `/proc/<pid>/stat`. Field 2 is the program name in parentheses and may itself hold
/// spaces and parentheses, so counting starts after the last one.
#[cfg(all(unix, not(target_os = "macos")))]
fn start_ticks(stat: &str) -> Option<String> {
    let (_, fields) = stat.rsplit_once(") ")?;
    fields.split_whitespace().nth(19).map(str::to_owned)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn ticks_to_epoch_ms(ticks: u64) -> Option<u64> {
    let boot_seconds: u64 = std::fs::read_to_string("/proc/stat")
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("btime ")?.trim().parse().ok())?;
    let per_second = nix::unistd::sysconf(nix::unistd::SysconfVar::CLK_TCK)
        .ok()
        .flatten()
        .and_then(|ticks| u64::try_from(ticks).ok())?;
    let since_boot = ticks.checked_mul(1000)?.checked_div(per_second)?;
    boot_seconds.checked_mul(1000)?.checked_add(since_boot)
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn start_of(pid: i32) -> Start {
    /// Also find a process that exited but was not waited for.
    const INCLUDE_ZOMBIES: u64 = 1;
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    // SAFETY: `info` is a live, writable buffer of exactly `size` bytes, and the call writes at
    // most that many.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            INCLUDE_ZOMBIES,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return (None, None);
    }
    // SAFETY: the struct holds only integers and integer arrays, was zeroed, and the kernel filled
    // all of it.
    let info = unsafe { info.assume_init() };
    let (seconds, micros) = (info.pbi_start_tvsec, info.pbi_start_tvusec);
    let started_ms = seconds
        .checked_mul(1000)
        .and_then(|ms| ms.checked_add(micros / 1000));
    (Some(format!("{seconds}.{micros:06}")), started_ms)
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn probe_windows(pid: u32) -> ProcessProbe {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        WaitForSingleObject,
    };

    // SAFETY: the call takes no pointers.
    let raw = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    };
    if raw.is_null() {
        return from_open_error(&io::Error::last_os_error());
    }
    // SAFETY: `raw` is a valid handle that was just opened here and has no other owner.
    let process = unsafe { OwnedHandle::from_raw_handle(raw) };
    // SAFETY: `process` is open for the whole call and was opened with PROCESS_SYNCHRONIZE.
    let wait = unsafe { WaitForSingleObject(process.as_raw_handle(), 0) };
    from_wait(wait, || {
        let mut created = FILETIME::default();
        let mut exited = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        // SAFETY: `process` is open for the whole call and was opened with
        // PROCESS_QUERY_LIMITED_INFORMATION; the four pointers are live, writable FILETIMEs.
        let ok = unsafe {
            GetProcessTimes(
                process.as_raw_handle(),
                &mut created,
                &mut exited,
                &mut kernel,
                &mut user,
            )
        };
        if ok == 0 {
            return (None, None);
        }
        filetime_start((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
    })
}

/// The answer for a pid that `OpenProcess` refused.
#[cfg(any(windows, test))]
fn from_open_error(error: &io::Error) -> ProcessProbe {
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_INVALID_PARAMETER: i32 = 87;
    match error.raw_os_error() {
        // The process exists but may not be opened, for example an elevated one.
        Some(ERROR_ACCESS_DENIED) => alive((None, None)),
        Some(ERROR_INVALID_PARAMETER) => ProcessProbe::Dead,
        _ => ProcessProbe::Unknown,
    }
}

/// The answer for the result of a wait of zero milliseconds on an open process.
#[cfg(any(windows, test))]
fn from_wait(result: u32, start: impl FnOnce() -> Start) -> ProcessProbe {
    const WAIT_OBJECT_0: u32 = 0;
    const WAIT_TIMEOUT: u32 = 258;
    match result {
        WAIT_OBJECT_0 => ProcessProbe::Dead,
        WAIT_TIMEOUT => alive(start()),
        _ => ProcessProbe::Unknown,
    }
}

/// The start token for a creation FILETIME (100 ns ticks since 1601). It drops the last digit: older
/// versions recorded the time that CIM reports, which stops at microseconds.
pub fn windows_start_token(ticks: u64) -> String {
    (ticks / 10 * 10).to_string()
}

/// Snapshot of a running Windows process whose executable name matched a prefix.
#[cfg(windows)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsProcessInfo {
    pub pid: u32,
    pub name: String,
    pub cwd: Option<std::path::PathBuf>,
    pub cmdline: Option<String>,
}

/// Lists running Windows processes (excluding the current process) whose executable name starts
/// with `exe_prefix` (ASCII case-insensitive), reading each accessible process's current working
/// directory and command line from its PEB via Win32 APIs. Processes that exit mid-scan or refuse
/// `OpenProcess` with `ERROR_ACCESS_DENIED` (another user or elevated session) are skipped.
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn windows_processes_with_prefix(exe_prefix: &str) -> Result<Vec<WindowsProcessInfo>, String> {
    use std::ffi::c_void;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::PathBuf;
    use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessBasicInformation};
    use windows_sys::Win32::Foundation::{INVALID_HANDLE_VALUE, UNICODE_STRING};
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PEB, PROCESS_BASIC_INFORMATION, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ,
        RTL_USER_PROCESS_PARAMETERS,
    };

    /// Matches Windows' `RTL_USER_PROCESS_PARAMETERS` layout through `CommandLine`, exposing
    /// `CurrentDirectory.DosPath` which `winternl.h` leaves inside `Reserved2`.
    #[repr(C)]
    struct RtlUserProcessParameters {
        reserved1: [u8; 16],
        reserved2_before_curdir: [*mut c_void; 5],
        current_directory_dos_path: UNICODE_STRING,
        current_directory_handle: *mut c_void,
        dll_path: UNICODE_STRING,
        image_path_name: UNICODE_STRING,
        command_line: UNICODE_STRING,
    }

    const _: () = assert!(
        std::mem::offset_of!(RtlUserProcessParameters, command_line)
            == std::mem::offset_of!(RTL_USER_PROCESS_PARAMETERS, CommandLine)
    );

    fn read_unicode_string(process: *mut c_void, us: UNICODE_STRING) -> Option<String> {
        let byte_len = usize::from(us.Length);
        if byte_len == 0 || !byte_len.is_multiple_of(2) || us.Buffer.is_null() {
            return None;
        }
        let mut buf = vec![0u16; byte_len / 2];
        let mut read = 0usize;
        // SAFETY: `process` is a live handle opened with `PROCESS_VM_READ`, `buf` has
        // `byte_len` writable bytes, and `read` is a valid local `usize`.
        let ok = unsafe {
            ReadProcessMemory(
                process,
                us.Buffer.cast(),
                buf.as_mut_ptr().cast(),
                byte_len,
                &mut read,
            )
        };
        if ok == 0 || read < byte_len {
            return None;
        }
        Some(String::from_utf16_lossy(&buf))
    }

    let prefix_lower = exe_prefix.to_ascii_lowercase();
    let own_pid = std::process::id();

    // SAFETY: `CreateToolhelp32Snapshot` takes no pointers.
    let raw_snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if raw_snap == INVALID_HANDLE_VALUE || raw_snap.is_null() {
        return Err(format!(
            "cannot list processes: {}",
            io::Error::last_os_error()
        ));
    }
    // SAFETY: `raw_snap` is a valid snapshot handle owned exclusively here.
    let snap = unsafe { OwnedHandle::from_raw_handle(raw_snap) };

    // SAFETY: `PROCESSENTRY32W` is a plain C struct where all-zero bytes are valid.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    let Ok(entry_size) = u32::try_from(std::mem::size_of::<PROCESSENTRY32W>()) else {
        return Err("cannot list processes: entry size overflow".to_owned());
    };
    entry.dwSize = entry_size;

    // SAFETY: `snap` is a valid snapshot handle and `entry` has `dwSize` set.
    let mut has_entry = unsafe { Process32FirstW(snap.as_raw_handle(), &mut entry) } != 0;
    let mut results = Vec::new();

    while has_entry {
        let pid = entry.th32ProcessID;
        if pid != 0 && pid != own_pid {
            let nul = entry
                .szExeFile
                .iter()
                .position(|&ch| ch == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..nul]);
            if name.to_ascii_lowercase().starts_with(&prefix_lower) {
                // SAFETY: `OpenProcess` takes no pointers.
                let raw_proc =
                    unsafe { OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid) };
                if !raw_proc.is_null() {
                    // SAFETY: `raw_proc` is a valid handle owned exclusively here.
                    let proc_handle = unsafe { OwnedHandle::from_raw_handle(raw_proc) };
                    // SAFETY: `PROCESS_BASIC_INFORMATION` is a plain C struct.
                    let mut pbi: PROCESS_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
                    let mut ret_len = 0u32;
                    let Ok(pbi_size) =
                        u32::try_from(std::mem::size_of::<PROCESS_BASIC_INFORMATION>())
                    else {
                        return Err("cannot inspect process: info size overflow".to_owned());
                    };
                    // SAFETY: `proc_handle` is open with `PROCESS_QUERY_INFORMATION`, and `pbi`
                    // and `ret_len` are valid writable locals.
                    let status = unsafe {
                        NtQueryInformationProcess(
                            proc_handle.as_raw_handle(),
                            ProcessBasicInformation,
                            (&raw mut pbi).cast(),
                            pbi_size,
                            &mut ret_len,
                        )
                    };
                    if status >= 0 && !pbi.PebBaseAddress.is_null() {
                        // SAFETY: `PEB` is a plain C struct.
                        let mut peb: PEB = unsafe { std::mem::zeroed() };
                        let mut read = 0usize;
                        // SAFETY: `proc_handle` is open with `PROCESS_VM_READ`; `peb` is a valid
                        // writable local.
                        let ok = unsafe {
                            ReadProcessMemory(
                                proc_handle.as_raw_handle(),
                                pbi.PebBaseAddress.cast(),
                                (&raw mut peb).cast(),
                                std::mem::size_of::<PEB>(),
                                &mut read,
                            )
                        };
                        if ok != 0
                            && read >= std::mem::size_of::<PEB>()
                            && !peb.ProcessParameters.is_null()
                        {
                            // SAFETY: `RtlUserProcessParameters` is a plain `#[repr(C)]` struct.
                            let mut params: RtlUserProcessParameters =
                                unsafe { std::mem::zeroed() };
                            let mut params_read = 0usize;
                            // SAFETY: `proc_handle` is open with `PROCESS_VM_READ`; `params` is a
                            // valid writable local.
                            let params_ok = unsafe {
                                ReadProcessMemory(
                                    proc_handle.as_raw_handle(),
                                    peb.ProcessParameters.cast(),
                                    (&raw mut params).cast(),
                                    std::mem::size_of::<RtlUserProcessParameters>(),
                                    &mut params_read,
                                )
                            };
                            if params_ok != 0
                                && params_read >= std::mem::size_of::<RtlUserProcessParameters>()
                            {
                                let cwd = read_unicode_string(
                                    proc_handle.as_raw_handle(),
                                    params.current_directory_dos_path,
                                )
                                .map(PathBuf::from);
                                let cmdline = read_unicode_string(
                                    proc_handle.as_raw_handle(),
                                    params.command_line,
                                );
                                results.push(WindowsProcessInfo {
                                    pid,
                                    name,
                                    cwd,
                                    cmdline,
                                });
                            }
                        }
                    }
                }
            }
        }
        // SAFETY: `snap` is a valid snapshot handle and `entry` is a valid writable local.
        has_entry = unsafe { Process32NextW(snap.as_raw_handle(), &mut entry) } != 0;
    }

    Ok(results)
}

#[cfg(any(windows, test))]
fn filetime_start(ticks: u64) -> Start {
    const UNIX_EPOCH_TICKS: u64 = 116_444_736_000_000_000;
    let started_ms = ticks
        .checked_sub(UNIX_EPOCH_TICKS)
        .map(|ticks| ticks / 10_000);
    (Some(windows_start_token(ticks)), started_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: (&str, u64) = ("token", 7);

    fn start() -> Start {
        (Some(START.0.to_owned()), Some(START.1))
    }

    /// This test program, listing its tests: a child that ends by itself on every system.
    fn short_child() -> std::process::Child {
        std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap()
    }

    #[test]
    fn own_process_is_alive_with_a_stable_token() {
        let own = probe(std::process::id());
        let ProcessProbe::Alive {
            start: Some(token),
            started_ms: Some(started_ms),
        } = &own
        else {
            panic!("{own:?}");
        };
        assert!(!token.is_empty());
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        // Linux knows the boot instant only to the second. An hour is far above any test run and
        // far below a wrong epoch or unit.
        assert!(*started_ms <= now + 2_000, "{started_ms} > {now}");
        assert!(now - 3_600_000 < *started_ms, "{started_ms} << {now}");

        let again = probe(std::process::id());
        assert!(
            matches!(&again, ProcessProbe::Alive { start: Some(second), .. } if second == token),
            "{own:?} then {again:?}"
        );
    }

    #[test]
    fn exited_and_reaped_child_is_dead() {
        let mut child = short_child();
        assert!(child.wait().unwrap().success());
        assert_eq!(probe(child.id()), ProcessProbe::Dead);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn exited_child_that_was_not_reaped_is_alive() {
        use nix::sys::wait::{Id, WaitPidFlag, waitid};
        let mut child = short_child();
        let pid = nix::unistd::Pid::from_raw(i32::try_from(child.id()).unwrap());
        waitid(Id::Pid(pid), WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT).unwrap();
        let seen = probe(child.id());
        child.wait().unwrap();
        assert!(
            matches!(seen, ProcessProbe::Alive { start: Some(_), .. }),
            "{seen:?}"
        );
    }

    #[test]
    fn pid_zero_is_unknown() {
        assert_eq!(probe(0), ProcessProbe::Unknown);
    }

    #[cfg(unix)]
    #[test]
    fn unix_pid_above_the_signed_range_is_dead() {
        // As a signed number this would address a process group.
        assert_eq!(probe(u32::MAX), ProcessProbe::Dead);
    }

    #[cfg(unix)]
    #[test]
    fn unix_errors_map_to_one_answer_each() {
        use nix::errno::Errno;
        for (result, expected) in [
            (Ok(()), alive(start())),
            (Err(Errno::EPERM), alive(start())),
            (Err(Errno::ESRCH), ProcessProbe::Dead),
            (Err(Errno::EINVAL), ProcessProbe::Unknown),
            (Err(Errno::ENOSYS), ProcessProbe::Unknown),
        ] {
            assert_eq!(from_signal_check(result, start), expected, "{result:?}");
        }
    }

    #[test]
    fn windows_open_errors_map_to_one_answer_each() {
        for (code, expected) in [
            // ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER.
            (5, alive((None, None))),
            (87, ProcessProbe::Dead),
            // Success, invalid handle, out of memory, no quota, no resources.
            (0, ProcessProbe::Unknown),
            (6, ProcessProbe::Unknown),
            (8, ProcessProbe::Unknown),
            (1816, ProcessProbe::Unknown),
            (1450, ProcessProbe::Unknown),
        ] {
            let error = io::Error::from_raw_os_error(code);
            assert_eq!(from_open_error(&error), expected, "{code}");
        }
        assert_eq!(
            from_open_error(&io::Error::other("no code")),
            ProcessProbe::Unknown
        );
    }

    #[test]
    fn windows_wait_results_map_to_one_answer_each() {
        for (result, expected) in [
            (0, ProcessProbe::Dead),
            (258, alive(start())),
            // WAIT_ABANDONED and WAIT_FAILED.
            (0x80, ProcessProbe::Unknown),
            (u32::MAX, ProcessProbe::Unknown),
        ] {
            assert_eq!(from_wait(result, start), expected, "{result}");
        }
    }

    #[test]
    fn windows_token_keeps_the_recorded_microseconds() {
        // 2026-01-01T00:00:00.1234567Z.
        assert_eq!(
            filetime_start(134_116_992_001_234_567),
            (
                Some("134116992001234560".to_owned()),
                Some(1_767_225_600_123)
            )
        );
        assert_eq!(filetime_start(9), (Some("0".to_owned()), None));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn linux_token_is_field_22_after_any_program_name() {
        let fields: Vec<String> = (3..=52).map(|field| field.to_string()).collect();
        let stat = format!("41 (a) b (c) {}\n", fields.join(" "));
        assert_eq!(start_ticks(&stat).as_deref(), Some("22"));
        assert_eq!(start_ticks("41 (cut) S 1 2"), None);
        assert_eq!(start_ticks(""), None);
    }
}
