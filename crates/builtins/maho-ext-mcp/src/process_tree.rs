#[cfg(unix)]
use maho_pty::process_descendants::{KnownProcess, signal_known, snapshot};
use maho_support::process_probe::{ProcessProbe, probe};
use std::time::Duration;

/// `root` and its descendants, parents first; empty when `root` is gone.
#[cfg(unix)]
pub fn collect_process_tree(root: u32) -> Vec<u32> {
    known_tree(root).iter().map(KnownProcess::pid).collect()
}

#[cfg(windows)]
pub fn collect_process_tree(root: u32) -> Vec<u32> {
    maho_agent::harness::env::windows_process_probe::process_tree(root)
}

#[cfg(unix)]
fn known_tree(root: u32) -> Vec<KnownProcess> {
    let mut tree = Vec::from_iter(KnownProcess::find(root));
    if !tree.is_empty() {
        tree.extend(snapshot(root));
    }
    tree
}

pub fn is_process_alive(pid: u32) -> bool {
    matches!(probe(pid), ProcessProbe::Alive { .. })
}

/// Returns when `any_alive` turns false, at the latest after `timeout`.
async fn wait_for_dead(any_alive: impl Fn() -> bool, timeout: Duration) {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline && any_alive() {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Ends `root`, a child that was not waited for yet, and its descendants: with SIGTERM first, and
/// what is left after `term_wait` with SIGKILL. A pid that names another process by then is spared.
#[cfg(unix)]
pub async fn reap_process_tree(root: u32, term_wait: Duration, kill_wait: Duration) {
    let mut known = known_tree(root);
    let Some(leader) = known.first().cloned() else {
        return;
    };
    // Children first.
    known.reverse();
    // A process that refuses the signal, such as one of another user, does not keep the others.
    let _ = signal_known(&known, None, rustix::process::Signal::TERM.as_raw());
    wait_for_dead(|| known.iter().any(KnownProcess::is_running), term_wait).await;
    // Once the leader was waited for, its pid may have the descendants of another process.
    if leader.is_running() {
        let mut started = snapshot(root);
        started.retain(|process| !known.contains(process));
        started.reverse();
        started.append(&mut known);
        known = started;
    }
    let _ = signal_known(&known, None, rustix::process::Signal::KILL.as_raw());
    wait_for_dead(|| known.iter().any(KnownProcess::is_running), kill_wait).await;
}

#[cfg(windows)]
pub async fn reap_process_tree(root: u32, _term_wait: Duration, kill_wait: Duration) {
    use maho_agent::harness::env::windows_process_probe::{
        process_rows, terminate_process, tree_kill_plan,
    };
    // Only the planned pids may be killed. Re-deriving the tree here would bypass the
    // protected-image and self-ancestor refusals the plan just decided.
    let pids = tree_kill_plan(&process_rows(), root, std::process::id()).kill;
    let any_alive = || pids.iter().any(|pid| is_process_alive(*pid));
    for _attempt in 0..2 {
        if !any_alive() {
            return;
        }
        for pid in pids.iter().rev().filter(|pid| **pid > 1) {
            // An exited process is skipped, a refusal is tried once more.
            let _ = terminate_process(*pid);
        }
        wait_for_dead(any_alive, kill_wait).await;
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

    #[tokio::test]
    async fn proc_scan_finds_grandchildren_and_the_reap_ends_them() {
        let mut root = tokio::process::Command::new("sh")
            .args(["-c", "sh -c 'sleep 1000 & echo $!; wait' & wait"])
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = root.id().unwrap();
        let mut stdout = BufReader::new(root.stdout.take().unwrap());
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), stdout.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let grandchild: u32 = line.trim().parse().unwrap();

        let tree = collect_process_tree(pid);
        assert_eq!(tree.len(), 3, "{tree:?}");
        assert_eq!(tree.first(), Some(&pid));
        assert_eq!(tree.last(), Some(&grandchild));

        let wait = Duration::from_secs(1);
        let ((), status) = tokio::join!(reap_process_tree(pid, wait, wait), root.wait());
        status.unwrap();
        // The pipe closes only when every process of the tree is gone.
        let mut rest = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), stdout.read_to_end(&mut rest))
            .await
            .unwrap()
            .unwrap();
    }
}
