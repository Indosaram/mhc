//! Port of the shell-resolution and detached-child registry of senpi
//! `packages/coding-agent/src/utils/shell.ts`. It lives in maho-tools because the core shell
//! tools, hooks, terminal tools and the CLI shutdown paths must share one registry.

use base64::Engine;
use maho_agent::shell_lookup::{configured_bash, find_system_unix_bash};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{LazyLock, Mutex, MutexGuard, OnceLock, PoisonError},
};

/// Family of a resolved shell executable, used to pick invocation arguments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellKind {
    Bash,
    Sh,
    Cmd,
    Powershell,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellConfig {
    pub shell: String,
    pub args: Vec<String>,
    pub command_transport: Option<&'static str>,
    pub kind: Option<ShellKind>,
}

pub use maho_agent::shell_lookup::{
    GIT_BASH_PATH_ENV, MSYS_LOGIN_SHELL_ENV, find_system_windows_bash, is_wsl_launcher,
};

fn is_legacy_wsl_bash_path(path: &str) -> bool {
    let normalized = path.replace('/', "\\").to_lowercase();
    normalized
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphabetic)
        && normalized.get(1..).is_some_and(|rest| {
            matches!(
                rest,
                ":\\windows\\system32\\bash.exe" | ":\\windows\\sysnative\\bash.exe"
            )
        })
}

/// Classify a shell executable by its basename so non-bash shells get correct args.
pub fn resolve_shell_kind(path: &str) -> ShellKind {
    let normalized = path.replace('\\', "/").to_lowercase();
    let base = normalized.rsplit('/').next().unwrap_or_default();
    match base.strip_suffix(".exe").unwrap_or(base) {
        "cmd" => ShellKind::Cmd,
        "powershell" | "pwsh" => ShellKind::Powershell,
        "sh" => ShellKind::Sh,
        _ => ShellKind::Bash,
    }
}

fn get_bash_shell_config(shell: &str) -> ShellConfig {
    if is_legacy_wsl_bash_path(shell) {
        ShellConfig {
            shell: shell.to_owned(),
            args: vec!["-s".to_owned()],
            command_transport: Some("stdin"),
            kind: Some(ShellKind::Bash),
        }
    } else {
        ShellConfig {
            shell: shell.to_owned(),
            args: vec!["-c".to_owned()],
            command_transport: None,
            kind: Some(ShellKind::Bash),
        }
    }
}

/// What a `command_transport: "stdin"` shell on a terminal is sent to run `command`.
///
/// DIVERGENCE(terminal/tools/spawn.ts): upstream writes the command itself. A terminal has no end of
/// input, so that shell waits for the next command forever. This text makes the shell replace itself
/// with the command: the session ends with the command's status, and what is written later is the
/// command's own input. The base64 lines are short because a terminal cuts a line at 4096 bytes.
pub fn stdin_launch_script(command: &str) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(command);
    let mut script = "exec bash -c \"$(base64 -d <<'MHC_COMMAND'\n".to_owned();
    for (index, character) in encoded.chars().enumerate() {
        if index > 0 && index % 76 == 0 {
            script.push('\n');
        }
        script.push(character);
    }
    script.push_str("\nMHC_COMMAND\n)\"\n");
    script
}

/// `getShellConfigForPath`: cmd.exe uses `/c`, PowerShell `-NoProfile -Command`, bash/sh `-c`
/// (or WSL bash `-s` via stdin).
pub fn shell_config_for_path(path: &str) -> ShellConfig {
    let kind = resolve_shell_kind(path);
    let args: &[&str] = match kind {
        ShellKind::Cmd => &["/c"],
        ShellKind::Powershell => &["-NoProfile", "-Command"],
        ShellKind::Sh => &["-c"],
        ShellKind::Bash => return get_bash_shell_config(path),
    };
    ShellConfig {
        shell: path.to_owned(),
        args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        command_transport: None,
        kind: Some(kind),
    }
}

/// `getShellConfig(customShellPath)`. Resolution order:
/// 1. User-specified shellPath
/// 2. `SENPI_GIT_BASH_PATH`
/// 3. On Windows: Git Bash in known locations, then bash on PATH, never WSL
/// 4. On Unix: /bin/bash, then bash on PATH, then fallback to sh
pub fn get_shell_config(custom_shell_path: Option<&str>) -> Result<ShellConfig, String> {
    if let Some(path) = custom_shell_path.filter(|path| !path.is_empty()) {
        return if Path::new(path).exists() {
            Ok(shell_config_for_path(path))
        } else {
            Err(format!("Custom shell path not found: {path}"))
        };
    }
    if let Some(config) = cached_default_shell() {
        return Ok(config);
    }
    let resolved = resolve_default_shell();
    if let Ok(config) = &resolved {
        *CACHED_SHELL
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(config.clone());
    }
    resolved
}

/// The default shell cannot change while the process runs, and resolving it can probe every PATH
/// directory; every bash tool call would otherwise pay for that.
static CACHED_SHELL: OnceLock<Mutex<Option<ShellConfig>>> = OnceLock::new();

