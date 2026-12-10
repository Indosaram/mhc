//! `/memory doctor [--json] [--fix [--dry-run]]` (`docs/cleanroom/specs/memory-surface.md` §3.3):
//! read-only health checks of one identity's store, optional repairs, and the one-line summary the
//! built-in `/doctor` shows.
use std::path::{Path, PathBuf};

use serde_json::json;

use super::{CommandHost, CommandScope, Level, Reply, parse_args};
use crate::engine::{EngineConfig, MemoryStore};
use crate::stale_holder::{ProcessLiveness, ReflectionLockProbe, SystemReflectionLockProbe};

pub const GRAMMAR: &str = "/memory doctor [--json] [--fix [--dry-run]]";
const MIN_FREE_BYTES: u64 = 100 * 1024 * 1024;
const STREAK_WARN: usize = 3;
const HOOK_NAMES: [&str; 3] = ["pre-commit", "commit-msg", "post-commit"];

/// One check's outcome; the names are read by scripts through `--json`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CheckLevel {
    Ok,
    Warn,
    Fail,
}

impl CheckLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Fail => "fail",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub name: String,
    pub level: CheckLevel,
    pub detail: String,
}

fn check(name: &str, level: CheckLevel, detail: impl Into<String>) -> Check {
    Check {
        name: name.to_owned(),
        level,
        detail: detail.into(),
    }
}

/// Every `.md` file of the working tree outside `skills/` and `.git`, as repository paths.
fn markdown_files(repo: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let Ok(relative) = path.strip_prefix(root) else {
                continue;
            };
            let relative = relative.to_string_lossy().replace('\\', "/");
            if kind.is_dir() {
                if relative != ".git" && relative != "skills" {
                    walk(root, &path, out);
                }
            } else if kind.is_file() && relative.ends_with(".md") {
                out.push(relative);
            }
        }
    }
    let mut out = Vec::new();
    walk(repo, repo, &mut out);
    out.sort();
    out
}

fn frontmatter_check(store: &MemoryStore) -> Check {
    let problems: Vec<String> = markdown_files(&store.paths.repo)
        .into_iter()
        .filter_map(|path| {
            let reason = match std::fs::read_to_string(store.paths.repo.join(&path)) {
                Ok(text) => crate::normalize::parse_memory_file(&text).err()?.message,
                Err(error) => error.to_string(),
            };
            Some(format!("{path} ({reason})"))
        })
        .collect();
    if problems.is_empty() {
        check(
            "frontmatter",
            CheckLevel::Ok,
            "every note has a description",
        )
    } else {
        check(
            "frontmatter",
            CheckLevel::Fail,
            format!("{} files: {}", problems.len(), problems.join("; ")),
        )
    }
}

fn lock_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            lock_files(&path, out);
        } else if !entry.file_name().to_string_lossy().contains(".candidate-") {
            out.push(path);
        }
    }
}

/// Lock files under `locks/` held by a process of this host that no longer exists.
pub fn stale_locks(store: &MemoryStore) -> Vec<PathBuf> {
    let host = crate::host_identity::hostname();
    let mut files = Vec::new();
    lock_files(&store.paths.locks, &mut files);
    files.sort();
    files
        .into_iter()
        .filter(|path| is_stale_lock(path, &host))
        .collect()
}

fn is_stale_lock(path: &Path, host: &str) -> bool {
    matches!(
        crate::lock_acquire::read_owner(path),
        Ok(Some(Some(record)))
            if record.hostname == host
                && SystemReflectionLockProbe.pid_liveness(record.pid) == ProcessLiveness::Dead
    )
}

