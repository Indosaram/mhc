//! Repository facts the init-deep advisor reads through `git` (spec
//! profile-config-onboarding.md §6.2): root, HEAD, the repository key shared by linked worktrees,
//! and the drift of the tree since the last init-deep snapshot.

use crate::snapshot::SnapshotData;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Paths a drift measurement ignores besides `AGENTS.md` files: the snapshot itself.
const SNAPSHOT_PATHS: [&str; 2] = [".mhc/init-deep.json", ".omo/init-deep.json"];

/// Command-line overrides that keep a repository's own configuration from running programs while
/// the advisor reads it. The advisor runs at session start before any project-trust decision, so
/// a planted `.git/config` must not get code execution: no fsmonitor hook, no hooks, no pager, no
/// external diff or textconv driver (the drift diffs also pass `--no-ext-diff --no-textconv`).
/// Command-line `-c` values win over every config file.
const HARDENING: [&str; 7] = [
    "--no-pager",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.untrackedCache=false",
];

/// Trimmed stdout of a successful `git -C <dir> <args>`, run with [`HARDENING`] so repository
/// configuration cannot launch programs.
pub fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(HARDENING)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_EXTERNAL_DIFF")
        .env_remove("GIT_PAGER")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// The work-tree root containing `cwd`, or `None` outside a git work tree.
pub fn work_tree_root(cwd: &Path) -> Option<PathBuf> {
    if git(cwd, &["rev-parse", "--is-inside-work-tree"]).as_deref() != Some("true") {
        return None;
    }
    git(cwd, &["rev-parse", "--show-toplevel"]).map(PathBuf::from)
}

/// The current HEAD commit.
pub fn head(root: &Path) -> Option<String> {
    git(root, &["rev-parse", "HEAD"])
}

/// Lowercase hex SHA-256 of the canonical git common directory, so linked worktrees share a key.
pub fn repository_key(root: &Path) -> Option<String> {
    let common = PathBuf::from(git(root, &["rev-parse", "--git-common-dir"])?);
    let common = if common.is_absolute() {
        common
    } else {
        root.join(common)
    };
    let canonical = std::fs::canonicalize(common).ok()?;
    Some(format!(
        "{:x}",
        Sha256::digest(canonical.to_string_lossy().as_bytes())
    ))
}

/// Whether `sha` names a commit object.
pub fn is_commit(root: &Path, sha: &str) -> bool {
    !sha.is_empty()
        && !sha.starts_with('-')
        && git(root, &["cat-file", "-t", sha]).as_deref() == Some("commit")
}

/// Whether `AGENTS.md` at the root is tracked.
pub fn root_agents_tracked(root: &Path) -> bool {
    git(root, &["ls-files", "--error-unmatch", "--", "AGENTS.md"]).is_some()
}

/// How far the tree moved since a snapshot.
#[derive(Clone, Debug, PartialEq)]
pub struct Drift {
    pub commits_since: u64,
    pub touched_ratio: f64,
    pub churn_loc_ratio: f64,
    pub days_since: f64,
}

fn excluded(path: &str) -> bool {
    let path = path.trim();
    let last = path.rsplit('/').next().unwrap_or(path);
    let last = last.trim_end_matches('}');
    last == "AGENTS.md"
        || SNAPSHOT_PATHS
            .iter()
            .any(|snapshot| path.ends_with(snapshot))
}

fn newline_count(path: &Path) -> u64 {
    std::fs::read(path)
        .map(|bytes| bytes.iter().filter(|byte| **byte == b'\n').count() as u64)
        .unwrap_or(0)
}

/// Measures the drift between `snapshot.commit_sha` and HEAD at `now_ms`.
pub fn drift(root: &Path, snapshot: &SnapshotData, now_ms: i64) -> Option<Drift> {
    let sha = snapshot.commit_sha.as_str();
    let range = format!("{sha}..HEAD");
    let commits_since = git(root, &["rev-list", "--count", &range])?
        .parse::<u64>()
        .ok()?;
    let changed = git(
        root,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--name-only",
            "-M",
            sha,
            "HEAD",
            "--",
        ],
    )?;
    let touched = changed
        .lines()
        .filter(|line| !line.trim().is_empty() && !excluded(line))
        .count();
    let tracked = git(root, &["ls-files"])?;
    let tracked: Vec<&str> = tracked.lines().filter(|line| !line.is_empty()).collect();
    let numstat = git(
        root,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--numstat",
            "-M",
            sha,
            "HEAD",
            "--",
        ],
    )?;
    let mut churn = 0_u64;
    for line in numstat.lines() {
        let mut fields = line.splitn(3, '\t');
        let (Some(added), Some(deleted), Some(path)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if excluded(path) {
            continue;
        }
        if let (Ok(added), Ok(deleted)) = (added.parse::<u64>(), deleted.parse::<u64>()) {
            churn += added + deleted;
        }
    }
    let source_lines: u64 = tracked
        .iter()
        .filter(|path| crate::coverage::is_source_file(path))
        .map(|path| newline_count(&root.join(path)))
        .sum();
    let ratio = |part: f64, whole: f64| part / whole.max(1.0);
    Some(Drift {
        commits_since,
        touched_ratio: ratio(touched as f64, tracked.len() as f64),
        churn_loc_ratio: ratio(churn as f64, source_lines as f64),
        days_since: (now_ms as f64 - snapshot.timestamp) / 86_400_000.0,
    })
}
