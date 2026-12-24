//! Port of senpi packages/pty/src/process-descendants.ts (senpi#7863): the processes below a
//! command's shell, found by the parent chain, so a child that left the process group (setsid,
//! timeout) is signalled too.
//!
//! A child whose parent already exited belongs to init and is not found here; it is never hunted.

use maho_support::process_probe::KnownProcess;
use std::collections::{BTreeMap, BTreeSet};
use std::io;

fn start_token(pid: u32) -> Option<String> {
    KnownProcess::find(pid).map(|process| process.start)
}

/// A start token as a comparable number: clock ticks on Linux, seconds.microseconds on macOS.
fn start_order(token: &str) -> Option<(u64, u64)> {
    let (whole, fraction) = token.split_once('.').unwrap_or((token, "0"));
    Some((whole.parse().ok()?, fraction.parse().ok()?))
}

/// Every process below root right now. It must run while root is unreaped: later its pid may name
/// a stranger. Empty when the system does not tell when root started.
pub fn snapshot(root: u32) -> Vec<KnownProcess> {
    KnownProcess::find(root).map_or_else(Vec::new, |root| snapshot_below(&root))
}

/// Every process below root right now; empty when its pid names another process by now.
pub fn snapshot_below(root: &KnownProcess) -> Vec<KnownProcess> {
    let parents = process_parents();
    // Asked after the listing: the pid was not reused while the listing was made.
    if !root.is_running() {
        return Vec::new();
    }
    descendants_of(root.pid, std::process::id(), &parents, start_token)
}

/// pid 1, this process and its ancestors are never included. Neither is a "child" that started
/// before the root (its parent pid is a reused one) or whose start is unknown, nor anything below it.
fn descendants_of(
    root: u32,
    own_pid: u32,
    parents: &BTreeMap<u32, u32>,
    start_of: impl Fn(u32) -> Option<String>,
) -> Vec<KnownProcess> {
    let Some(root_start) = start_of(root).and_then(|token| start_order(&token)) else {
        return Vec::new();
    };
    let mut seen = BTreeSet::from([1, root]);
    let mut ancestor = Some(own_pid);
    while let Some(pid) = ancestor.filter(|pid| seen.insert(*pid)) {
        ancestor = parents.get(&pid).copied();
    }
    let mut found: Vec<KnownProcess> = Vec::new();
    let mut queue = vec![root];
    while let Some(parent) = queue.pop() {
        for (&pid, _) in parents.iter().filter(|(_, candidate)| **candidate == parent) {
            let Some(start) = start_of(pid) else { continue };
            if start_order(&start) < Some(root_start) || !seen.insert(pid) {
                continue;
            }
            found.push(KnownProcess { pid, start });
            queue.push(pid);
        }
    }
    found
}

/// Signal each process that is still the recorded one, except the members of signalled_group, which
/// a group signal already reached. Returns the first refusal.
pub fn signal_known(processes: &[KnownProcess], signalled_group: Option<i32>, signal: i32) -> io::Result<()> {
    let mut outcome = Ok(());
    for process in processes.iter().filter(|process| process.is_running()) {
        let Ok(pid) = i32::try_from(process.pid) else {
            continue;
        };
        // SAFETY: getpgid takes and returns plain integers.
        if signalled_group == Some(unsafe { libc::getpgid(pid) }) {
            continue;
        }
        outcome = outcome.and(crate::signals::send(pid, signal));
    }
    outcome
}

/// The parent of every process in the system.
#[cfg(not(target_os = "macos"))]
fn process_parents() -> BTreeMap<u32, u32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return BTreeMap::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let pid = entry.file_name().to_str()?.parse().ok()?;
            // A process that exited since the listing has no stat file any more.
            let stat = std::fs::read(entry.path().join("stat")).ok()?;
            Some((pid, parent_in_stat(&String::from_utf8_lossy(&stat))?))
        })
        .collect()
}

/// Field 4 of /proc/<pid>/stat. The program name (field 2) may hold spaces and parentheses, so
/// counting starts after the last one.
#[cfg(not(target_os = "macos"))]
fn parent_in_stat(stat: &str) -> Option<u32> {
    let (_, fields) = stat.rsplit_once(") ")?;
    fields.split_whitespace().nth(1)?.parse().ok()
}

/// The parent of every process in the system.
#[cfg(target_os = "macos")]
fn process_parents() -> BTreeMap<u32, u32> {
    // SAFETY: a null buffer of size 0 only asks for the number of processes.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    let Ok(count) = usize::try_from(count) else {
        return BTreeMap::new();
    };
    // Room for processes that start between the two calls.
    let mut pids = vec![0_i32; count + 256];
    let bytes = std::mem::size_of_val(pids.as_slice()) as libc::c_int;
    // SAFETY: `pids` is a live, writable buffer of exactly `bytes` bytes.
    let listed = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    pids.truncate(usize::try_from(listed).unwrap_or(0));
    pids.into_iter()
        .filter_map(|pid| Some((u32::try_from(pid).ok()?, parent_of(pid)?)))
        .collect()
}

