//! Windows process-tree termination without a job.
//!
//! A PTY child on Windows is rarely the process doing the work: Git Bash's `bash.exe` is a launcher
//! for `usr\bin\bash.exe`, and a shell runs each command as a separate Windows process. A session
//! normally ends them all through its job (see portable-pty's win/mod.rs). This walk over the process
//! table replaces the job when the system refused it, and for a command that runs on plain pipes.

use crate::signals::classify_terminate_error;
use std::ffi::c_void;
use std::io;

type Handle = *mut c_void;

const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
const PROCESS_TERMINATE: u32 = 0x0001;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const SYNCHRONIZE: u32 = 0x0010_0000;
const WAIT_OBJECT_0: u32 = 0;
const ERROR_ACCESS_DENIED: i32 = 5;
const ERROR_INVALID_PARAMETER: i32 = 87;
/// Passes over the process table; each pass adopts children spawned since the previous one. The
/// cap only bounds a tree that keeps spawning faster than it is terminated.
const MAX_PASSES: usize = 16;

#[repr(C)]
struct ProcessEntry32W {
    dw_size: u32,
    cnt_usage: u32,
    th32_process_id: u32,
    th32_default_heap_id: usize,
    th32_module_id: u32,
    cnt_threads: u32,
    th32_parent_process_id: u32,
    pc_pri_class_base: i32,
    dw_flags: u32,
    sz_exe_file: [u16; 260],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FileTime {
    low: u32,
    high: u32,
}

unsafe extern "system" {
    fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> Handle;
    fn Process32FirstW(snapshot: Handle, entry: *mut ProcessEntry32W) -> i32;
    fn Process32NextW(snapshot: Handle, entry: *mut ProcessEntry32W) -> i32;
    fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> Handle;
    fn TerminateProcess(process: Handle, exit_code: u32) -> i32;
    fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
    fn GetProcessTimes(
        process: Handle,
        creation: *mut FileTime,
        exit: *mut FileTime,
        kernel: *mut FileTime,
        user: *mut FileTime,
    ) -> i32;
    fn CloseHandle(object: Handle) -> i32;
}

/// An open process handle; holding it keeps the pid from being reused while the tree is walked.
struct Process {
    handle: Handle,
    created: u64,
}

impl Process {
    /// `None` when no process has this pid. One that may be seen but not terminated opens too, and its
    /// [`terminate`](Self::terminate) then fails.
    fn open(pid: u32) -> io::Result<Option<Self>> {
        let watch = PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE;
        let handle = match open_handle(PROCESS_TERMINATE | watch, pid) {
            Err(error) if error.raw_os_error() == Some(ERROR_ACCESS_DENIED) => open_handle(watch, pid),
            opened => opened,
        };
        let handle = match handle {
            Ok(handle) => handle,
            Err(error) if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER) => return Ok(None),
            Err(error) => return Err(error),
        };
        // Owned from here on, so every return closes the handle.
        let mut process = Self { handle, created: 0 };
        let mut times = [FileTime::default(); 4];
        let [creation, exit, kernel, user] = &mut times;
        // SAFETY: `handle` is an open process handle and every out-pointer outlives the call.
        if unsafe { GetProcessTimes(handle, creation, exit, kernel, user) } == 0 {
            return Err(io::Error::last_os_error());
        }
        process.created = (u64::from(times[0].high) << 32) | u64::from(times[0].low);
        Ok(Some(process))
    }

    fn exited(&self) -> bool {
        // SAFETY: `handle` is an open process handle with SYNCHRONIZE access; the call does not wait.
        unsafe { WaitForSingleObject(self.handle, 0) == WAIT_OBJECT_0 }
    }

    fn terminate(&self) -> io::Result<()> {
        // SAFETY: `handle` is an open process handle; without PROCESS_TERMINATE the call fails.
        if unsafe { TerminateProcess(self.handle, 1) } != 0 {
            return Ok(());
        }
        classify_terminate_error(io::Error::last_os_error(), self.exited())
    }
}

fn open_handle(access: u32, pid: u32) -> io::Result<Handle> {
    // SAFETY: OpenProcess takes plain integers; a null handle is checked before any use.
    let handle = unsafe { OpenProcess(access, 0, pid) };
    if handle.is_null() {
        Err(io::Error::last_os_error())
    } else {
        Ok(handle)
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // SAFETY: `handle` came from OpenProcess and is closed exactly once, here.
        unsafe { CloseHandle(self.handle) };
    }
}

/// `(pid, parent pid)` for every process in the system.
pub(crate) fn process_table() -> Vec<(u32, u32)> {
    // SAFETY: CreateToolhelp32Snapshot takes plain integers; the result is checked before use.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    // INVALID_HANDLE_VALUE is -1.
    if snapshot.is_null() || snapshot as isize == -1 {
        return Vec::new();
    }
    let mut table = Vec::new();
    // SAFETY: ProcessEntry32W is plain data; all-zero is a valid value before dw_size is set.
    let mut entry: ProcessEntry32W = unsafe { std::mem::zeroed() };
    entry.dw_size = std::mem::size_of::<ProcessEntry32W>() as u32;
    // SAFETY: `snapshot` is a live snapshot handle and `entry` is a sized, writable entry.
    let mut more = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
    while more {
        table.push((entry.th32_process_id, entry.th32_parent_process_id));
        // SAFETY: as above.
        more = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
    }
    // SAFETY: `snapshot` came from CreateToolhelp32Snapshot and is closed exactly once.
    unsafe { CloseHandle(snapshot) };
    table
}

/// When the process `pid` was created, in FILETIME ticks.
pub fn creation_time(pid: u32) -> Option<u64> {
    Process::open(pid).ok().flatten().map(|process| process.created)
}

/// Terminate the process `root`, created at `root_created`, and every descendant. The descendants
/// end even when the root is already gone. Returns the first refusal.
///
/// A process counts as a child only if it was created no earlier than its parent, so a stale parent
/// pid that now names a reused process never pulls an unrelated process into the tree. The caller
/// holds a handle of the root, which keeps the root's own pid from being reused.
pub fn terminate_process_tree(root: u32, root_created: u64) -> io::Result<()> {
    let mut outcome = Ok(());
    // The open handles keep the pids of the tree from being reused during the walk.
    let mut handles = Vec::new();
    match Process::open(root) {
        Ok(Some(process)) if process.created == root_created => {
            outcome = process.terminate();
            handles.push(process);
        }
        Ok(_) => {}
        Err(error) => outcome = Err(error),
    }
    let mut tree = vec![(root, root_created)];
    for _ in 0..MAX_PASSES {
        let known = tree.len();
        for (pid, parent) in process_table() {
            if tree.iter().any(|(member, _)| *member == pid) {
                continue;
            }
            let Some(&(_, parent_created)) = tree.iter().find(|(member, _)| *member == parent) else {
                continue;
            };
            // One that cannot even be looked at may be a stranger with a stale parent pid.
            let Ok(Some(child)) = Process::open(pid) else {
                continue;
            };
            if child.created >= parent_created {
                outcome = outcome.and(child.terminate());
                tree.push((pid, child.created));
                handles.push(child);
            }
        }
        if tree.len() == known {
            break;
        }
    }
    outcome
}
