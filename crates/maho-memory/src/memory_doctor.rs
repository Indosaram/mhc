//! `/memory doctor`: health checks of one memory store, and the repairs `--fix` applies.
//!
//! Behaviour spec: `docs/cleanroom/specs/memory-surface.md` §3.3 and §5. The check names and the
//! JSON keys are interface facts that scripts read.
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::agreements::Agreements;
use crate::audit::{MemoryAuditOptions, audit_files};
use crate::engine::{EngineConfig, MemoryStore, lock_state};
use crate::failure_backoff::FailureState;
use crate::lock_acquire::{Freshness, HOLDER_SUFFIX, LockState, REMOVAL_GUARD_SUFFIX, release};
use crate::lock_record::LockRecord;

/// The argument grammar, quoted in every usage error.
pub const USAGE: &str = "Usage: /memory doctor [--json] [--fix [--dry-run]]";
/// Free space under which the `disk` check warns.
pub const MIN_FREE_BYTES: u64 = 100 * 1024 * 1024;
/// The reflection failure streak from which `reflection-health` warns.
pub const STREAK_WARN_AT: usize = 3;
/// Subject of the commit a skill-name repair makes.
pub const SKILL_REPAIR_SUBJECT: &str = "chore(memory): repair skill names";

/// How a check came out; the worst level of a report is the level of the report.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Ok,
    Warn,
    Fail,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Fail => "fail",
        }
    }
}

/// One finished check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub name: String,
    pub level: Level,
    pub detail: String,
}

impl Check {
    fn new(name: impl Into<String>, level: Level, detail: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            level,
            detail: detail.into(),
        }
    }
}

/// Every check of one identity's store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub identity: String,
    pub checks: Vec<Check>,
}

impl Report {
    /// The worst level of any check.
    pub fn level(&self) -> Level {
        self.checks
            .iter()
            .map(|check| check.level)
            .max()
            .unwrap_or(Level::Ok)
    }

    /// The text `/memory doctor` prints: a header, one line per check, and a closing line.
    pub fn render(&self) -> String {
        let mut lines = vec![format!("Memory doctor: {}", self.identity)];
        lines.extend(self.checks.iter().map(|check| {
            format!(
                "[{}] {}: {}",
                check.level.as_str(),
                check.name,
                check.detail
            )
        }));
        lines.push(
            match self.level() {
                Level::Fail => "Fix the failures above, then run /memory doctor again.",
                Level::Warn => "Memory still works; the warnings above are worth a look.",
                Level::Ok => "Every check passed.",
            }
            .to_owned(),
        );
        lines.join("\n")
    }

    /// The `--json` object.
    pub fn to_json(&self) -> Value {
        json!({
            "identity": self.identity,
            "level": self.level().as_str(),
            "checks": self
                .checks
                .iter()
                .map(|check| json!({
                    "name": check.name,
                    "level": check.level.as_str(),
                    "detail": check.detail,
                }))
                .collect::<Vec<_>>(),
        })
    }

    /// The one line the built-in `/doctor` adds.
    pub fn summary_line(&self) -> String {
        let count = |level: Level| {
            self.checks
                .iter()
                .filter(|check| check.level == level)
                .count()
        };
        format!(
            "memory: {} ({} warnings, {} failures) — /memory doctor for details",
            self.level().as_str(),
            count(Level::Warn),
            count(Level::Fail)
        )
    }
}

/// What `/memory doctor` was asked to do.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub json: bool,
    pub fix: bool,
    pub dry_run: bool,
}

/// Parse the words after `/memory doctor`.
pub fn parse_options(raw: &str) -> Result<Options, String> {
    let mut options = Options::default();
    for word in raw.split_whitespace() {
        match word {
            "--json" => options.json = true,
            "--fix" => options.fix = true,
            "--dry-run" => options.dry_run = true,
            other => return Err(format!("Unexpected argument {other}. {USAGE}")),
        }
    }
    if options.dry_run && !options.fix {
        return Err(format!("--dry-run only goes with --fix. {USAGE}"));
    }
    Ok(options)
}