#[cfg(target_os = "macos")]
fn parent_of(pid: i32) -> Option<u32> {
    /// Without it the system also hides a live process while that one starts another program (exec).
    const INCLUDE_ZOMBIES: u64 = 1;
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    // SAFETY: `info` is a live, writable buffer of exactly `size` bytes, and the call writes at most
    // that many.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            INCLUDE_ZOMBIES,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    // SAFETY: the struct holds only integers and integer arrays, was zeroed, and the kernel filled all
    // of it when it reports the full size.
    (written == size).then(|| unsafe { info.assume_init() }.pbi_ppid)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: u32 = 90_000_000;
    const OWN: u32 = ROOT + 60;

    /// process-descendants.test.ts "keeps real descendants and excludes pid 1, this process, its
    /// ancestors, older and unknown-start rows".
    #[test]
    fn only_real_descendants_are_found() {
        let rows = [
            (ROOT, ROOT - 1, Some("500")),
            (ROOT + 1, ROOT, Some("600")),
            (ROOT + 2, ROOT + 1, Some("700")),
            // Older than the root: a reused pid. What is below it is not ours either.
            (ROOT + 3, ROOT, Some("400")),
            (ROOT + 4, ROOT + 3, Some("800")),
            (ROOT + 5, ROOT, None),
            (1, ROOT, Some("900")),
            (OWN - 1, ROOT, Some("900")),
            (OWN, OWN - 1, Some("950")),
        ];
        let parents = rows.iter().map(|(pid, parent, _)| (*pid, *parent)).collect();
        let start_of = |pid: u32| {
            let (_, _, start) = rows.iter().find(|(row, _, _)| *row == pid)?;
            start.map(str::to_owned)
        };

        let found = descendants_of(ROOT, OWN, &parents, start_of);
        let pids: Vec<u32> = found.iter().map(|process| process.pid).collect();

        assert_eq!(pids, [ROOT + 1, ROOT + 2]);
        assert_eq!(found[0].start, "600");
        assert!(descendants_of(ROOT, OWN, &parents, |_| None).is_empty());
    }

    #[test]
    fn start_tokens_compare_as_numbers() {
        assert!(start_order("99") < start_order("100"));
        assert!(start_order("7.000009") < start_order("7.000010"));
        assert!(start_order("9.500000") < start_order("10.000001"));
        assert_eq!(start_order("soon"), None);
    }

    /// process-descendants.test.ts "re-signals an older snapshot's pid only while its start instant
    /// still matches".
    #[test]
    fn a_reused_pid_is_not_signalled() {
        let mut child = std::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let known = snapshot_child(child.id());
        let stranger = KnownProcess {
            start: format!("{}9", known.start),
            ..known.clone()
        };

        signal_known(&[stranger], None, libc::SIGKILL).unwrap();
        // An unharmed cat still ends by itself, with success, when its input closes.
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
        assert!(!known.is_running());
    }

    fn snapshot_child(pid: u32) -> KnownProcess {
        // This process is protected as itself, so the walk starts from it with an unused own pid.
        let parents = process_parents();
        descendants_of(std::process::id(), u32::MAX, &parents, start_token)
            .into_iter()
            .find(|process| process.pid == pid)
            .expect("the child is a descendant of this process")
    }

    /// A kill right after a command started its program must not miss it.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_parent_is_known_while_a_process_starts_another_program() {
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", r#"[ "$1" = 0 ] || exec /bin/sh -c "$0" "$0" $(($1 - 1))"#])
            .args([r#"[ "$1" = 0 ] || exec /bin/sh -c "$0" "$0" $(($1 - 1))"#, "1000"])
            .spawn()
            .unwrap();
        let pid = i32::try_from(child.id()).unwrap();

        let (mut looks, mut missed) = (0_u64, 0_u64);
        while child.try_wait().unwrap().is_none() {
            looks += 1;
            // Not waited for yet, so the pid is the child's even if it exited since.
            missed += u64::from(parent_of(pid) != Some(std::process::id()));
        }

        assert!(looks > 0);
        assert_eq!(missed, 0, "of {looks} looks");
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn the_parent_is_read_after_any_program_name() {
        assert_eq!(parent_in_stat("41 (a) b (c) S 7 41 41"), Some(7));
        assert_eq!(parent_in_stat("41 (\u{fffd}) R 9) S 7 41 41"), Some(7));
        assert_eq!(parent_in_stat("41 (cut) S"), None);
    }
}
