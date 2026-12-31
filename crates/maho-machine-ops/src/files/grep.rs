//! Port of `packages/machine-ops/src/files/grep.ts`.

use crate::errors::{MachineOpError, OpErrorCode};
use crate::files::identity_access::{check_identity_access, open_tool_file};
use crate::files::identity_walk::{IdentityWalk, identity_walk};
use crate::types::{AbortSignal, GrepMatch, GrepResult};
use regex::Regex;
use std::collections::VecDeque;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::AsyncReadExt;

const DEFAULT_LIMIT: usize = 100;
const MAX_LINE_CHARS: usize = 500;
const WALK_SKIP: &[&str] = &[".git", "node_modules"];
const GREP_BATCH_SIZE: usize = 32;
const MAX_INITIAL_READ_CAPACITY: usize = 1024 * 1024;

#[cfg(test)]
type ReadHook = Arc<dyn Fn(&Path) + Send + Sync>;

fn slice_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

/// Regular-expression search of one file or a directory tree; symlinks are never followed.
pub async fn local_grep(
    root: &Path,
    pattern: &str,
    limit: Option<usize>,
    read_max_bytes: Option<usize>,
    signal: &AbortSignal,
) -> Result<GrepResult, MachineOpError> {
    local_grep_inner(
        root,
        pattern,
        limit,
        read_max_bytes,
        signal,
        #[cfg(test)]
        None,
    )
    .await
}

async fn local_grep_inner(
    root: &Path,
    pattern: &str,
    limit: Option<usize>,
    read_max_bytes: Option<usize>,
    signal: &AbortSignal,
    #[cfg(test)] before_read: Option<ReadHook>,
) -> Result<GrepResult, MachineOpError> {
    let regex = Regex::new(pattern).map_err(|err| {
        MachineOpError::new(
            OpErrorCode::InvalidPattern,
            format!("invalid pattern: {err}"),
        )
    })?;
    let effective_limit = limit.unwrap_or(DEFAULT_LIMIT);
    if effective_limit == 0 {
        return Err(MachineOpError::new(
            OpErrorCode::InvalidArgument,
            "limit must be a positive integer",
        ));
    }

    check_identity_access(root, None).await?;
    let walk = Arc::new(identity_walk(root).await?);
    let info = tokio::fs::metadata(root)
        .await
        .map_err(|err| MachineOpError::from_io(&err, Some("stat"), Some(root)))?;

    if info.is_file() {
        if let Some(max_bytes) = read_max_bytes
            && info.len() > max_bytes as u64
        {
            return Err(MachineOpError::new(
                OpErrorCode::LimitExceeded,
                format!(
                    "{} is {} bytes, above the {max_bytes}-byte read limit",
                    root.display(),
                    info.len()
                ),
            ));
        }
        if signal.is_aborted() {
            return Err(MachineOpError::new(
                OpErrorCode::Aborted,
                "Operation aborted",
            ));
        }
        let content = read_root_grep_file(root).await?;
        let mut matches = Vec::new();
        let truncated = collect_matches(root, &content, &regex, effective_limit, &mut matches);
        return Ok(GrepResult { matches, truncated });
    }

    let mut files: Vec<PathBuf> = Vec::new();
    let mut pending = VecDeque::new();
    pending.push_back(root.to_path_buf());
    while let Some(dir) = pending.pop_front() {
        let Ok(mut rd) = tokio::fs::read_dir(&dir).await else {
            continue;
        };
        while let Ok(Some(dirent)) = rd.next_entry().await {
            let name = dirent.file_name();
            if WALK_SKIP.contains(&name.to_string_lossy().as_ref()) {
                continue;
            }
            let full = dirent.path();
            if walk.hidden(&walk.start.join(full.strip_prefix(root).unwrap_or(&full))) {
                continue;
            }
            let Ok(ft) = dirent.file_type().await else {
                continue;
            };
            if ft.is_dir() {
                pending.push_back(full);
            } else if ft.is_file() {
                files.push(full);
            }
        }
    }

    let mut matches: Vec<GrepMatch> = Vec::new();
    let mut remaining = files.into_iter();
    loop {
        if signal.is_aborted() {
            return Err(MachineOpError::new(
                OpErrorCode::Aborted,
                "Operation aborted",
            ));
        }
        let batch: Vec<PathBuf> = remaining.by_ref().take(GREP_BATCH_SIZE).collect();
        if batch.is_empty() {
            break;
        }
        let remaining_limit = effective_limit.saturating_sub(matches.len());
        let walk_batch = Arc::clone(&walk);
        let regex_batch = regex.clone();
        let signal_batch = signal.clone();
        #[cfg(test)]
        let hook_batch = before_read.clone();

        let (batch_matches, truncated) = tokio::task::spawn_blocking(move || {
            grep_walked_batch(
                batch,
                &walk_batch,
                &regex_batch,
                remaining_limit,
                read_max_bytes,
                &signal_batch,
                #[cfg(test)]
                hook_batch.as_deref(),
            )
        })
        .await
        .map_err(|err| MachineOpError::new(OpErrorCode::IoError, err.to_string()))??;

        matches.extend(batch_matches);
        if truncated {
            return Ok(GrepResult {
                matches,
                truncated: true,
            });
        }
    }

    Ok(GrepResult {
        matches,
        truncated: false,
    })
}