/// A lock file whose owner is proven dead.
struct StaleLock {
    path: PathBuf,
    record: LockRecord,
}

impl StaleLock {
    fn name(&self) -> String {
        self.path
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
    }
}

/// Files next to the lock files that are not locks themselves.
fn is_lock_helper(name: &str) -> bool {
    name.contains(".candidate-")
        || name.ends_with(REMOVAL_GUARD_SUFFIX)
        || name.ends_with(HOLDER_SUFFIX)
}

fn stale_locks(store: &MemoryStore) -> Vec<StaleLock> {
    let Ok(listing) = std::fs::read_dir(&store.paths.locks) else {
        return Vec::new();
    };
    let mut stale = Vec::new();
    for entry in listing.flatten() {
        let path = entry.path();
        if is_lock_helper(&entry.file_name().to_string_lossy())
            || !entry.file_type().is_ok_and(|kind| kind.is_file())
        {
            continue;
        }
        if let Ok(Some(LockState {
            owner: Some(record),
            freshness: Freshness::ProvenDead,
        })) = lock_state(&path)
        {
            stale.push(StaleLock { path, record });
        }
    }
    stale.sort_by(|left, right| left.path.cmp(&right.path));
    stale
}

/// Lock files under `locks/` whose holder is alive, or may be: another host, or a process that
/// cannot be probed. A removal that must not race a writer asks this first.
pub fn live_lock_holders(store: &MemoryStore) -> Vec<String> {
    let Ok(listing) = std::fs::read_dir(&store.paths.locks) else {
        return Vec::new();
    };
    let mut holders = Vec::new();
    for entry in listing.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_lock_helper(&name) || !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let Ok(Some(state)) = lock_state(&entry.path()) else {
            continue;
        };
        if state.freshness == Freshness::ProvenDead {
            continue;
        }
        holders.push(match state.owner {
            Some(record) => format!("{name} (pid {} on {})", record.pid, record.hostname),
            None => format!("{name} (being written)"),
        });
    }
    holders.sort();
    holders
}

fn repo_markdown(repo: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        let Ok(listing) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in listing.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                if entry.file_name() != ".git" {
                    walk(root, &path, out);
                }
            } else if kind.is_file()
                && path.extension().is_some_and(|ext| ext == "md")
                && let Ok(relative) = path.strip_prefix(root)
                && let Ok(bytes) = std::fs::read(&path)
            {
                out.push((relative.to_string_lossy().replace('\\', "/"), bytes));
            }
        }
    }
    let mut files = Vec::new();
    walk(repo, repo, &mut files);
    files
}

#[cfg(unix)]
#[allow(clippy::useless_conversion)] // the statvfs counts are u32 on macOS and u64 on Linux
fn free_bytes(path: &Path) -> Option<u64> {
    let stat = nix::sys::statvfs::statvfs(path).ok()?;
    Some(u64::from(stat.blocks_available()).saturating_mul(u64::from(stat.fragment_size())))
}

#[cfg(not(unix))]
fn free_bytes(_path: &Path) -> Option<u64> {
    None
}

fn frontmatter_check(store: &MemoryStore) -> Check {
    let files = store.working_files();
    let content: Vec<&(String, String)> = files
        .iter()
        .filter(|(path, _)| !path.starts_with("skills/"))
        .collect();
    let broken: Vec<String> = content
        .iter()
        .filter_map(|(path, text)| {
            crate::frontmatter::describe_frontmatter_violation(text)
                .map(|reason| format!("{path} ({reason})"))
        })
        .collect();
    if broken.is_empty() {
        Check::new(
            "frontmatter",
            Level::Ok,
            format!("{} files have valid frontmatter", content.len()),
        )
    } else {
        Check::new(
            "frontmatter",
            Level::Fail,
            format!(
                "{} of {} files are invalid: {}",
                broken.len(),
                content.len(),
                broken.join("; ")
            ),
        )
    }
}