fn cached_default_shell() -> Option<ShellConfig> {
    CACHED_SHELL
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

fn resolve_default_shell() -> Result<ShellConfig, String> {
    let configured = configured_bash(&|name| std::env::var_os(name), &|path| {
        Path::new(path).exists()
    });
    if let Some(configured) = configured {
        return configured.map(|path| shell_config_for_path(&path));
    }
    if cfg!(windows) {
        return find_system_windows_bash()
            .shell("Set shellPath in settings.json")
            .map(get_bash_shell_config);
    }
    if let Some(bash) = find_system_unix_bash() {
        return Ok(get_bash_shell_config(&bash));
    }
    Ok(ShellConfig {
        shell: "sh".to_owned(),
        args: vec!["-c".to_owned()],
        command_transport: None,
        kind: None,
    })
}

/// A detached child we own until its whole process group is gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrackedDetachedChild {
    pub pid: i32,
    pub pgid: i32,
    pub leader_exited: bool,
}

/// Detached children are tracked as process GROUPS on unix so shutdown (SIGHUP/SIGTERM) kills
/// what a shell backgrounded (`sleep 30 &`, `nohup server &`) after the shell itself exited.
static TRACKED: LazyLock<Mutex<BTreeMap<i32, TrackedDetachedChild>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));
fn tracked() -> MutexGuard<'static, BTreeMap<i32, TrackedDetachedChild>> {
    TRACKED.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn track_detached_child_pid(pid: i32) {
    tracked().insert(
        pid,
        TrackedDetachedChild {
            pid,
            pgid: pid,
            leader_exited: false,
        },
    );
}
pub fn untrack_detached_child_pid(pid: i32) {
    tracked().remove(&pid);
}
/// Read-only snapshot of the tracked groups (diagnostics and tests).
pub fn list_tracked_detached_children() -> Vec<TrackedDetachedChild> {
    tracked().values().copied().collect()
}

#[cfg(unix)]
fn signal_target_exists(target: i32) -> bool {
    // EPERM means the target exists but is not ours to signal; only ESRCH proves it is gone.
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(target), None)
        != Err(nix::errno::Errno::ESRCH)
}
#[cfg(unix)]
fn process_group_is_alive(pgid: i32) -> bool {
    signal_target_exists(-pgid)
}
#[cfg(unix)]
fn tracked_detached_child_is_gone(entry: &TrackedDetachedChild) -> bool {
    if process_group_is_alive(entry.pgid) {
        return false;
    }
    // A leader that already exited must not be probed by pid: that number can be recycled.
    entry.leader_exited || !signal_target_exists(entry.pid)
}

/// Record that a tracked child exited. On unix the entry stays while its process group has members.
/// Elsewhere it is dropped, as upstream does: Windows has no process group to probe, and the pid
/// of an exited process can belong to an unrelated one by the time shutdown kills by pid.
pub fn note_detached_child_exited(pid: i32) {
    let mut tracked = tracked();
    #[cfg(unix)]
    if let Some(entry) = tracked.get_mut(&pid)
        && process_group_is_alive(entry.pgid)
    {
        entry.leader_exited = true;
        return;
    }
    tracked.remove(&pid);
}

/// Drop tracked groups that have no members left, so a long session cannot accumulate entries.
/// Only unix keeps an entry after its child exited (see [`note_detached_child_exited`]).
pub fn prune_tracked_detached_children() {
    #[cfg(unix)]
    tracked().retain(|_, entry| !tracked_detached_child_is_gone(entry));
}

pub fn kill_tracked_detached_children() {
    prune_tracked_detached_children();
    take_each_tracked(&TRACKED, |entry| {
        #[cfg(unix)]
        kill_tracked_detached_group(entry);
        #[cfg(not(unix))]
        if let Ok(pid) = u32::try_from(entry.pid) {
            kill_windows_process_tree(
                pid,
                &windows_taskkill_candidates(&maho_support::utf8_env().into_iter().collect()),
            );
        }
    });
}

/// Takes the tracked children out one by one until none is left. The lock is free during `kill`,
/// which can take seconds on Windows while the runtime thread records that another child ended.
/// Each child stays tracked until its turn: one that ends before is not killed, as its pid may
/// belong to another process by then, and one that is added meanwhile still gets its turn.
fn take_each_tracked(
    tracked: &Mutex<BTreeMap<i32, TrackedDetachedChild>>,
    mut kill: impl FnMut(&TrackedDetachedChild),
) {
    let next = || {
        let mut tracked = tracked.lock().unwrap_or_else(PoisonError::into_inner);
        tracked.pop_first().map(|(_, entry)| entry)
    };
    while let Some(entry) = next() {
        kill(&entry);
    }
}

/// Kill a tracked group on unix. A stale leader pid is never signalled directly.
#[cfg(unix)]
fn kill_tracked_detached_group(entry: &TrackedDetachedChild) {
    use nix::{
        sys::signal::{Signal, kill},
        unistd::Pid,
    };
    if kill(Pid::from_raw(-entry.pgid), Signal::SIGKILL).is_ok() || entry.leader_exited {
        return;
    }
    kill_ungrouped_tree(entry.pid);
}