fn collect_matches(
    file: &Path,
    content: &[u8],
    regex: &Regex,
    limit: usize,
    out: &mut Vec<GrepMatch>,
) -> bool {
    if content.contains(&0) {
        return false;
    }
    let text = String::from_utf8_lossy(content);
    for (index, line) in text.split('\n').enumerate() {
        if !regex.is_match(line) {
            continue;
        }
        if out.len() >= limit {
            return true;
        }
        out.push(GrepMatch {
            path: file.to_path_buf(),
            line: index + 1,
            text: slice_chars(line, MAX_LINE_CHARS),
        });
    }
    false
}

fn grep_walked_batch(
    batch: Vec<PathBuf>,
    walk: &IdentityWalk,
    regex: &Regex,
    remaining_limit: usize,
    read_max_bytes: Option<usize>,
    signal: &AbortSignal,
    #[cfg(test)] before_read: Option<&(dyn Fn(&Path) + Send + Sync)>,
) -> Result<(Vec<GrepMatch>, bool), MachineOpError> {
    let mut matches = Vec::new();
    for file in batch {
        if signal.is_aborted() {
            return Err(MachineOpError::new(
                OpErrorCode::Aborted,
                "Operation aborted",
            ));
        }
        #[cfg(test)]
        if let Some(hook) = before_read {
            hook(&file);
        }
        // SAFETY-DIVERGENCE(packages/machine-ops/src/files/grep.ts): upstream fails the whole search on an identity
        // file or a hard link to one met by the walk; here it is skipped unread (docs/divergences.md,
        // IDENTITY-SHARED-HOME). Named as the root it is still refused above.
        let Ok((mut handle, meta)) = walk.open_walked_read_file_sync(&file) else {
            continue;
        };
        if let Some(max_bytes) = read_max_bytes
            && meta.len() > max_bytes as u64
        {
            continue;
        }
        let capacity = usize::try_from(meta.len())
            .unwrap_or(0)
            .min(read_max_bytes.unwrap_or(usize::MAX))
            .min(MAX_INITIAL_READ_CAPACITY);
        let mut content = Vec::with_capacity(capacity);
        let read_result = match read_max_bytes {
            Some(max_bytes) => handle
                .by_ref()
                .take((max_bytes as u64).saturating_add(1))
                .read_to_end(&mut content),
            None => handle.read_to_end(&mut content),
        };
        if read_result.is_err() {
            continue;
        }
        if let Some(max_bytes) = read_max_bytes
            && content.len() > max_bytes
        {
            continue;
        }
        if collect_matches(&file, &content, regex, remaining_limit, &mut matches) {
            return Ok((matches, true));
        }
    }
    Ok((matches, false))
}