fn persona_check(store: &MemoryStore) -> Check {
    if store.paths.repo.join("system/persona.md").is_file() {
        Check::new("persona", Level::Ok, "system/persona.md exists")
    } else {
        Check::new("persona", Level::Warn, "system/persona.md is missing")
    }
}

fn locks_check(store: &MemoryStore) -> Check {
    let stale = stale_locks(store);
    if stale.is_empty() {
        return Check::new("locks", Level::Ok, "no stale lock files");
    }
    let listed: Vec<String> = stale
        .iter()
        .map(|lock| format!("{} (pid {})", lock.name(), lock.record.pid))
        .collect();
    Check::new(
        "locks",
        Level::Warn,
        format!("lock files of dead processes: {}", listed.join(", ")),
    )
}

fn worktrees_check(store: &MemoryStore) -> Check {
    match crate::reflection_lane::orphan_runs(store) {
        Ok(orphans) if orphans.is_empty() => {
            Check::new("worktrees", Level::Ok, "no leftover reflection worktrees")
        }
        Ok(orphans) => Check::new(
            "worktrees",
            Level::Warn,
            format!(
                "leftover reflection worktrees of runs nobody owns: {}",
                orphans.join(", ")
            ),
        ),
        Err(error) => Check::new(
            "worktrees",
            Level::Warn,
            format!("the reservation state could not be read: {error}"),
        ),
    }
}

fn run_branches_check(store: &MemoryStore) -> Check {
    match crate::reflection_lane::unmerged_run_branches(store) {
        Ok(branches) if branches.is_empty() => Check::new(
            "run-branches",
            Level::Ok,
            "no reflection run waits for a manual merge",
        ),
        Ok(branches) => Check::new(
            "run-branches",
            Level::Warn,
            format!(
                "reflection runs kept for a manual merge (memory.reflection.merge: integration): {}; run `git merge <branch>` in {}",
                branches.join(", "),
                store.paths.repo.display()
            ),
        ),
        Err(error) => Check::new(
            "run-branches",
            Level::Warn,
            format!("the run branches could not be listed: {error}"),
        ),
    }
}

fn reflection_health_check(store: &MemoryStore) -> Check {
    match crate::reflection_lane::newest_record(store) {
        Some(record) if record.consecutive_failures >= STREAK_WARN_AT => Check::new(
            "reflection-health",
            Level::Warn,
            format!(
                "{} runs in a row failed; the last, {}, ended with {}",
                record.consecutive_failures, record.run_id, record.outcome
            ),
        ),
        Some(record) => Check::new(
            "reflection-health",
            Level::Ok,
            format!(
                "the last run, {}, ended with {}",
                record.run_id, record.outcome
            ),
        ),
        None => Check::new("reflection-health", Level::Ok, "no reflection run yet"),
    }
}

fn tokens_check(store: &MemoryStore, config: &EngineConfig, now_ms: i64) -> Check {
    match crate::engine_prompt::project(store, config, now_ms, None) {
        Ok(projected) => match crate::engine_prompt::over_token_budget(&projected.block, config) {
            Some((tokens, limit)) => Check::new(
                "tokens",
                Level::Warn,
                format!(
                    "the memory block is about {tokens} tokens, over memory.compile_warn_tokens ({limit})"
                ),
            ),
            None => Check::new(
                "tokens",
                Level::Ok,
                format!(
                    "the memory block is about {} tokens",
                    projected.block.chars().count() / 4
                ),
            ),
        },
        Err(error) => Check::new(
            "tokens",
            Level::Warn,
            format!("memory could not be projected: {error}"),
        ),
    }
}

