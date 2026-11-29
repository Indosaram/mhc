//! Portable child processes for tests.
//!
//! `Command::new("true")` is a POSIX-only way to obtain a process that has already exited.
//! On Windows there is no such executable, so the tests that need a dead pid (lock-owner
//! reclamation, stalled-host detection, stop budgets) failed with `NotFound`. These helpers
//! spawn the platform's own shell instead, so the same test body works everywhere.

use std::process::{Child, Command, Stdio};

/// Spawns a child that exits successfully right away, returning it before it is reaped.
///
/// The caller keeps the [`Child`] and calls `wait`, which yields a pid that is guaranteed
/// to have belonged to a real, now-dead process.
pub fn spawn_exited_child() -> std::io::Result<Child> {
    #[cfg(windows)]
    let mut command = Command::new("cmd");
    #[cfg(windows)]
    command.args(["/C", "exit", "0"]);
    #[cfg(not(windows))]
    let mut command = Command::new("true");
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

/// Spawns a child that exits successfully right away and returns its now-dead pid.
pub fn dead_pid() -> u32 {
    let mut child = spawn_exited_child().expect("spawn an already-exiting child");
    let pid = child.id();
    child.wait().expect("reap the already-exiting child");
    pid
}