/// The bytes of a single root file, read through the full async identity guard.
async fn read_root_grep_file(file: &Path) -> Result<Vec<u8>, MachineOpError> {
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    let mut handle = open_tool_file(file, &options, None).await?;
    let mut content = Vec::new();
    handle
        .read_to_end(&mut content)
        .await
        .map_err(|err| MachineOpError::from_io(&err, Some("read"), Some(file)))?;
    Ok(content)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::identity_access::with_device_identity_directory;

    #[test]
    fn slow_read_in_local_grep_does_not_stall_single_thread_runtime_worker() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        rt.block_on(async {
            let temp = tempfile::tempdir().expect("tempdir");
            let root = tokio::fs::canonicalize(temp.path())
                .await
                .expect("canonicalize");
            let svc = root.join("svc");
            let dir = root.join("dir");
            std::fs::create_dir_all(&svc).expect("mkdir svc");
            std::fs::create_dir_all(&dir).expect("mkdir dir");
            std::fs::write(dir.join("big.txt"), "needle_here\n").expect("write big.txt");

            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let entered_tx = std::sync::Mutex::new(Some(entered_tx));
            let release_rx = std::sync::Mutex::new(release_rx);

            let hook: ReadHook = Arc::new(move |_path: &Path| {
                if let Some(tx) = entered_tx.lock().expect("entered_tx lock").take() {
                    let _ = tx.send(());
                    let _ = release_rx.lock().expect("release_rx lock").recv();
                }
            });

            let dir_for_task = dir.clone();
            let svc_for_task = svc.clone();
            let mut grep_task = tokio::spawn(async move {
                with_device_identity_directory(Some(svc_for_task), async {
                    let signal = AbortSignal::default();
                    local_grep_inner(
                        &dir_for_task,
                        "needle_here",
                        Some(10),
                        None,
                        &signal,
                        Some(hook),
                    )
                    .await
                })
                .await
            });

            // Wait until the grep batch has entered the blocking read hook.
            entered_rx.await.expect("grep entered read hook");

            // While the read is blocked, a concurrent task on the SAME single-threaded
            // runtime must still make progress and complete immediately.
            let concurrent = tokio::spawn(async { 42usize })
                .await
                .expect("concurrent task was not stalled by blocking grep read");
            assert_eq!(concurrent, 42);

            // Release the blocked read and confirm grep finishes with the match.
            release_tx.send(()).expect("release blocked read");
            let res = (&mut grep_task)
                .await
                .expect("grep task join")
                .expect("local_grep");
            assert_eq!(res.matches.len(), 1);
            assert_eq!(res.matches[0].path, dir.join("big.txt"));
        });
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_grep_mid_walk_refuses_mutated_identity_hardlink_and_swapped_parent_symlink() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let temp = tempfile::tempdir().expect("tempdir");
        let root = tokio::fs::canonicalize(temp.path())
            .await
            .expect("canonicalize");
        let svc = root.join("svc");
        let dir = root.join("dir");
        let sub_a = dir.join("a_first");
        let sub_b = dir.join("b_swap");
        std::fs::create_dir_all(&svc).expect("mkdir svc");
        std::fs::create_dir_all(&sub_a).expect("mkdir sub_a");
        std::fs::create_dir_all(&sub_b).expect("mkdir sub_b");

        let id_file = svc.join("device-identity.json");
        std::fs::write(&id_file, "old_secret\n").expect("write old identity");
        std::fs::write(svc.join("svc_note.txt"), "needle_in_protected_dir\n")
            .expect("write svc_note");

        // Regular files enumerated before mutation.
        let trigger_file = sub_a.join("00_trigger.txt");
        let plain_hit = sub_a.join("01_plain.txt");
        let swap_target = sub_b.join("svc_note.txt");
        std::fs::write(&trigger_file, "harmless\n").expect("write trigger");
        std::fs::write(&plain_hit, "needle_allowed\n").expect("write plain");
        std::fs::write(&swap_target, "ordinary\n").expect("write swap_target");

        // Pre-create a placeholder path that will be replaced by a hardlink to the NEW identity inode mid-walk.
        let hardlink_slot = sub_a.join("02_hardlink.txt");
        std::fs::write(&hardlink_slot, "harmless\n").expect("write slot");

        let mutated = Arc::new(AtomicBool::new(false));
        let mutated_hook = Arc::clone(&mutated);
        let svc_hook = svc.clone();
        let id_file_hook = id_file.clone();
        let hardlink_slot_hook = hardlink_slot.clone();
        let sub_b_hook = sub_b.clone();
        let sub_b_old = root.join("b_swap_old");

        let hook: ReadHook = Arc::new(move |_path: &Path| {
            if !mutated_hook.swap(true, Ordering::SeqCst) {
                // 1(a): Atomic rename of identity file -> new inode, then hardlink into walk.
                let new_tmp = svc_hook.join("new_identity.staging");
                std::fs::write(&new_tmp, "needle_from_rotated_identity\n").expect("write staging");
                std::fs::rename(&new_tmp, &id_file_hook).expect("atomic rename identity");
                std::fs::remove_file(&hardlink_slot_hook).expect("remove slot");
                std::fs::hard_link(&id_file_hook, &hardlink_slot_hook)
                    .expect("hardlink to new identity inode");

                // 1(c): Swap sub_b directory for a symlink to protected svc directory.
                std::fs::rename(&sub_b_hook, &sub_b_old).expect("move sub_b");
                std::os::unix::fs::symlink(&svc_hook, &sub_b_hook).expect("symlink sub_b -> svc");
            }
        });

        with_device_identity_directory(Some(svc), async {
            let res = local_grep_inner(
                &dir,
                "needle_",
                Some(100),
                None,
                &AbortSignal::default(),
                Some(hook),
            )
            .await
            .expect("local_grep");

            assert!(mutated.load(Ordering::SeqCst), "hook must have fired");
            let matched_paths: Vec<&Path> = res.matches.iter().map(|m| m.path.as_path()).collect();
            assert_eq!(matched_paths, vec![plain_hit.as_path()]);
        })
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_grep_skips_fifo_and_unix_socket_without_blocking() {
        use std::os::unix::net::UnixListener;

        let temp = tempfile::tempdir().expect("tempdir");
        let root = tokio::fs::canonicalize(temp.path())
            .await
            .expect("canonicalize");
        let svc = root.join("svc");
        let dir = root.join("dir");
        std::fs::create_dir_all(&svc).expect("mkdir svc");
        std::fs::create_dir_all(&dir).expect("mkdir dir");

        let fifo_path = dir.join("pipe.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo failed");

        let sock_path = dir.join("ipc.sock");
        let _listener = UnixListener::bind(&sock_path).expect("bind unix socket");

        let regular = dir.join("normal.txt");
        std::fs::write(&regular, "needle_ok\n").expect("write normal.txt");

        with_device_identity_directory(Some(svc), async {
            let res = local_grep(&dir, "needle_ok", Some(10), None, &AbortSignal::default())
                .await
                .expect("local_grep");
            assert_eq!(res.matches.len(), 1);
            assert_eq!(res.matches[0].path, regular);
        })
        .await;
    }
}