fn disk_check(store: &MemoryStore) -> Check {
    const MIB: u64 = 1024 * 1024;
    match free_bytes(&store.paths.repo) {
        Some(free) if free < MIN_FREE_BYTES => Check::new(
            "disk",
            Level::Warn,
            format!("only {} MiB are free on the memory filesystem", free / MIB),
        ),
        Some(free) => Check::new("disk", Level::Ok, format!("{} MiB free", free / MIB)),
        None => Check::new(
            "disk",
            Level::Ok,
            "free space is not measured on this platform",
        ),
    }
}

fn audit_checks(store: &MemoryStore) -> Vec<Check> {
    let files = repo_markdown(&store.paths.repo);
    let report = audit_files(&files, &MemoryAuditOptions::default());
    let issues: Vec<_> = report
        .issues
        .iter()
        // `project/` is a memory home of the engine that the audit's home list predates.
        .filter(|issue| issue.code != "path_orphan" || !issue.path.starts_with("project/"))
        .collect();
    if issues.is_empty() {
        return vec![Check::new(
            "audit",
            Level::Ok,
            format!("{} markdown files audited, no issues", files.len()),
        )];
    }
    issues
        .into_iter()
        .map(|issue| {
            let level = if matches!(
                issue.code.as_str(),
                "file_unreadable" | "frontmatter_invalid"
            ) {
                Level::Fail
            } else {
                Level::Warn
            };
            Check::new(
                format!("audit:{}", issue.code),
                level,
                format!("{}: {}", issue.path, issue.detail),
            )
        })
        .collect()
}

fn facts_check(store: &MemoryStore) -> Check {
    let mut parked: Vec<_> = crate::facts_lane::read_failures(store)
        .into_iter()
        .filter(|record| record.state == FailureState::Parked)
        .collect();
    parked.sort_by(|left, right| left.last_failure_at.cmp(&right.last_failure_at));
    match parked.first() {
        None => Check::new("facts", Level::Ok, "no extraction is parked"),
        Some(oldest) => Check::new(
            "facts",
            Level::Warn,
            format!(
                "{} extractions are parked; the oldest stopped on {}; /facts retry clears them",
                parked.len(),
                oldest.last_reason.as_str()
            ),
        ),
    }
}

fn agreements_check(store: &MemoryStore) -> Check {
    let Ok(text) = std::fs::read_to_string(store.paths.repo.join("system/agreements.md")) else {
        return Check::new("agreements", Level::Ok, "no agreements file");
    };
    let mismatches = Agreements::parse(&text).mismatches();
    if mismatches.is_empty() {
        Check::new("agreements", Level::Ok, "break counts match their history")
    } else {
        Check::new("agreements", Level::Warn, mismatches.join("; "))
    }
}

fn hooks_check(store: &MemoryStore) -> Check {
    let broken = crate::git_hooks::broken_hooks(&store.paths.repo);
    if broken.is_empty() {
        Check::new(
            "hooks",
            Level::Ok,
            "no git hook points at a missing executable",
        )
    } else {
        Check::new(
            "hooks",
            Level::Warn,
            format!(
                "{} point at a missing executable; run /memfs repair",
                broken.join(", ")
            ),
        )
    }
}

/// Run every check. Without a git repository only `repository` is reported.
pub fn run_checks(store: &MemoryStore, config: &EngineConfig, now_ms: i64) -> Report {
    let identity = store.identity.clone();
    if !store.paths.repo.join(".git").exists() {
        let detail = format!(
            "no git repository at {}; run /memfs init",
            store.paths.repo.display()
        );
        return Report {
            identity,
            checks: vec![Check::new("repository", Level::Fail, detail)],
        };
    }
    let mut checks = vec![
        Check::new(
            "repository",
            Level::Ok,
            format!("repository at {}", store.paths.repo.display()),
        ),
        frontmatter_check(store),
        persona_check(store),
        locks_check(store),
        worktrees_check(store),
        run_branches_check(store),
        reflection_health_check(store),
        tokens_check(store, config, now_ms),
        disk_check(store),
    ];
    checks.extend(audit_checks(store));
    checks.push(facts_check(store));
    checks.push(agreements_check(store));
    checks.push(hooks_check(store));
    Report { identity, checks }
}

