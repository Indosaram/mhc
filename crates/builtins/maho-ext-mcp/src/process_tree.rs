#[cfg(target_os = "linux")]
use std::collections::BTreeMap;
#[cfg(all(unix, not(target_os = "linux")))]
use std::collections::BTreeSet;
use std::time::Duration;
#[cfg(all(unix, not(target_os = "linux")))]
use tokio::process::Command;

/// `root` and its descendants, parents first, from one scan of `/proc`; minimal images have no `pgrep`.
#[cfg(target_os = "linux")]
pub async fn collect_process_tree(root: u32) -> Vec<u32> {
    let mut children: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        // A process that exited since the listing has no stat file any more.
        if let Ok(stat) = std::fs::read(entry.path().join("stat"))
            && let Some(parent) = parent_pid(&stat)
        {
            children.entry(parent).or_default().push(pid);
        }
    }
    let mut tree = vec![root];
    let mut index = 0;
    while index < tree.len() {
        tree.extend(children.remove(&tree[index]).unwrap_or_default());
        index += 1;
    }
    tree
}

/// The parent in a `/proc/<pid>/stat` line, whose process name may be any bytes.
#[cfg(target_os = "linux")]
fn parent_pid(stat: &[u8]) -> Option<u32> {
    maho_core::kernel_process_identity::parse_linux_stat(&String::from_utf8_lossy(stat), "")
        .map(|identity| identity.ppid)
}

#[cfg(all(unix, not(target_os = "linux")))]
pub async fn collect_process_tree(root: u32) -> Vec<u32> {
    let mut seen = BTreeSet::new();
    let mut queue = vec![root];
    let mut index = 0;
    while index < queue.len() {
        let pid = queue[index];
        index += 1;
        if !seen.insert(pid) {
            continue;
        }
        let output = tokio::time::timeout(
            Duration::from_secs(1),
            Command::new("pgrep")
                .args(["-P", &pid.to_string(), "."])
                .kill_on_drop(true)
                .output(),
        )
        .await;
        if let Ok(Ok(output)) = output
            && output.status.success()
        {
            for child in String::from_utf8_lossy(&output.stdout)
                .split_whitespace()
                .filter_map(|s| s.parse::<u32>().ok())
                .filter(|pid| *pid > 0)
            {
                if !seen.contains(&child) {
                    queue.push(child);
                }
            }
        }
    }
    queue.into_iter().fold(Vec::new(), |mut result, pid| {
        if !result.contains(&pid) {
            result.push(pid);
        }
        result
    })
}

#[cfg(windows)]
pub async fn collect_process_tree(root: u32) -> Vec<u32> {
    maho_agent::harness::env::windows_process_probe::process_tree(root)
}

#[cfg(not(any(unix, windows)))]
pub async fn collect_process_tree(root: u32) -> Vec<u32> {
    vec![root]
}

pub async fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        i32::try_from(pid)
            .ok()
            .and_then(rustix::process::Pid::from_raw)
            .is_some_and(|pid| match rustix::process::test_kill_process(pid) {
                Ok(()) => true,
                Err(error) => error == rustix::io::Errno::PERM,
            })
    }
    #[cfg(windows)]
    {
        maho_agent::harness::env::windows_process_probe::is_process_alive(pid)
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

async fn kill_pids(pids: &[u32], signal: &str) {
    #[cfg(unix)]
    {
        let signal = if signal == "-KILL" {
            rustix::process::Signal::KILL
        } else {
            rustix::process::Signal::TERM
        };
        for pid in pids.iter().rev().filter(|pid| **pid > 1).filter_map(|pid| {
            i32::try_from(*pid)
                .ok()
                .and_then(rustix::process::Pid::from_raw)
        }) {
            let _ = rustix::process::kill_process(pid, signal);
        }
    }
    #[cfg(windows)]
    {
        let _ = signal;
        for pid in pids.iter().rev().filter(|pid| **pid > 1) {
            let _ = maho_agent::harness::env::windows_process_probe::terminate_process(*pid);
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (pids, signal);
    }
}

async fn wait_for_dead(pids: &[u32], timeout: Duration) {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        let mut alive = false;
        for pid in pids {
            if is_process_alive(*pid).await {
                alive = true;
                break;
            }
        }
        if !alive {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

pub async fn reap_process_tree(root: u32, term_wait: Duration, kill_wait: Duration) {
    #[cfg(windows)]
    {
        let _ = term_wait;
        let rows = maho_agent::harness::env::windows_process_probe::process_rows();
        let plan = maho_agent::harness::env::windows_process_probe::tree_kill_plan(
            &rows,
            root,
            std::process::id(),
        );
        // Only the planned pids may be killed. Re-deriving the tree here would bypass the
        // protected-image and self-ancestor refusals the plan just decided.
        let pids = plan.kill.clone();
        if pids.is_empty() {
            return;
        }
        kill_pids(&pids, "").await;
        wait_for_dead(&pids, kill_wait).await;
        let mut remaining = Vec::new();
        for pid in &pids {
            if is_process_alive(*pid).await {
                remaining.push(*pid);
            }
        }
        if !remaining.is_empty() {
            kill_pids(&remaining, "").await;
            wait_for_dead(&remaining, kill_wait).await;
        }
    }
    #[cfg(not(windows))]
    {
        let mut known = collect_process_tree(root).await;
        let mut alive = false;
        for pid in &known {
            if is_process_alive(*pid).await {
                alive = true;
                break;
            }
        }
        if !alive {
            return;
        }
        kill_pids(&known, "-TERM").await;
        wait_for_dead(&known, term_wait).await;
        for pid in collect_process_tree(root).await {
            if !known.contains(&pid) {
                known.push(pid);
            }
        }
        let mut alive = false;
        for pid in &known {
            if is_process_alive(*pid).await {
                alive = true;
                break;
            }
        }
        if !alive {
            return;
        }
        kill_pids(&known, "-KILL").await;
        wait_for_dead(&known, kill_wait).await;
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

    #[test]
    fn parent_pid_is_read_after_the_last_parenthesis_of_the_name() {
        let fields = "S 41 7 7 0 -1 4194304 1 0 0 0 0 0 0 0 20 0 1 0 12345 0 0";
        assert_eq!(
            parent_pid(format!("42 (a) (b) {fields}").as_bytes()),
            Some(41)
        );
        let mut not_utf8 = b"42 (\xff) R 9) ".to_vec();
        not_utf8.extend_from_slice(fields.as_bytes());
        assert_eq!(parent_pid(&not_utf8), Some(41));
        assert_eq!(parent_pid(b"42 (truncated"), None);
    }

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

        let tree = collect_process_tree(pid).await;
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
