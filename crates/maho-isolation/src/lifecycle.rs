//! Prepare → run → capture → merge-back or keep → cleanup for one task. Ported from the MIT
//! oh-my-pi task isolation (`task/worktree.ts` `ensureIsolation`, `captureIsolationBaseline`,
//! `captureDeltaPatch`, `commitToBranch`; `task/isolation-runner.ts` `runIsolatedSubprocess`,
//! `mergeIsolatedChanges`, `retainIsolationWorkspace`), adapted: the baseline and the result are
//! snapshot trees written through a temporary index, so the delta is one `git diff` between two
//! trees; the plain (non-git) path is NEW (spec §4).
use crate::backend::{self, BackendKind};
use crate::owner;
use crate::settings::{IsolationSettings, MergeMode};
use crate::tree::{self, EntryMeta, Manifest, Roots};
use maho_git::{ApplyOptions, Git};
use std::path::{Path, PathBuf};

/// Name of the materialised directory inside an isolation's base directory.
pub const MERGED_DIR: &str = "m";
/// Branch prefix of `merge: branch` commits.
pub const BRANCH_PREFIX: &str = "mhc/task/";

/// What the work is compared against.
#[derive(Clone, Debug)]
pub enum Baseline {
    /// Snapshot tree of the isolation right after it was made, and its `HEAD`.
    Git {
        tree: String,
        head: String,
        /// Junctions the copy holds for links of the parent; no snapshot looks through them.
        junctions: Vec<String>,
    },
    /// Manifests of the copy right after it was made.
    Plain {
        /// As copied: what the parent's files looked like (write-back conflict check).
        source: Manifest,
        /// As handed to the child, after [`tree::refresh_cargo_sources`] (change detection).
        copy: Manifest,
    },
}

/// A prepared isolation.
#[derive(Clone, Debug)]
pub struct Prepared {
    pub id: String,
    /// Repository root (or directory) the isolation was made from.
    pub source: PathBuf,
    /// `t<digest>` directory holding the owner marker and `m`.
    pub base: PathBuf,
    pub merged: PathBuf,
    /// Where the child runs (same relative position as the task's cwd).
    pub cwd: PathBuf,
    pub kind: BackendKind,
    pub settings: IsolationSettings,
    pub baseline: Baseline,
    /// Directory for patch artifacts.
    pub patches: PathBuf,
    pub fallback: Option<String>,
}

/// FNV-1a over the source root and task id: a stable short directory name.
pub fn segment(source: &Path, id: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in source
        .to_string_lossy()
        .bytes()
        .chain([0])
        .chain(id.bytes())
    {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("t{:09x}", hash & 0xf_ffff_ffff)
}

/// Resolved `path`, without the Windows verbatim `\\?\` prefix `canonicalize` adds there: git
/// cannot create files under a verbatim path (`worktree add`, the scratch index lock).
fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path)
        .map(maho_core::paths::strip_verbatim_prefix)
        .unwrap_or_else(|_| path.to_path_buf())
}

/// Makes the isolation for task `id` started from `cwd` under the isolation root `wt`.
///
/// # Errors
/// The source cannot be isolated or any step failed (nothing is left behind).
pub fn prepare(
    wt: &Path,
    id: &str,
    cwd: &Path,
    settings: &IsolationSettings,
) -> Result<Prepared, String> {
    let cwd = canonical(cwd);
    let probe = Git::new(&cwd);
    let is_git = probe.is_repository();
    let source = if is_git {
        canonical(&probe.repo_root().map_err(|e| e.to_string())?)
    } else {
        cwd.clone()
    };
    let wt = canonical(&{
        std::fs::create_dir_all(wt).map_err(|e| format!("create {}: {e}", wt.display()))?;
        wt.to_path_buf()
    });
    if wt.starts_with(&source) {
        return Err(format!(
            "the isolation directory {} is inside {}; set MAHO_WORKTREE_DIR to a path outside the workspace",
            wt.display(),
            source.display()
        ));
    }
    let (requested, resolve_fallback) = backend::resolve(&settings.backend, &source, is_git)?;
    let base = wt.join(segment(&source, id));
    let merged = base.join(MERGED_DIR);
    let slots = owner::lock_slots(&wt).map_err(|e| format!("lock {}: {e}", wt.display()))?;
    // A leftover of an earlier run of the same id goes first, unless another process still uses it.
    // This process runs one run of a task at a time, so its own leftover is always finished.
    if base.exists() {
        if owner::has_live_owner(&base)
            && let Some(other) = owner::read_owner(&base).filter(|o| o.pid != std::process::id())
        {
            return Err(format!(
                "{} is in use by the running process {}",
                base.display(),
                other.pid
            ));
        }
        if let Some(previous) = owner::read_owner(&base) {
            owner::release(&previous, &merged);
        }
        owner::remove_slot(&base).map_err(|e| format!("clear {}: {e}", base.display()))?;
    }
    std::fs::create_dir_all(&base).map_err(|e| format!("create {}: {e}", base.display()))?;
    let mut kind = requested;
    let mut fallback = resolve_fallback;
    let result = (|| {
        owner::write_owner(&base, id, &source, requested.as_str())
            .map_err(|e| format!("write owner marker: {e}"))?;
        drop(slots);
        let (used, start_fallback) =
            backend::start_with_fallback(requested, &source, &merged, is_git)?;
        if used != requested {
            kind = used;
            fallback = start_fallback;
            owner::write_owner(&base, id, &source, used.as_str())
                .map_err(|e| format!("write owner marker: {e}"))?;
        }
        let scan =
            || tree::manifest(&merged).map_err(|e| format!("scan {}: {e}", merged.display()));
        let source_manifest = if is_git { None } else { Some(scan()?) };
        // Everything but a fresh worktree brings the parent's build output along.
        let refreshed = used != BackendKind::Worktree
            && tree::refresh_cargo_sources(&merged)
                .map_err(|e| format!("refresh the Rust sources in {}: {e}", merged.display()))?;
        let baseline = if let Some(source) = source_manifest {
            let copy = if refreshed { scan()? } else { source.clone() };
            Baseline::Plain { source, copy }
        } else {
            git_baseline(&merged, &base)?
        };
        Ok(baseline)
    })();
    let baseline = match result {
        Ok(baseline) => baseline,
        Err(error) => {
            backend::stop(kind, &source, &merged);
            let _ = owner::remove_slot(&base);
            return Err(error);
        }
    };
    let rel = cwd
        .strip_prefix(&source)
        .map(Path::to_path_buf)
        .unwrap_or_default();
    Ok(Prepared {
        id: id.to_owned(),
        cwd: merged.join(rel),
        source,
        base,
        merged,
        kind,
        settings: settings.clone(),
        baseline,
        patches: wt.join("patches"),
        fallback,
    })
}