/// What a skill-name repair looked at and changed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SkillRepair {
    pub scanned: usize,
    pub repaired: Vec<String>,
    /// The commit of a real run that repaired something.
    pub sha: Option<String>,
}

fn with_name(slug: &str, text: &str) -> Option<String> {
    let (header, body) = crate::frontmatter::split_frontmatter(text)?;
    let named = header.lines().any(|line| {
        crate::frontmatter::parse_header_line(line).is_some_and(|(key, _)| key == "name")
    });
    if named {
        return None;
    }
    let name = crate::frontmatter::render_string_scalar(slug);
    Some(format!("---\nname: {name}\n{header}\n---\n{body}"))
}

/// Give every `skills/<slug>/SKILL.md` that has frontmatter but no `name:` the name `<slug>`, in
/// one commit (`chore(memory): repair skill names`). A skill the repair would leave invalid is
/// left alone. `dry_run` reports without writing.
pub fn repair_skill_names(store: &MemoryStore, dry_run: bool) -> Result<SkillRepair, String> {
    let mut report = SkillRepair::default();
    let mut rewrites: Vec<(String, String)> = Vec::new();
    // Before the read: a write between the two would be lost.
    let _guard = if dry_run {
        None
    } else {
        Some(store.writer_lock("memory-repair-skill-names")?)
    };
    for (path, text) in store.working_files() {
        let Some(slug) = path
            .strip_prefix("skills/")
            .and_then(|rest| rest.strip_suffix("/SKILL.md"))
        else {
            continue;
        };
        report.scanned += 1;
        if let Some(fixed) = with_name(slug, &text)
            && crate::engine_tools::content_violation(&path, &fixed).is_none()
        {
            rewrites.push((path.clone(), fixed));
        }
    }
    report.repaired = rewrites.iter().map(|(path, _)| path.clone()).collect();
    if dry_run || rewrites.is_empty() {
        return Ok(report);
    }
    for (path, text) in &rewrites {
        std::fs::write(store.paths.repo.join(path), text)
            .map_err(|error| format!("{path}: {error}"))?;
    }
    report.sha = store.commit_paths(&report.repaired, SKILL_REPAIR_SUBJECT)?;
    Ok(report)
}