fn relative_to(path: &Path, base: &Path) -> String {
    path.strip_prefix(base)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

fn reflection_check(store: &MemoryStore) -> Check {
    match crate::reflection_lane::newest_record(store) {
        Some(record) if record.consecutive_failures >= STREAK_WARN => check(
            "reflection-health",
            CheckLevel::Warn,
            format!(
                "{} failed runs in a row; the last ({}) ended {}",
                record.consecutive_failures, record.run_id, record.outcome
            ),
        ),
        Some(record) => check(
            "reflection-health",
            CheckLevel::Ok,
            format!("last run {} ended {}", record.run_id, record.outcome),
        ),
        None => check("reflection-health", CheckLevel::Ok, "no runs yet"),
    }
}

fn tokens_check(store: &MemoryStore, config: &EngineConfig) -> Check {
    let limit = config.number(
        "/compile_warn_tokens",
        crate::engine_prompt::DEFAULT_WARN_TOKENS,
    );
    match crate::engine_prompt::project(store, config, chrono::Utc::now().timestamp_millis(), None)
    {
        Ok(projected) => {
            let estimate = (projected.block.chars().count() / 4) as u64;
            let detail = format!("about {estimate} tokens of {limit} (memory.compile_warn_tokens)");
            if estimate < limit {
                check("tokens", CheckLevel::Ok, detail)
            } else {
                check("tokens", CheckLevel::Warn, detail)
            }
        }
        Err(error) => check(
            "tokens",
            CheckLevel::Warn,
            format!("projection failed: {error}"),
        ),
    }
}

#[cfg(unix)]
fn free_bytes(path: &Path) -> Option<u64> {
    let existing = path.ancestors().find(|dir| dir.exists())?;
    let stats = nix::sys::statvfs::statvfs(existing).ok()?;
    #[allow(clippy::useless_conversion)]
    let bytes =
        u64::from(stats.blocks_available()).saturating_mul(u64::from(stats.fragment_size()));
    Some(bytes)
}

#[cfg(not(unix))]
fn free_bytes(_path: &Path) -> Option<u64> {
    None
}

fn disk_check(memory_root: &Path) -> Check {
    match free_bytes(memory_root) {
        Some(bytes) if bytes >= MIN_FREE_BYTES => check(
            "disk",
            CheckLevel::Ok,
            format!("{} MiB free", bytes / (1024 * 1024)),
        ),
        Some(bytes) => check(
            "disk",
            CheckLevel::Warn,
            format!("only {bytes} bytes free under {}", memory_root.display()),
        ),
        None => check(
            "disk",
            CheckLevel::Ok,
            "free space not measured on this platform",
        ),
    }
}

fn audit_checks(store: &MemoryStore) -> Vec<Check> {
    let files: Vec<(String, Vec<u8>)> = store
        .working_files()
        .into_iter()
        .map(|(path, text)| (path, text.into_bytes()))
        .collect();
    let report = crate::audit::audit_files(&files, &crate::audit::MemoryAuditOptions::default());
    if report.issues.is_empty() {
        return vec![check("audit", CheckLevel::Ok, "no issues")];
    }
    report
        .issues
        .iter()
        .map(|issue| {
            let level = if issue.code == "file_unreadable" || issue.code == "frontmatter_invalid" {
                CheckLevel::Fail
            } else {
                CheckLevel::Warn
            };
            check(
                &format!("audit:{}", issue.code),
                level,
                format!("{}: {}", issue.path, issue.detail),
            )
        })
        .collect()
}

fn facts_check(store: &MemoryStore) -> Check {
    let parked: Vec<_> = crate::facts_lane::read_failures(store)
        .into_iter()
        .filter(|record| record.state == crate::failure_backoff::FailureState::Parked)
        .collect();
    match parked
        .iter()
        .min_by(|left, right| left.first_failure_at.cmp(&right.first_failure_at))
    {
        None => check("facts", CheckLevel::Ok, "no parked extractions"),
        Some(oldest) => check(
            "facts",
            CheckLevel::Warn,
            format!(
                "{} parked; oldest: {} ({}); /facts retry clears them",
                parked.len(),
                oldest.conversation_id,
                oldest.last_reason.as_str()
            ),
        ),
    }
}

fn agreements_check(store: &MemoryStore) -> Check {
    let Ok(text) = std::fs::read_to_string(store.paths.repo.join("system/agreements.md")) else {
        return check("agreements", CheckLevel::Ok, "no agreements file");
    };
    let mismatches = crate::agreements::Agreements::parse(&text).mismatches();
    if mismatches.is_empty() {
        check("agreements", CheckLevel::Ok, "counts match their history")
    } else {
        check("agreements", CheckLevel::Warn, mismatches.join("; "))
    }
}

/// Executables an old hook runs that no longer exist.
fn missing_hook_targets(text: &str) -> Vec<String> {
    let mut missing = Vec::new();
    for line in text.lines() {
        if !line.contains("--memory-hook") && !line.contains("--memory-supervisor") {
            continue;
        }
        let target = line
            .split_whitespace()
            .map(|word| word.trim_matches(['"', '\'', ';']))
            .find(|word| Path::new(word).is_absolute());
        if let Some(target) = target
            && !Path::new(target).exists()
            && !missing.iter().any(|known| known == target)
        {
            missing.push(target.to_owned());
        }
    }
    missing
}

fn hooks_check(store: &MemoryStore) -> Check {
    let hooks = store.paths.repo.join(".git").join("hooks");
    let broken: Vec<String> = HOOK_NAMES
        .iter()
        .filter_map(|name| {
            let text = std::fs::read_to_string(hooks.join(name)).ok()?;
            let missing = missing_hook_targets(&text);
            (!missing.is_empty()).then(|| format!("{name} runs {}", missing.join(", ")))
        })
        .collect();
    if broken.is_empty() {
        check(
            "hooks",
            CheckLevel::Ok,
            "no hook points at a missing program",
        )
    } else {
        check(
            "hooks",
            CheckLevel::Warn,
            format!("{}; run /memfs repair", broken.join("; ")),
        )
    }
}

/// Run every check (§3.3 table) for `store`.
pub fn run_checks(store: &MemoryStore, config: &EngineConfig, memory_root: &Path) -> Vec<Check> {
    if !store.paths.repo.join(".git").exists() {
        return vec![check(
            "repository",
            CheckLevel::Fail,
            format!(
                "{} is not a git repository; run /memfs init",
                store.paths.repo.display()
            ),
        )];
    }
    let mut checks = vec![
        check(
            "repository",
            CheckLevel::Ok,
            store.paths.repo.display().to_string(),
        ),
        frontmatter_check(store),
        if store.paths.repo.join("system/persona.md").is_file() {
            check("persona", CheckLevel::Ok, "system/persona.md present")
        } else {
            check("persona", CheckLevel::Warn, "system/persona.md is missing")
        },
    ];
    let stale = stale_locks(store);
    checks.push(if stale.is_empty() {
        check("locks", CheckLevel::Ok, "no stale locks")
    } else {
        check(
            "locks",
            CheckLevel::Warn,
            format!(
                "held by dead processes: {}",
                stale
                    .iter()
                    .map(|path| relative_to(path, &store.paths.root))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        )
    });
    let orphans = crate::reflection_lane::orphan_worktrees(store, config);
    checks.push(if orphans.is_empty() {
        check("worktrees", CheckLevel::Ok, "no leftover run worktrees")
    } else {
        check(
            "worktrees",
            CheckLevel::Warn,
            format!("leftover run worktrees: {}", orphans.join(", ")),
        )
    });
    checks.push(reflection_check(store));
    checks.push(tokens_check(store, config));
    checks.push(disk_check(memory_root));
    checks.extend(audit_checks(store));
    checks.push(facts_check(store));
    checks.push(agreements_check(store));
    checks.push(hooks_check(store));
    checks
}

pub fn worst(checks: &[Check]) -> CheckLevel {
    checks
        .iter()
        .map(|check| check.level)
        .max()
        .unwrap_or(CheckLevel::Ok)
}

/// The line the built-in `/doctor` shows for memory.
pub fn summary_line(checks: &[Check]) -> String {
    let count = |level| checks.iter().filter(|check| check.level == level).count();
    format!(
        "memory: {} ({} warnings, {} failures) — /memory doctor for details",
        worst(checks).as_str(),
        count(CheckLevel::Warn),
        count(CheckLevel::Fail)
    )
}

fn fixes(store: &MemoryStore, config: &EngineConfig, dry_run: bool) -> Vec<String> {
    let mut lines = Vec::new();
    let host = crate::host_identity::hostname();
    for path in stale_locks(store) {
        let shown = relative_to(&path, &store.paths.root);
        if dry_run {
            lines.push(format!("[fix] would remove stale lock {shown}"));
        } else if !is_stale_lock(&path, &host) {
            lines.push(format!(
                "[fix] kept {shown}: its holder is no longer provably dead"
            ));
        } else {
            match std::fs::remove_file(&path) {
                Ok(()) => lines.push(format!("[fix] removed stale lock {shown}")),
                Err(error) => lines.push(format!("[fix] could not remove {shown}: {error}")),
            }
        }
    }
    for run_id in crate::reflection_lane::orphan_worktrees(store, config) {
        if dry_run {
            lines.push(format!(
                "[fix] would remove leftover worktree of run {run_id}"
            ));
            continue;
        }
        match crate::reflection_lane::remove_orphan_worktree(store, &run_id) {
            Ok(()) => lines.push(format!("[fix] removed leftover worktree of run {run_id}")),
            Err(reason) => lines.push(format!("[fix] kept worktree of run {run_id}: {reason}")),
        }
    }
    match super::store::repair_skill_names(store, dry_run) {
        Ok(report) => {
            let verb = if dry_run { "would add" } else { "added" };
            for path in &report.repaired {
                lines.push(format!("[fix] {verb} the missing name to {path}"));
            }
            if report.sha.is_some() {
                store.push_in_background(config);
            }
        }
        Err(error) => lines.push(format!("[fix] skill repair failed: {error}")),
    }
    if lines.is_empty() {
        lines.push("[fix] nothing to fix".to_owned());
    }
    lines
}

/// `/memory doctor` (§3.3); `raw` is what follows `doctor`.
pub fn doctor(scope: &CommandScope, host: &dyn CommandHost, raw: &str) -> Reply {
    let args = match parse_args(raw, &["json", "fix", "dry-run"], &[]) {
        Ok(args) => args,
        Err(error) => return Reply::usage(GRAMMAR, &error),
    };
    if !args.positionals.is_empty() {
        return Reply::usage(GRAMMAR, "Unexpected arguments.");
    }
    if args.has("dry-run") && !args.has("fix") {
        return Reply::usage(GRAMMAR, "--dry-run only goes with --fix.");
    }
    let store = &scope.store;
    let checks = run_checks(store, &scope.config, &scope.memory_root);
    let level = worst(&checks);
    let fix_lines = if !args.has("fix") {
        Vec::new()
    } else if host.write_denied() {
        vec!["[fix] skipped: memory writes are denied for this session".to_owned()]
    } else if store.paths.repo.join(".git").exists() {
        fixes(store, &scope.config, args.has("dry-run"))
    } else {
        vec!["[fix] skipped: there is no repository; run /memfs init".to_owned()]
    };
    let reply_level = match level {
        CheckLevel::Ok => Level::Info,
        CheckLevel::Warn => Level::Warning,
        CheckLevel::Fail => Level::Error,
    };
    if args.has("json") {
        let mut value = json!({
            "identity": store.identity,
            "level": level.as_str(),
            "checks": checks.iter().map(|check| json!({
                "name": check.name,
                "level": check.level.as_str(),
                "detail": check.detail,
            })).collect::<Vec<_>>(),
        });
        if args.has("fix") {
            value["fixes"] = json!(fix_lines);
        }
        return Reply {
            text: serde_json::to_string_pretty(&value).unwrap_or_else(|error| error.to_string()),
            level: reply_level,
        };
    }
    let mut lines = vec![format!("Memory doctor for {}", store.identity)];
    lines.extend(checks.iter().map(|check| {
        format!(
            "[{}] {}: {}",
            check.level.as_str(),
            check.name,
            check.detail
        )
    }));
    lines.extend(fix_lines);
    lines.push(
        match level {
            CheckLevel::Fail => "Memory has failures: fix them, then run /memory doctor again.",
            CheckLevel::Warn => "Memory still works; the warnings above are worth a look.",
            CheckLevel::Ok => "Memory is healthy.",
        }
        .to_owned(),
    );
    Reply {
        text: lines.join("\n"),
        level: reply_level,
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::{FakeHost, scope};
    use super::*;
    use serde_json::json;

    fn dead_pid() -> u32 {
        let mut child = std::process::Command::new("git")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("spawn");
        let pid = child.id();
        child.wait().expect("wait");
        pid
    }

    fn stale_lock(store: &MemoryStore) -> PathBuf {
        let mut record = crate::lock_record::create_lock_record(
            &crate::host_identity::SystemLockHost,
            "test-holder",
            crate::lock_record::CreateLockRecordOptions::default(),
        )
        .expect("record");
        record.pid = dead_pid();
        let path = store.paths.locks.join("memory-write.lock");
        std::fs::write(&path, serde_json::to_string(&record).expect("json")).expect("lock");
        path
    }

    #[test]
    fn a_missing_repository_reports_only_that() {
        let dir = tempfile::tempdir().expect("dir");
        let scope = scope(dir.path(), json!({}));
        std::fs::remove_dir_all(scope.store.paths.repo.join(".git")).expect("rm .git");
        let checks = run_checks(&scope.store, &scope.config, dir.path());
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].name, "repository");
        assert_eq!(checks[0].level, CheckLevel::Fail);
        assert!(checks[0].detail.contains("/memfs init"));
    }

    #[test]
    fn a_note_without_description_fails_frontmatter() {
        let dir = tempfile::tempdir().expect("dir");
        let scope = scope(dir.path(), json!({}));
        std::fs::create_dir_all(scope.store.paths.repo.join("notes")).expect("notes");
        std::fs::write(
            scope.store.paths.repo.join("notes/release.md"),
            "---\ntitle: no description here\n---\nbody\n",
        )
        .expect("note");
        let checks = run_checks(&scope.store, &scope.config, dir.path());
        let frontmatter = checks
            .iter()
            .find(|check| check.name == "frontmatter")
            .expect("check");
        assert_eq!(frontmatter.level, CheckLevel::Fail);
        assert!(frontmatter.detail.contains("notes/release.md"));
    }

    #[test]
    fn dry_run_needs_fix() {
        let dir = tempfile::tempdir().expect("dir");
        let scope = scope(dir.path(), json!({}));
        let reply = doctor(&scope, &FakeHost::default(), "--dry-run");
        assert_eq!(reply.level, Level::Error);
        assert!(reply.text.contains("Usage:"));
    }

    #[test]
    fn a_stale_lock_survives_dry_run_and_goes_with_fix() {
        let dir = tempfile::tempdir().expect("dir");
        let scope = scope(dir.path(), json!({}));
        let lock = stale_lock(&scope.store);
        let reply = doctor(&scope, &FakeHost::default(), "--fix --dry-run");
        assert!(lock.exists());
        assert!(
            reply
                .text
                .lines()
                .any(|line| line.starts_with("[fix]") && line.contains("memory-write.lock")),
            "{}",
            reply.text
        );
        let reply = doctor(&scope, &FakeHost::default(), "--fix");
        assert!(!lock.exists(), "{}", reply.text);
    }

    #[test]
    fn json_output_has_the_three_keys() {
        let dir = tempfile::tempdir().expect("dir");
        let scope = scope(dir.path(), json!({}));
        let reply = doctor(&scope, &FakeHost::default(), "--json");
        let value: serde_json::Value = serde_json::from_str(&reply.text).expect("json");
        assert_eq!(value["identity"], "proj-12345678");
        assert!(value["level"].is_string());
        assert!(
            value["checks"]
                .as_array()
                .is_some_and(|checks| !checks.is_empty())
        );
    }

    #[test]
    fn a_hook_running_a_missing_program_is_reported() {
        let text = "#!/bin/sh\nif [ -x \"/opt/gone/mhc-2026\" ]; then\n  \"/opt/gone/mhc-2026\" --memory-hook pre-commit || exit 1\nfi\n";
        assert_eq!(missing_hook_targets(text), vec!["/opt/gone/mhc-2026"]);
        assert!(missing_hook_targets("#!/bin/sh\nexit 0\n").is_empty());
    }

    #[test]
    fn the_summary_counts_levels() {
        let checks = vec![
            check("a", CheckLevel::Ok, ""),
            check("b", CheckLevel::Warn, ""),
            check("c", CheckLevel::Warn, ""),
        ];
        assert_eq!(
            summary_line(&checks),
            "memory: warn (2 warnings, 0 failures) — /memory doctor for details"
        );
    }
}