fn git_baseline(merged: &Path, base: &Path) -> Result<Baseline, String> {
    let git = Git::new(merged);
    let junctions =
        tree::junctions(merged).map_err(|e| format!("scan {}: {e}", merged.display()))?;
    let tree = git
        .snapshot_tree(&base.join("scratch"), &junctions)
        .map_err(|e| e.to_string())?;
    Ok(Baseline::Git {
        tree,
        head: git.head().unwrap_or_default(),
        junctions,
    })
}

fn count_files(patch: &str) -> usize {
    patch
        .lines()
        .filter(|line| line.starts_with("diff --git "))
        .count()
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// Moves the isolation out of its deterministic slot so a later run cannot wipe it; returns where
/// it now is.
fn retain(prepared: &Prepared) -> PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let name = format!(
        "{}.retained-{stamp:x}-{:x}",
        prepared
            .base
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        std::process::id()
    );
    let target = prepared.base.with_file_name(name);
    if std::fs::create_dir_all(&target).is_err() {
        return prepared.merged.clone();
    }
    let new_merged = target.join(MERGED_DIR);
    let moved = match prepared.kind {
        BackendKind::Worktree => {
            let from = prepared.merged.to_string_lossy().into_owned();
            let to = new_merged.to_string_lossy().into_owned();
            Git::new(&prepared.source)
                .run(&["worktree", "move", &from, &to])
                .is_ok()
        }
        BackendKind::Copy => std::fs::rename(&prepared.merged, &new_merged).is_ok(),
        // A cloned tree (and a btrfs snapshot subvolume) is a plain directory a rename moves.
        BackendKind::Cow(cow) if cow.clones_tree() || cow == crate::iso::BackendKind::Btrfs => {
            std::fs::rename(&prepared.merged, &new_merged).is_ok()
        }
        // A mounted overlay, a ZFS clone mountpoint or a ProjFS root cannot be moved: copy what it
        // shows, then release it.
        BackendKind::Cow(_) => copy_out(prepared, &target, &new_merged),
    };
    if !moved {
        let _ = std::fs::remove_dir(&target);
        return prepared.merged.clone();
    }
    if !target.join(owner::OWNER_FILE).exists() {
        let _ = std::fs::rename(
            prepared.base.join(owner::OWNER_FILE),
            target.join(owner::OWNER_FILE),
        );
    }
    let _ = owner::remove_slot(&prepared.base);
    new_merged
}

/// Copies a view that cannot be moved to `new_merged` and releases the view. The new marker says
/// `copy`: a later sweep must not treat the plain directory as a mount or a dataset.
fn copy_out(prepared: &Prepared, target: &Path, new_merged: &Path) -> bool {
    let copied = tree::copy_path(
        &prepared.merged,
        new_merged,
        Roots {
            from: &prepared.merged,
            to: new_merged,
        },
    )
    .and_then(|()| {
        owner::write_owner(
            target,
            &prepared.id,
            &prepared.source,
            BackendKind::Copy.as_str(),
        )
    });
    if copied.is_err() {
        let _ = tree::remove_existing(new_merged);
        let _ = tree::remove_existing(&target.join(owner::OWNER_FILE));
        return false;
    }
    backend::stop(prepared.kind, &prepared.source, &prepared.merged);
    true
}

fn cleanup(prepared: &Prepared) {
    backend::stop(prepared.kind, &prepared.source, &prepared.merged);
    let _ = owner::remove_slot(&prepared.base);
}