/// The repairs of `--fix`: remove stale locks of dead processes, remove leftover reflection
/// worktrees and branches nobody owns, and name unnamed skills (pushing the repair commit like any
/// engine commit). One `[fix]` line per action; `dry_run` only says what would be done.
pub fn apply_fixes(store: &MemoryStore, config: &EngineConfig, dry_run: bool) -> Vec<String> {
    let mut lines = Vec::new();
    for lock in stale_locks(store) {
        let name = lock.name();
        let pid = lock.record.pid;
        if dry_run {
            lines.push(format!(
                "[fix] would remove the stale lock {name} (pid {pid})"
            ));
            continue;
        }
        lines.push(match release(&lock.path, &lock.record.nonce) {
            Ok(true) => format!("[fix] removed the stale lock {name} (pid {pid})"),
            Ok(false) => format!("[fix] kept the lock {name}: it changed hands"),
            Err(error) => format!("[fix] could not remove the lock {name}: {error}"),
        });
    }
    match crate::reflection_lane::orphan_runs(store) {
        Ok(orphans) if dry_run => lines.extend(
            orphans
                .iter()
                .map(|run| format!("[fix] would remove the leftover worktree and branch of {run}")),
        ),
        Ok(orphans) if orphans.is_empty() => {}
        Ok(_) => match crate::reflection_lane::remove_orphan_runs(store) {
            Ok(removed) => lines.extend(
                removed
                    .iter()
                    .map(|run| format!("[fix] removed the leftover worktree and branch of {run}")),
            ),
            Err(error) => lines.push(format!(
                "[fix] could not remove leftover worktrees: {error}"
            )),
        },
        Err(error) => lines.push(format!("[fix] left the worktrees alone: {error}")),
    }
    match repair_skill_names(store, dry_run) {
        Ok(repair) => {
            let verb = if dry_run { "would add" } else { "added" };
            lines.extend(
                repair
                    .repaired
                    .iter()
                    .map(|path| format!("[fix] {verb} a name to {path}")),
            );
            if repair.sha.is_some() {
                store.push_in_background(config);
            }
        }
        Err(error) => lines.push(format!("[fix] skill names were not repaired: {error}")),
    }
    if lines.is_empty() {
        lines.push("[fix] nothing needed fixing".to_owned());
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(dir: &Path) -> MemoryStore {
        let store = MemoryStore::new(dir, "proj-12345678");
        store.open().expect("open");
        store
    }

    fn report(store: &MemoryStore) -> Report {
        run_checks(
            store,
            &EngineConfig::default(),
            jiff::Timestamp::now().as_millisecond(),
        )
    }

    fn check<'a>(report: &'a Report, name: &str) -> &'a Check {
        report
            .checks
            .iter()
            .find(|check| check.name == name)
            .unwrap_or_else(|| panic!("no check named {name} in {:?}", report.checks))
    }

    fn commits(store: &MemoryStore) -> usize {
        store
            .git_ok(&store.paths.repo, &["rev-list", "--count", "HEAD"])
            .expect("count")
            .trim()
            .parse()
            .expect("number")
    }

    #[test]
    fn a_missing_git_directory_reports_only_the_repository_failure() {
        let dir = tempfile::tempdir().expect("dir");
        let store = MemoryStore::new(dir.path(), "proj-12345678");
        let report = report(&store);
        assert_eq!(report.checks.len(), 1);
        assert_eq!(report.checks[0].name, "repository");
        assert_eq!(report.level(), Level::Fail);
        assert!(report.checks[0].detail.contains("/memfs init"));
    }

    #[test]
    fn a_fresh_store_has_no_failure() {
        let dir = tempfile::tempdir().expect("dir");
        let report = report(&store(dir.path()));
        assert_eq!(report.checks[0].name, "repository");
        assert_ne!(report.level(), Level::Fail, "{}", report.render());
        assert_eq!(check(&report, "persona").level, Level::Ok);
        assert_eq!(check(&report, "frontmatter").level, Level::Ok);
    }

    #[test]
    fn a_file_without_a_description_fails_the_frontmatter_check() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        std::fs::create_dir_all(store.paths.repo.join("notes")).expect("notes");
        std::fs::write(store.paths.repo.join("notes/bad.md"), "no frontmatter\n").expect("write");
        let report = report(&store);
        let frontmatter = check(&report, "frontmatter");
        assert_eq!(frontmatter.level, Level::Fail);
        assert!(
            frontmatter.detail.contains("notes/bad.md"),
            "{frontmatter:?}"
        );
        assert_eq!(report.level(), Level::Fail);
    }

    #[test]
    fn a_hook_that_points_at_a_missing_binary_warns_and_names_the_repair() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let hooks = store.paths.repo.join(".git/hooks");
        std::fs::create_dir_all(&hooks).expect("hooks");
        std::fs::write(
            hooks.join("pre-commit"),
            "#!/bin/sh\nif [ -x /opt/gone/versions/1/mhc ]; then /opt/gone/versions/1/mhc --memory-hook pre-commit || exit 1; fi\n",
        )
        .expect("hook");
        let report = report(&store);
        let hooks = check(&report, "hooks");
        assert_eq!(hooks.level, Level::Warn);
        assert!(hooks.detail.contains("/memfs repair"), "{hooks:?}");
    }

    #[test]
    fn the_options_accept_the_documented_grammar_only() {
        assert_eq!(parse_options(""), Ok(Options::default()));
        assert_eq!(
            parse_options("--json --fix --dry-run"),
            Ok(Options {
                json: true,
                fix: true,
                dry_run: true
            })
        );
        let error = parse_options("--dry-run").expect_err("dry-run needs fix");
        assert!(error.contains(USAGE), "{error}");
        assert!(parse_options("--fix extra").is_err());
        assert!(parse_options("--verbose").is_err());
    }

    #[test]
    fn the_json_report_has_the_three_documented_keys() {
        let dir = tempfile::tempdir().expect("dir");
        let report = report(&store(dir.path()));
        let parsed: Value =
            serde_json::from_str(&serde_json::to_string_pretty(&report.to_json()).expect("json"))
                .expect("parseable");
        assert_eq!(parsed["identity"], "proj-12345678");
        assert_eq!(parsed["level"], report.level().as_str());
        let checks = parsed["checks"].as_array().expect("checks");
        assert_eq!(checks.len(), report.checks.len());
        for key in ["name", "level", "detail"] {
            assert!(checks[0].get(key).is_some(), "{key}");
        }
    }

    #[test]
    fn the_text_report_names_every_check_and_closes_by_its_worst_level() {
        let report = Report {
            identity: "proj-1".to_owned(),
            checks: vec![
                Check::new("repository", Level::Ok, "fine"),
                Check::new("locks", Level::Warn, "one stale lock"),
            ],
        };
        let text = report.render();
        assert!(text.starts_with("Memory doctor: proj-1\n"));
        assert!(text.contains("[ok] repository: fine"));
        assert!(text.contains("[warn] locks: one stale lock"));
        assert!(
            text.ends_with("the warnings above are worth a look."),
            "{text}"
        );
        assert_eq!(
            report.summary_line(),
            "memory: warn (1 warnings, 0 failures) — /memory doctor for details"
        );
    }

    #[cfg(unix)]
    fn dead_pid() -> u32 {
        let mut child = std::process::Command::new("true")
            .spawn()
            .expect("spawn true");
        let pid = child.id();
        child.wait().expect("wait");
        pid
    }

    #[cfg(unix)]
    #[test]
    fn a_lock_of_a_dead_process_is_reported_kept_by_a_dry_run_and_removed_by_a_fix() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let lock = crate::locks::memory_writer_lock_path(&store.paths.locks);
        let record = LockRecord {
            pid: dead_pid(),
            process_start: "unavailable".to_owned(),
            hostname: crate::host_identity::hostname(),
            nonce: "nonce-1".to_owned(),
            created_at: crate::engine::now_iso(),
            purpose: "test".to_owned(),
            run_id: None,
            git_activity_lock: None,
            holder_lock: None,
        };
        std::fs::write(
            &lock,
            format!("{}\n", serde_json::to_string(&record).expect("record")),
        )
        .expect("lock file");
        let found = report(&store);
        assert_eq!(check(&found, "locks").level, Level::Warn);

        let planned = apply_fixes(&store, &EngineConfig::default(), true);
        assert!(lock.exists(), "a dry run changes nothing");
        assert!(
            planned
                .iter()
                .any(|line| line.starts_with("[fix] would remove")),
            "{planned:?}"
        );

        let done = apply_fixes(&store, &EngineConfig::default(), false);
        assert!(!lock.exists());
        assert!(
            done.iter().any(|line| line.starts_with("[fix] removed")),
            "{done:?}"
        );
        assert_eq!(check(&report(&store), "locks").level, Level::Ok);
    }

    #[test]
    fn a_lock_held_by_this_live_process_is_not_stale() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let held = store.writer_lock("test").expect("lock");
        assert!(stale_locks(&store).is_empty());
        assert_eq!(live_lock_holders(&store).len(), 1);
        drop(held);
        assert!(
            live_lock_holders(&store).is_empty(),
            "the files a released lock leaves are no locks"
        );
    }

    #[test]
    fn a_lock_from_another_host_is_stale_only_when_its_holder_is_proven_gone() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let lock = crate::locks::memory_writer_lock_path(&store.paths.locks);
        let mut record = LockRecord {
            pid: 1,
            process_start: "proc-start:1".to_owned(),
            hostname: "container-1".to_owned(),
            nonce: "nonce-1".to_owned(),
            created_at: crate::engine::now_iso(),
            purpose: "test".to_owned(),
            run_id: None,
            git_activity_lock: None,
            holder_lock: None,
        };
        let write = |record: &LockRecord| {
            std::fs::write(&lock, serde_json::to_string(record).expect("record"))
                .expect("lock file");
        };
        write(&record);
        assert!(stale_locks(&store).is_empty());
        assert_eq!(live_lock_holders(&store).len(), 1);

        record.holder_lock = Some(true);
        write(&record);
        assert!(live_lock_holders(&store).is_empty());
        let done = apply_fixes(&store, &EngineConfig::default(), false);
        assert!(!lock.exists(), "{done:?}");
    }

    #[test]
    fn a_skill_without_a_name_gets_its_slug_once() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let path = "skills/demo/SKILL.md";
        std::fs::create_dir_all(store.paths.repo.join("skills/demo")).expect("skill dir");
        std::fs::write(
            store.paths.repo.join(path),
            "---\ndescription: A demo skill\n---\nDo the demo.\n",
        )
        .expect("skill");
        store
            .commit_paths(&[path.to_owned()], "add the demo skill")
            .expect("commit");
        let before = commits(&store);

        let planned = repair_skill_names(&store, true).expect("dry run");
        assert_eq!(planned.repaired, [path]);
        assert_eq!(commits(&store), before, "a dry run commits nothing");

        let repaired = repair_skill_names(&store, false).expect("repair");
        assert_eq!(repaired.repaired, [path]);
        assert!(repaired.sha.is_some(), "a real repair reports its commit");
        let text = std::fs::read_to_string(store.paths.repo.join(path)).expect("skill");
        assert!(text.starts_with("---\nname: demo\n"), "{text}");
        assert_eq!(commits(&store), before + 1);

        let again = repair_skill_names(&store, false).expect("second repair");
        assert!(again.repaired.is_empty());
        assert!(again.scanned >= 2, "the seeded skill is scanned too");
        assert_eq!(commits(&store), before + 1, "nothing left to commit");
    }

    #[test]
    fn a_run_branch_head_does_not_contain_warns_with_the_merge_command() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        assert_eq!(check(&report(&store), "run-branches").level, Level::Ok);
        let branch = crate::reflection_lane::run_branch("run-7");
        store
            .git_ok(&store.paths.repo, &["checkout", "-q", "-b", &branch])
            .expect("branch");
        std::fs::write(
            store.paths.repo.join("notes-run.md"),
            "---\ndescription: kept for a merge\n---\nbody\n",
        )
        .expect("note");
        store
            .commit_paths(&["notes-run.md".to_owned()], "work on the run branch")
            .expect("commit");
        store
            .git_ok(&store.paths.repo, &["checkout", "-q", "-"])
            .expect("back");
        let found = report(&store);
        let waiting = check(&found, "run-branches");
        assert_eq!(waiting.level, Level::Warn);
        assert!(waiting.detail.contains(&branch), "{waiting:?}");
        assert!(waiting.detail.contains("git merge"), "{waiting:?}");
    }

    #[test]
    fn a_fix_on_a_healthy_store_has_nothing_to_do() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        assert_eq!(
            apply_fixes(&store, &EngineConfig::default(), false),
            ["[fix] nothing needed fixing".to_owned()]
        );
    }
}