/// End `pid` and the processes below it one by one, for a child that is in the process group of mhc
/// and so cannot be ended as a group. `pid` must not have been waited for.
#[cfg(unix)]
fn kill_ungrouped_tree(pid: i32) {
    use maho_pty::process_descendants::{signal_known, snapshot};
    use nix::{
        sys::signal::{Signal, kill},
        unistd::Pid,
    };
    /// Only a process that cannot be stopped, such as one of another user, starts more after this.
    const STOP_ROUNDS: usize = 16;
    let root = Pid::from_raw(pid);
    // A stopped process starts no other one, and its children keep it as their parent.
    let _already_dead = kill(root, Signal::SIGSTOP);
    let mut tree = Vec::new();
    for _ in 0..STOP_ROUNDS {
        let mut found = u32::try_from(pid).map(snapshot).unwrap_or_default();
        found.retain(|process| !tree.contains(process));
        if found.is_empty() {
            break;
        }
        let _not_ours = signal_known(&found, None, Signal::SIGSTOP as i32);
        tree.append(&mut found);
    }
    let _not_ours = signal_known(&tree, None, Signal::SIGKILL as i32);
    let _already_dead = kill(root, Signal::SIGKILL);
}

/// Ordered `taskkill` launchers to try, most reliable first.
///
/// Each candidate is a filesystem probe, so the resolved list is memoized per environment; this
/// runs on every tree kill and the probe would otherwise repeat dozens of times per session.
pub fn windows_taskkill_candidates(env: &BTreeMap<String, String>) -> Vec<String> {
    static CACHE: OnceLock<Mutex<BTreeMap<Vec<String>, Vec<String>>>> = OnceLock::new();
    // Keyed by the environment variables the resolution reads, not by a constant: two callers
    // with different `SystemRoot`/`windir` must not share one list.
    let key: Vec<String> = ["SystemDrive", "SystemRoot", "SYSTEMROOT", "windir"]
        .into_iter()
        .filter_map(|name| env.get(name).map(|value| format!("{name}={value}")))
        .collect();
    let cache = CACHE.get_or_init(|| Mutex::new(BTreeMap::new()));
    if let Some(cached) = cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
    {
        return cached.clone();
    }
    let resolved = resolve_taskkill_candidates(env);
    cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(key, resolved.clone());
    resolved
}

fn resolve_taskkill_candidates(env: &BTreeMap<String, String>) -> Vec<String> {
    let drive = env
        .get("SystemDrive")
        .filter(|drive| !drive.is_empty())
        .map(|drive| format!("{drive}\\Windows"));
    let roots = [
        env.get("SystemRoot"),
        env.get("SYSTEMROOT"),
        env.get("windir"),
        drive.as_ref(),
    ];
    let mut paths = Vec::new();
    for root in roots.into_iter().flatten().filter(|root| !root.is_empty()) {
        for directory in ["System32", "Sysnative"] {
            let path = Path::new(root)
                .join(directory)
                .join("taskkill.exe")
                .to_string_lossy()
                .into_owned();
            if !paths.contains(&path) && Path::new(&path).exists() {
                paths.push(path);
            }
        }
    }
    paths.push("taskkill.exe".to_owned());
    paths
}

/// Use the shared bounded, creation-time-qualified Windows tree killer.
/// Synchronous on purpose: shutdown callers may exit immediately afterwards.
#[cfg(windows)]
pub fn kill_windows_process_tree(pid: u32, taskkill_paths: &[String]) {
    maho_agent::harness::env::nodejs::kill_windows_process_tree(pid, taskkill_paths);
}

/// Kill a process and all its children (cross-platform).
pub fn kill_process_tree(pid: i32) {
    #[cfg(unix)]
    {
        use nix::{
            sys::signal::{Signal, kill},
            unistd::Pid,
        };
        if kill(Pid::from_raw(-pid), Signal::SIGKILL).is_err() {
            kill_ungrouped_tree(pid);
        }
    }
    #[cfg(not(unix))]
    if let Ok(pid) = u32::try_from(pid) {
        kill_windows_process_tree(
            pid,
            &windows_taskkill_candidates(&maho_support::utf8_env().into_iter().collect()),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn children_that_end_or_start_during_a_kill_are_not_blocked_nor_mixed_up() {
        let child = |pid| TrackedDetachedChild {
            pid,
            pgid: pid,
            leader_exited: false,
        };
        let tracked = Mutex::new(BTreeMap::from([(1, child(1)), (2, child(2))]));
        let mut killed = Vec::new();
        take_each_tracked(&tracked, |entry| {
            if entry.pid == 1 {
                // The kill of 1 still runs while 2 ends and 3 starts.
                let mut tracked = tracked.try_lock().expect("a kill does not hold the lock");
                tracked.remove(&2);
                tracked.insert(3, child(3));
            }
            killed.push(entry.pid);
        });
        assert_eq!(killed, [1, 3]);
        assert!(tracked.lock().expect("lock").is_empty());
    }
}