/// The name of the `attempt`th patch of this task (a resumed task finishes more than once).
fn patch_path(prepared: &Prepared, attempt: usize) -> PathBuf {
    let segment = prepared
        .base
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let safe: String = prepared
        .id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let suffix = if attempt == 1 {
        String::new()
    } else {
        format!("-{attempt}")
    };
    prepared
        .patches
        .join(format!("{segment}-{safe}{suffix}.patch"))
}

/// Writes `patch` under a name of its own: the patch of an earlier run may be the only copy of
/// that run's work.
fn write_patch(prepared: &Prepared, patch: &[u8]) -> Result<PathBuf, String> {
    use std::io::Write;
    std::fs::create_dir_all(&prepared.patches)
        .map_err(|e| format!("create {}: {e}", prepared.patches.display()))?;
    let mut attempt = 1;
    loop {
        let path = patch_path(prepared, attempt);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                file.write_all(patch)
                    .map_err(|e| format!("write {}: {e}", path.display()))?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => attempt += 1,
            Err(e) => return Err(format!("write {}: {e}", path.display())),
        }
    }
}

/// Captures, integrates (or keeps) and cleans up after the child ended; returns the result note.
pub fn finish(prepared: &Prepared, succeeded: bool) -> String {
    let mut note = String::from("Isolation");
    note.push_str(&format!(" ({})", prepared.kind.as_str()));
    if let Some(reason) = &prepared.fallback {
        note.push_str(&format!(", fell back: {reason}"));
    }
    note.push_str(": ");
    if !succeeded {
        note.push_str("the task did not succeed; ");
    }
    let outcome = match &prepared.baseline {
        Baseline::Git {
            tree,
            head,
            junctions,
        } => {
            // First: once the changes are applied, nothing may be reported as a failed capture.
            removed_links(prepared, junctions).and_then(|links| {
                let (text, keep) = finish_git(prepared, tree, head, junctions, succeeded)?;
                Ok((text + &links, keep))
            })
        }
        Baseline::Plain { source, copy } => finish_plain(prepared, source, copy, succeeded),
    };
    match outcome {
        Ok((text, keep)) => {
            if keep {
                let at = retain(prepared);
                note.push_str(&format!(
                    "{text} The isolated workspace is kept at {}.",
                    at.display()
                ));
            } else {
                cleanup(prepared);
                note.push_str(&text);
            }
        }
        Err(error) => {
            let at = retain(prepared);
            note.push_str(&format!(
                "capturing the changes failed ({error}); the isolated workspace is kept at {} so nothing is lost.",
                at.display()
            ));
        }
    }
    note
}

/// `(note, keep the isolation)`.
type Outcome = Result<(String, bool), String>;

/// The note for a failed or cancelled task: its changes stay out of the parent, as a patch.
fn unapplied(files: usize, path: &Path) -> String {
    format!(
        "{} changed; not applied. Patch: {}",
        plural(files, "file", "files"),
        path.display()
    )
}

/// The note for junctions that the child deleted: no snapshot holds them, so no patch does either.
fn removed_links(prepared: &Prepared, junctions: &[String]) -> Result<String, String> {
    let gone: Vec<String> = junctions
        .iter()
        .filter(|rel| {
            std::fs::symlink_metadata(prepared.merged.join(rel))
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        })
        .cloned()
        .collect();
    let gone = Git::new(&prepared.merged)
        .addable(&gone)
        .map_err(|e| e.to_string())?;
    Ok(if gone.is_empty() {
        String::new()
    } else {
        format!(
            " The task also deleted {} ({}), which the workspace still has.",
            plural(gone.len(), "link", "links"),
            gone.join(", ")
        )
    })
}

fn finish_git(
    prepared: &Prepared,
    base_tree: &str,
    head: &str,
    junctions: &[String],
    succeeded: bool,
) -> Outcome {
    let isolated = Git::new(&prepared.merged);
    // What the child put in the place of a junction is its work.
    let kept: Vec<String> = junctions
        .iter()
        .filter(|rel| maho_support::is_symlink(&prepared.merged.join(rel)))
        .cloned()
        .collect();
    let current = isolated
        .snapshot_tree(&prepared.base.join("scratch"), &kept)
        .map_err(|e| e.to_string())?;
    if current == base_tree {
        return Ok(("no changes.".into(), false));
    }
    let patch = isolated
        .diff_trees(base_tree, &current)
        .map_err(|e| e.to_string())?;
    if patch.is_empty() {
        return Ok(("no changes.".into(), false));
    }
    let files = count_files(&String::from_utf8_lossy(&patch));
    let path = write_patch(prepared, &patch)?;
    if !succeeded {
        return Ok((unapplied(files, &path), false));
    }
    let parent = Git::new(&prepared.source);
    if prepared.settings.merge == MergeMode::Branch && !head.is_empty() {
        return finish_branch(prepared, &patch, head, files, &path);
    }
    if !prepared.settings.apply {
        return Ok((
            format!(
                "{} changed; not applied (task.isolation.apply is off). Patch: {}",
                plural(files, "file", "files"),
                path.display()
            ),
            false,
        ));
    }
    let check = |reverse| {
        parent
            .apply(
                &patch,
                ApplyOptions {
                    check: true,
                    reverse,
                    ..ApplyOptions::default()
                },
            )
            .is_ok()
    };
    let forward = check(false);
    if !forward && check(true) {
        return Ok((
            "the changes are already present in the workspace; nothing to apply.".into(),
            false,
        ));
    }
    if forward && parent.apply(&patch, ApplyOptions::default()).is_ok() {
        return Ok((
            format!(
                "applied {} to {} (patch kept at {}).",
                plural(files, "changed file", "changed files"),
                prepared.source.display(),
                path.display()
            ),
            false,
        ));
    }
    Ok((
        format!(
            "the changes ({}) do not apply cleanly to {}; they were not applied. Patch: {}",
            plural(files, "file", "files"),
            prepared.source.display(),
            path.display()
        ),
        false,
    ))
}

fn finish_branch(
    prepared: &Prepared,
    patch: &[u8],
    head: &str,
    files: usize,
    path: &Path,
) -> Outcome {
    let parent = Git::new(&prepared.source);
    let scratch = prepared.base.join("scratch");
    let tree = parent
        .patched_tree(head, patch, &scratch)
        .map_err(|e| format!("build the branch tree: {e}"))?;
    let message = format!("Changes from isolated task {}", prepared.id);
    let commit = parent
        .commit_tree(&tree, head, &message)
        .map_err(|e| e.to_string())?;
    let branch = format!("{BRANCH_PREFIX}{}", prepared.id);
    parent
        .run(&["branch", "-f", &branch, &commit])
        .map_err(|e| format!("create branch {branch}: {e}"))?;
    if !prepared.settings.apply {
        return Ok((
            format!(
                "{} committed on branch `{branch}`; not merged (task.isolation.apply is off). Patch: {}",
                plural(files, "changed file", "changed files"),
                path.display()
            ),
            false,
        ));
    }
    // --git-path accounts for linked worktrees, where .git is a file.
    let git_path = |name| -> Result<PathBuf, String> {
        let raw = parent
            .run(&["rev-parse", "--git-path", name])
            .map_err(|e| e.to_string())?;
        let path = std::str::from_utf8(&raw)
            .map_err(|e| e.to_string())?
            .strip_suffix('\n')
            .ok_or("invalid git path")?;
        Ok(prepared.source.join(path))
    };
    let sequencer = git_path("sequencer")?;
    let pick = git_path("CHERRY_PICK_HEAD")?;
    let absent = |path: &Path| {
        std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    };
    if !absent(&pick) || !absent(&sequencer) {
        return Ok((
            format!(
                "branch `{branch}` not merged: workspace has an active or inaccessible cherry-pick/sequencer. Patch: {}",
                path.display()
            ),
            false,
        ));
    }
    match parent.run_committing(&["cherry-pick", "--no-edit", &commit]) {
        Ok(_) => {
            let _ = parent.run(&["branch", "-D", &branch]);
            Ok((
                format!(
                    "committed {} and cherry-picked it onto {} ({}).",
                    plural(files, "changed file", "changed files"),
                    prepared.source.display(),
                    parent
                        .line(&["rev-parse", "--short", "HEAD"])
                        .unwrap_or_default()
                ),
                false,
            ))
        }
        Err(error) => {
            if absent(&sequencer)
                && parent
                    .line(&["rev-parse", "--verify", "CHERRY_PICK_HEAD"])
                    .is_ok_and(|head| head == commit)
            {
                parent
                    .run(&["cherry-pick", "--abort"])
                    .map_err(|e| format!("abort conflicted cherry-pick of {commit}: {e}"))?;
            }
            Ok((
                format!(
                    "branch `{branch}` could not be merged ({error}); it is kept for manual resolution. Patch: {}",
                    path.display()
                ),
                false,
            ))
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Change {
    Added(String),
    Modified(String),
    Removed(String),
}

fn same_content(a: &Path, b: &Path) -> bool {
    match (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b)) {
        (Ok(ma), Ok(mb)) if ma.file_type().is_symlink() && mb.file_type().is_symlink() => {
            std::fs::read_link(a).ok() == std::fs::read_link(b).ok()
        }
        (Ok(ma), Ok(mb)) if ma.is_file() && mb.is_file() => {
            ma.len() == mb.len() && std::fs::read(a).ok() == std::fs::read(b).ok()
        }
        _ => false,
    }
}

fn plain_changes(prepared: &Prepared, manifest: &Manifest) -> Result<Vec<Change>, String> {
    let now = tree::manifest(&prepared.merged)
        .map_err(|e| format!("scan {}: {e}", prepared.merged.display()))?;
    let mut changes = Vec::new();
    for (rel, meta) in &now {
        match manifest.get(rel) {
            None => changes.push(Change::Added(rel.clone())),
            Some(before) if before != meta => {
                if !same_content(&prepared.source.join(rel), &prepared.merged.join(rel)) {
                    changes.push(Change::Modified(rel.clone()));
                }
            }
            Some(_) => {}
        }
    }
    for rel in manifest.keys() {
        if !now.contains_key(rel) {
            changes.push(Change::Removed(rel.clone()));
        }
    }
    Ok(changes)
}

fn open_regular(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        libc::O_NOFOLLOW | libc::O_NONBLOCK,
    );
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::custom_flags(
        &mut options,
        windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT,
    );
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    Ok(file)
}

fn text_of(path: &Path) -> Option<String> {
    use std::io::Read;
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.is_symlink() {
        return std::fs::read_link(path)
            .ok()?
            .into_os_string()
            .into_string()
            .ok();
    }
    if !meta.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    open_regular(path).ok()?.read_to_end(&mut bytes).ok()?;
    if bytes.iter().take(8192).any(|b| *b == 0) {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// The changes as a text diff, and whether it holds all of them (binary files are only named).
fn plain_patch(prepared: &Prepared, changes: &[Change]) -> (String, bool) {
    let mut out = String::new();
    let mut complete = true;
    for change in changes {
        let (rel, old, new) = match change {
            Change::Added(rel) => (rel, None, Some(prepared.merged.join(rel))),
            Change::Modified(rel) => (
                rel,
                Some(prepared.source.join(rel)),
                Some(prepared.merged.join(rel)),
            ),
            Change::Removed(rel) => (rel, Some(prepared.source.join(rel)), None),
        };
        let old_text = old.as_deref().map_or(Some(String::new()), text_of);
        let new_text = new.as_deref().map_or(Some(String::new()), text_of);
        let (Some(old_text), Some(new_text)) = (old_text, new_text) else {
            complete = false;
            out.push_str(&format!("Binary files a/{rel} and b/{rel} differ\n"));
            continue;
        };
        let a = if old.is_some() {
            format!("a/{rel}")
        } else {
            "/dev/null".into()
        };
        let b = if new.is_some() {
            format!("b/{rel}")
        } else {
            "/dev/null".into()
        };
        let diff = similar::TextDiff::from_lines(&old_text, &new_text);
        out.push_str(&format!("diff --git a/{rel} b/{rel}\n"));
        out.push_str(
            &diff
                .unified_diff()
                .context_radius(3)
                .header(&a, &b)
                .to_string(),
        );
    }
    (out, complete)
}

fn install_entry(src: &Path, dst: &Path, roots: Roots<'_>) -> std::io::Result<()> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file_type = std::fs::symlink_metadata(src)?.file_type();
    if file_type.is_symlink() {
        return tree::copy_symlink(src, dst, file_type, roots);
    }
    let mut source = open_regular(src)?;
    let meta = source.metadata()?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut dest = options.open(dst)?;
    std::io::copy(&mut source, &mut dest)?;
    if let Ok(mtime) = meta.modified() {
        let _ = dest.set_modified(mtime);
    }
    dest.set_permissions(meta.permissions())
}

/// The write-back of a plain copy. New contents are written beside their targets first and the
/// originals are moved aside rather than deleted, so a failure at any point can be undone.
#[derive(Default)]
struct WriteBack {
    /// `(new content, target)` not yet in place.
    staged: Vec<(PathBuf, PathBuf)>,
    /// `(target, original)` moved aside.
    originals: Vec<(PathBuf, PathBuf)>,
    installed: Vec<PathBuf>,
    /// Directories made for new files, outermost first.
    made_dirs: Vec<PathBuf>,
    names: usize,
}

impl WriteBack {
    /// A name in `dir` for this write-back's own files.
    fn sibling(&mut self, dir: &Path) -> PathBuf {
        self.names += 1;
        dir.join(format!(
            ".mhc-write-back-{}-{}",
            std::process::id(),
            self.names
        ))
    }

    fn run(
        &mut self,
        prepared: &Prepared,
        manifest: &Manifest,
        changes: &[Change],
    ) -> Result<(), String> {
        let roots = Roots {
            from: &prepared.merged,
            to: &prepared.source,
        };
        for change in changes {
            let (Change::Added(rel) | Change::Modified(rel)) = change else {
                continue;
            };
            let target = prepared.source.join(rel);
            // The nearest directory there is: on the target's filesystem, so a rename works.
            let dir = target
                .ancestors()
                .skip(1)
                .find(|dir| dir.is_dir())
                .unwrap_or(&prepared.source);
            let staged = self.sibling(dir);
            self.staged.push((staged.clone(), target));
            install_entry(&prepared.merged.join(rel), &staged, roots)
                .map_err(|e| format!("write {rel}: {e}"))?;
        }
        for change in changes {
            let (Change::Modified(rel) | Change::Removed(rel)) = change else {
                continue;
            };
            let target = prepared.source.join(rel);
            let aside = self.sibling(target.parent().unwrap_or(&prepared.source));
            std::fs::rename(&target, &aside).map_err(|e| format!("replace {rel}: {e}"))?;
            self.originals.push((target, aside.clone()));
            // Nobody can change it any more at its old name; an edit since the conflict check shows.
            if EntryMeta::of(&aside).as_ref() != manifest.get(rel) {
                return Err(format!("{rel} changed while the result was written back"));
            }
        }
        while let Some((staged, target)) = self.staged.last().cloned() {
            self.make_parents(&target)
                .and_then(|()| match std::fs::symlink_metadata(&target) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        std::fs::rename(&staged, &target)
                    }
                    Err(e) => Err(e),
                    Ok(_) => Err(std::io::ErrorKind::AlreadyExists.into()),
                })
                .map_err(|e| format!("write {}: {e}", target.display()))?;
            self.staged.pop();
            self.installed.push(target);
        }
        Ok(())
    }

    fn make_parents(&mut self, target: &Path) -> std::io::Result<()> {
        let mut missing: Vec<&Path> = target
            .ancestors()
            .skip(1)
            .take_while(|dir| !dir.is_dir())
            .collect();
        while let Some(dir) = missing.pop() {
            std::fs::create_dir(dir)?;
            self.made_dirs.push(dir.to_path_buf());
        }
        Ok(())
    }

    /// Puts everything back; the first original that could not be restored is reported with the
    /// name it is kept under.
    fn undo(&mut self) -> Result<(), String> {
        for (staged, _) in self.staged.drain(..) {
            let _ = tree::remove_existing(&staged);
        }
        for target in self.installed.drain(..) {
            let _ = tree::remove_existing(&target);
        }
        for dir in self.made_dirs.drain(..).rev() {
            let _ = std::fs::remove_dir(dir);
        }
        let mut failed = None;
        for (target, aside) in self.originals.drain(..) {
            if let Err(error) = std::fs::rename(&aside, &target) {
                failed.get_or_insert(format!(
                    "{} is kept as {}: {error}",
                    target.display(),
                    aside.display()
                ));
            }
        }
        failed.map_or(Ok(()), Err)
    }

    fn discard_originals(self) {
        for (_, aside) in self.originals {
            let _ = tree::remove_existing(&aside);
        }
    }
}

fn finish_plain(
    prepared: &Prepared,
    manifest: &Manifest,
    copy: &Manifest,
    succeeded: bool,
) -> Outcome {
    let changes = plain_changes(prepared, copy)?;
    if changes.is_empty() {
        return Ok(("no changes.".into(), false));
    }
    let (patch, complete) = plain_patch(prepared, &changes);
    let path = write_patch(prepared, patch.as_bytes())?;
    let files = changes.len();
    if !succeeded {
        let text = unapplied(files, &path);
        return Ok(if complete {
            (text, false)
        } else {
            (format!("{text} (binary files are only named there)."), true)
        });
    }
    if !prepared.settings.apply {
        return Ok((
            format!(
                "{} changed; not applied (task.isolation.apply is off). Patch: {}",
                plural(files, "file", "files"),
                path.display()
            ),
            true,
        ));
    }
    // All or nothing: every target must still be as it was when the copy was made.
    let conflicts: Vec<&str> = changes
        .iter()
        .filter_map(|change| {
            let (rel, expect_absent) = match change {
                Change::Added(rel) => (rel, true),
                Change::Modified(rel) | Change::Removed(rel) => (rel, false),
            };
            let target = prepared.source.join(rel);
            let unchanged = if expect_absent {
                std::fs::symlink_metadata(&target)
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            } else {
                EntryMeta::of(&target).as_ref() == manifest.get(rel)
            };
            (!unchanged).then_some(rel.as_str())
        })
        .collect();
    if !conflicts.is_empty() {
        return Ok((
            format!(
                "the workspace changed meanwhile ({}); nothing was applied. Patch: {}.",
                conflicts.join(", "),
                path.display()
            ),
            true,
        ));
    }
    let mut write_back = WriteBack::default();
    if let Err(error) = write_back.run(prepared, manifest, &changes) {
        return Err(match write_back.undo() {
            Ok(()) => format!("{error}; the workspace was left as it was"),
            Err(undo) => format!("{error}; restoring the workspace also failed: {undo}"),
        });
    }
    write_back.discard_originals();
    Ok((
        format!(
            "applied {} to {} (patch kept at {}).",
            plural(files, "changed file", "changed files"),
            prepared.source.display(),
            path.display()
        ),
        false,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dirs() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().expect("tmp");
        let (source, wt) = (dir.path().join("src"), dir.path().join("wt"));
        std::fs::create_dir(&source).expect("mkdir");
        std::fs::write(source.join("a.txt"), "a\n").expect("write");
        std::fs::write(source.join("b.txt"), "b\n").expect("write");
        (dir, canonical(&source), wt)
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .expect("dir")
            .map(|entry| entry.expect("entry").file_name().to_string_lossy().into())
            .collect();
        names.sort();
        names
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        Git::new(dir).line(args).expect("git")
    }

    /// [`dirs`] with the source committed to a repository.
    fn repo_dirs() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let (dir, source, wt) = dirs();
        git(&source, &["init", "-q"]);
        git(&source, &["config", "core.autocrlf", "false"]);
        std::fs::create_dir(source.join("real")).expect("mkdir");
        std::fs::write(source.join("real/f.txt"), "old\n").expect("write");
        git(&source, &["add", "."]);
        Git::new(&source)
            .run_committing(&["commit", "-q", "--no-gpg-sign", "-m", "init"])
            .expect("commit");
        (dir, source, wt)
    }

    /// Every way a worktree is removed: Git for Windows would delete what a junction leads to.
    #[test]
    fn removing_a_worktree_keeps_the_files_its_links_lead_to() {
        let (dir, source, wt) = repo_dirs();
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).expect("mkdir");
        std::fs::write(outside.join("keep.txt"), "keep\n").expect("write");
        let link = |merged: &Path| {
            maho_support::create_dir_link(&outside, &merged.join("data")).expect("link");
        };
        let check = |merged: &Path| {
            assert_eq!(
                std::fs::read_to_string(outside.join("keep.txt")).expect("kept"),
                "keep\n"
            );
            assert!(!merged.exists());
            let list = git(&source, &["worktree", "list", "--porcelain"]);
            assert_eq!(list.matches("worktree ").count(), 1, "{list}");
        };
        let settings = IsolationSettings::default();

        let ended = prepare(&wt, "Ended", &source, &settings).expect("prepare");
        assert_eq!(ended.kind, BackendKind::Worktree);
        link(&ended.merged);
        finish(&ended, false);
        check(&ended.merged);

        let left = prepare(&wt, "Left", &source, &settings).expect("prepare");
        link(&left.merged);
        let mut marker = owner::read_owner(&left.base).expect("marker");
        marker.pid = u32::MAX - 7;
        std::fs::write(
            left.base.join(owner::OWNER_FILE),
            serde_json::to_vec(&marker).expect("json"),
        )
        .expect("write");
        // `prepare` resolves links, and the temporary folder of macOS is behind one.
        let wt = canonical(&wt);
        assert_eq!(
            owner::clear_stale(&wt, false),
            std::slice::from_ref(&left.base)
        );
        check(&left.merged);

        let rcopy = crate::iso::backend(crate::iso::BackendKind::Rcopy);
        let merged = dir.path().join("rcopy/m");
        rcopy.start(&source, &merged).expect("start");
        link(&merged);
        rcopy.stop(&merged).expect("stop");
        check(&merged);
    }

    /// What a cleanup or a `git worktree add` that was killed leaves in the repository does not stop
    /// the next run of the task.
    #[test]
    fn a_worktree_that_is_gone_but_registered_does_not_block_the_task() {
        let (_dir, source, wt) = repo_dirs();
        let settings = IsolationSettings::default();
        for locked in [false, true] {
            let first = prepare(&wt, "T", &source, &settings).expect("prepare");
            assert_eq!(first.kind, BackendKind::Worktree);
            if locked {
                git(
                    &source,
                    &["worktree", "lock", &first.merged.to_string_lossy()],
                );
            }
            tree::remove_existing(&first.base).expect("remove");
            let again = prepare(&wt, "T", &source, &settings).expect("prepare again");
            assert!(again.merged.join("a.txt").exists());
            cleanup(&again);
            let list = git(&source, &["worktree", "list", "--porcelain"]);
            assert_eq!(list.matches("worktree ").count(), 1, "{list}");
        }
    }

    /// The marker outlives a view that could not be removed, so a sweep can finish the work.
    #[cfg(windows)]
    #[test]
    fn a_cleanup_stopped_by_an_open_file_keeps_the_marker() {
        use std::os::windows::fs::OpenOptionsExt;
        let (_dir, source, wt) = repo_dirs();
        let settings = IsolationSettings::default();
        let first = prepare(&wt, "T", &source, &settings).expect("prepare");
        let open = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(first.merged.join("a.txt"))
            .expect("open");
        cleanup(&first);
        assert!(owner::read_owner(&first.base).is_some());
        drop(open);
        prepare(&wt, "T", &source, &settings).expect("prepare again");
    }

    #[test]
    fn a_deleted_replacement_link_is_reported() {
        let (_dir, source, wt) = repo_dirs();
        let mut prepared =
            prepare(&wt, "T", &source, &IsolationSettings::default()).expect("prepare");
        let Baseline::Git { junctions, .. } = &mut prepared.baseline else {
            panic!("git baseline");
        };
        // The copy had a link here that the child deleted.
        junctions.push("link".into());
        let note = finish(&prepared, true);
        assert!(
            note.ends_with(
                "no changes. The task also deleted 1 link (link), which the workspace still has."
            ),
            "{note}"
        );
    }

    /// The junction stands for a symlink of the parent. Making that symlink needs the right whose
    /// absence makes the junction, so the test puts the junction there itself.
    #[cfg(windows)]
    #[test]
    fn an_edit_in_a_folder_that_a_junction_leads_to_is_applied_once() {
        let (_dir, source, wt) = repo_dirs();
        let mut prepared =
            prepare(&wt, "T", &source, &IsolationSettings::default()).expect("prepare");
        assert_eq!(prepared.kind, BackendKind::Worktree);
        maho_support::create_dir_link(Path::new("real"), &prepared.merged.join("link"))
            .expect("junction");
        prepared.baseline = git_baseline(&prepared.merged, &prepared.base).expect("baseline");
        let Baseline::Git { junctions, .. } = &prepared.baseline else {
            panic!("git baseline");
        };
        assert_eq!(junctions, &["link"]);
        std::fs::write(prepared.merged.join("real/f.txt"), "new\n").expect("write");
        let note = finish(&prepared, true);
        assert!(note.contains("applied 1 changed file "), "{note}");
        assert_eq!(
            std::fs::read_to_string(source.join("real/f.txt")).expect("read"),
            "new\n"
        );
        assert!(!source.join("link").exists());
    }

    #[test]
    fn a_slot_in_use_by_another_live_process_is_left_alone() {
        let (_dir, source, wt) = dirs();
        let settings = IsolationSettings::default();
        let first = prepare(&wt, "T", &source, &settings).expect("prepare");
        let marker = first.base.join(owner::OWNER_FILE);
        let mut value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&marker).expect("marker")).expect("json");
        // Runs until its input is closed.
        let mut other = std::process::Command::new("git")
            .args(["hash-object", "--stdin"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("git");
        let pid = other.id();
        value["pid"] = pid.into();
        value["startToken"] = owner::process_start_token(pid)
            .expect("this system tells the start")
            .into();
        std::fs::write(&marker, value.to_string()).expect("write");

        let error = prepare(&wt, "T", &source, &settings).expect_err("in use");
        assert!(error.contains(&format!("process {pid}")), "{error}");
        assert!(first.merged.join("a.txt").exists());

        // The same slot is taken over when the process with that pid is not its owner.
        value["startToken"] = "another process had this pid".into();
        std::fs::write(&marker, value.to_string()).expect("write");
        prepare(&wt, "T", &source, &settings).expect("taken over");
        drop(other.stdin.take());
        assert!(other.wait().expect("wait").success());
    }

    /// Windows without the right to make symlinks: the copy holds a file where the parent has a
    /// link. The child's version of that file must not replace the link.
    #[cfg(unix)]
    #[test]
    fn a_file_copied_for_a_link_is_not_written_back_over_the_link() {
        let (_dir, source, wt) = dirs();
        let link = source.join("link.txt");
        std::os::unix::fs::symlink("a.txt", &link).expect("symlink");
        let prepare_with_file = |id: &str| {
            let mut prepared =
                prepare(&wt, id, &source, &IsolationSettings::default()).expect("prepare");
            let copied = prepared.merged.join("link.txt");
            std::fs::remove_file(&copied).expect("rm");
            std::fs::write(&copied, "a\n").expect("write");
            let manifest = tree::manifest(&prepared.merged).expect("scan");
            prepared.baseline = Baseline::Plain {
                source: manifest.clone(),
                copy: manifest,
            };
            (prepared, copied)
        };
        let (untouched, _) = prepare_with_file("Untouched");
        assert!(finish(&untouched, true).ends_with("no changes."));

        let (edited, copied) = prepare_with_file("Edited");
        std::fs::write(&copied, "child's version\n").expect("write");
        let note = finish(&edited, true);
        assert!(note.contains("changed meanwhile (link.txt)"), "{note}");
        assert_eq!(
            std::fs::read_link(&link).expect("still a link"),
            Path::new("a.txt")
        );
        assert_eq!(
            std::fs::read_to_string(source.join("a.txt")).expect("read"),
            "a\n"
        );
    }

    #[test]
    fn a_view_that_cannot_be_moved_is_copied_out_and_no_longer_uses_the_slot() {
        let (_dir, source, wt) = dirs();
        let mut prepared =
            prepare(&wt, "T", &source, &IsolationSettings::default()).expect("prepare");
        prepared.kind = BackendKind::Cow(crate::iso::BackendKind::Overlayfs);
        std::fs::write(prepared.merged.join("a.txt"), "result\n").expect("write");
        let kept = retain(&prepared);
        assert_eq!(
            std::fs::read_to_string(kept.join("a.txt")).expect("kept"),
            "result\n"
        );
        assert!(!prepared.base.exists());
        let marker = owner::read_owner(kept.parent().expect("base")).expect("marker");
        assert_eq!(marker.backend, "copy");
    }

    #[test]
    fn a_failed_write_back_leaves_the_workspace_as_it_was() {
        let (_dir, source, wt) = dirs();
        let prepared = prepare(&wt, "T", &source, &IsolationSettings::default()).expect("prepare");
        let Baseline::Plain {
            source: manifest, ..
        } = &prepared.baseline
        else {
            panic!("plain baseline");
        };
        std::fs::write(prepared.merged.join("a.txt"), "new\n").expect("write");
        std::fs::create_dir(prepared.merged.join("sub")).expect("mkdir");
        std::fs::write(prepared.merged.join("sub/made.txt"), "m\n").expect("write");
        let changes = [
            Change::Modified("a.txt".into()),
            Change::Added("sub/made.txt".into()),
            Change::Removed("b.txt".into()),
        ];
        // The parent edits a file after the conflict check.
        std::fs::write(source.join("b.txt"), "edited meanwhile\n").expect("write");

        let mut write_back = WriteBack::default();
        let error = write_back
            .run(&prepared, manifest, &changes)
            .expect_err("changed");
        assert!(error.contains("b.txt changed"), "{error}");
        write_back.undo().expect("undo");

        assert_eq!(names(&source), ["a.txt", "b.txt"]);
        let read = |name: &str| std::fs::read_to_string(source.join(name)).expect("read");
        assert_eq!(read("a.txt"), "a\n");
        assert_eq!(read("b.txt"), "edited meanwhile\n");
    }
}
