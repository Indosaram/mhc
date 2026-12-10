//! Store commands (`docs/cleanroom/specs/memory-surface.md` §3.1, §3.2, §3.4-§3.6): `/remember`,
//! `/init`, `/recompile`, `/memfs` and `/memory-repository`.
use std::path::{Path, PathBuf};

use super::{CommandHost, CommandScope, Reply, copy_tree, denied, parse_args, short_sha};
use crate::engine::{MemoryStore, SEED_COMMIT_SUBJECT};
use crate::mirror;

pub const REMEMBER_GRAMMAR: &str = "/remember <text>";
pub const MEMFS_HINT: &str = "<status|init|sync|repair|reset|backup|restore|diff|tokens>";
pub const MEMFS_SUBCOMMANDS: [&str; 9] = [
    "status", "init", "sync", "repair", "reset", "backup", "restore", "diff", "tokens",
];
pub const REPOSITORY_HINT: &str = "<set|unset|status|push> [url]";
/// The prefix of a `/memfs backup` directory next to `repo/`.
pub const BACKUP_PREFIX: &str = "memory-backup-";
/// Subject of the commit `/memfs repair` makes.
pub const SKILL_REPAIR_SUBJECT: &str = "chore(memory): repair skill names";

/// The user message `/remember` sends: an instruction header, a blank line, the text verbatim.
pub fn remember_message(text: &str) -> String {
    format!(
        "Please save the note below to persistent memory; the person wants it kept for later \
sessions. Make the change with the `memory_apply_patch` tool and, when done, reply with the path \
of the memory file that holds it now.\n\n{text}"
    )
}

/// `/remember <text>` (§3.1).
pub async fn remember(scope: &CommandScope, host: &dyn CommandHost, raw: &str) -> Reply {
    let text = raw.trim();
    if text.is_empty() {
        return Reply::usage(REMEMBER_GRAMMAR, "Nothing to remember.");
    }
    if host.write_denied() {
        return denied("/remember");
    }
    host.wait_for_idle().await;
    match host.send_user_message(remember_message(text)) {
        Ok(()) => Reply::info(format!(
            "Asked the agent to save that to memory ({}).",
            scope.store.identity
        )),
        Err(error) => Reply::error(format!("Could not start the memory turn: {error}")),
    }
}

/// Whether the store still holds only its seed: one seed commit and untouched persona/human files.
pub fn is_uninitialized(store: &MemoryStore) -> bool {
    let single = store
        .git(&["rev-list", "--count", "HEAD"])
        .ok()
        .filter(|output| output.success)
        .is_some_and(|output| output.text().trim() == "1");
    let seed_subject = store
        .git(&["log", "-1", "--format=%s"])
        .ok()
        .filter(|output| output.success)
        .is_some_and(|output| output.text().trim() == SEED_COMMIT_SUBJECT);
    if !single || !seed_subject {
        return false;
    }
    crate::seeds::default_seed_files()
        .into_iter()
        .filter(|seed| {
            seed.relative_path == "system/persona.md" || seed.relative_path == "system/human.md"
        })
        .all(|seed| {
            std::fs::read_to_string(store.paths.repo.join(&seed.relative_path))
                .is_ok_and(|text| text == seed.content)
        })
}

/// The user message `/init` sends.
pub fn init_message(repo: &Path) -> String {
    format!(
        "Set up persistent memory. The memory repository at {} has nothing in it yet except the \
content it was created with. From what you can learn about this person and this project right \
now, fill in `system/persona.md` and `system/human.md`. Every memory file keeps frontmatter with a \
one-line `description`, and the text already in those files stays; add to it rather than \
replacing it.",
        repo.display()
    )
}

/// `/init` (§3.2).
pub async fn init(scope: &CommandScope, host: &dyn CommandHost) -> Reply {
    let store = &scope.store;
    if !is_uninitialized(store) {
        let head = store
            .head()
            .map_or_else(|| "no commits".to_owned(), |sha| short_sha(&sha));
        return Reply::error(format!(
            "Memory for {} is already set up (HEAD {head}). Use /memory to see it and /memory doctor to check it.",
            store.identity
        ));
    }
    if host.write_denied() {
        return denied("/init");
    }
    host.wait_for_idle().await;
    match host.send_user_message(init_message(&store.paths.repo)) {
        Ok(()) => Reply::info(format!(
            "Sent a turn to set up memory in {}.",
            store.paths.repo.display()
        )),
        Err(error) => Reply::error(format!("Could not start the setup turn: {error}")),
    }
}

/// `/recompile` (§3.4); the caller has already reset the session's projection notices.
pub fn recompile(scope: &CommandScope) -> Reply {
    let store = &scope.store;
    let Some(head) = store.head() else {
        return Reply::error("The memory repository has no commit yet; run /init.");
    };
    let dirty = match store.status_in(&store.paths.repo, &[]) {
        Ok(entries) => entries,
        Err(error) => return Reply::error(format!("git status failed: {error}")),
    };
    let mut text = format!(
        "The next turn re-reads memory from the committed HEAD {}.",
        short_sha(&head)
    );
    if dirty.is_empty() {
        return Reply::info(text);
    }
    text.push_str(
        "\nThese uncommitted edits are not part of it until they are committed (memory_apply_patch, or git commit in the repository):",
    );
    for entry in dirty {
        text.push_str(&format!("\n  {}", entry.path));
    }
    Reply::warning(text)
}

fn repository_missing(store: &MemoryStore) -> bool {
    !store.paths.repo.join(".git").exists()
}

fn not_initialized(store: &MemoryStore) -> Reply {
    Reply::error(format!(
        "No memory repository at {}; run /memfs init.",
        store.paths.repo.display()
    ))
}

/// `/memfs <sub>` (§3.5).
pub async fn memfs(scope: &CommandScope, host: &dyn CommandHost, raw: &str) -> Reply {
    let grammar = format!("/memfs {MEMFS_HINT}");
    let args = match parse_args(raw, &["force"], &[]) {
        Ok(args) => args,
        Err(error) => return Reply::usage(&grammar, &error),
    };
    let Some(sub) = args.positionals.first().map(String::as_str) else {
        return Reply::usage(&grammar, "Missing subcommand.");
    };
    if !MEMFS_SUBCOMMANDS.contains(&sub) {
        return Reply::usage(
            &grammar,
            &format!(
                "Unknown subcommand '{sub}'. Subcommands: {}.",
                MEMFS_SUBCOMMANDS.join(", ")
            ),
        );
    }
    let extra = args.positionals.len() > if sub == "restore" { 2 } else { 1 };
    if extra || (args.has("force") && sub != "reset") {
        return Reply::usage(&grammar, &format!("Unexpected arguments for {sub}."));
    }
    let mutating = matches!(sub, "init" | "sync" | "repair" | "reset" | "restore");
    if mutating && host.write_denied() {
        return denied(&format!("/memfs {sub}"));
    }
    let store = &scope.store;
    match sub {
        "status" => memfs_status(store),
        "init" => memfs_init(store),
        "backup" => match backup(store) {
            Ok(path) => Reply::info(format!("Backed up memory to {}.", path.display())),
            Err(error) => Reply::error(format!("Backup failed: {error}")),
        },
        "restore" => restore(store, host, args.positionals.get(1).map(String::as_str)).await,
        "reset" => reset(store, host, args.has("force")).await,
        _ if repository_missing(store) => not_initialized(store),
        "sync" => match mirror::url(store) {
            None => Reply::error(
                "No memory repository mirror is configured; set one with /memory-repository set <url>.",
            ),
            Some(url) => push_reply(store, &url, "Pushed"),
        },
        "repair" => repair(scope),
        "diff" => diff(store),
        _ => tokens(store),
    }
}

fn memfs_status(store: &MemoryStore) -> Reply {
    let mut lines = vec![
        format!("Identity: {}", store.identity),
        format!("Repository: {}", store.paths.repo.display()),
    ];
    if repository_missing(store) {
        lines.push("Not initialized; run /memfs init.".to_owned());
        return Reply::warning(lines.join("\n"));
    }
    lines.push(format!(
        "HEAD: {}",
        store
            .head()
            .map_or_else(|| "no commits".to_owned(), |sha| short_sha(&sha))
    ));
    let porcelain = store
        .git_ok(
            &store.paths.repo,
            &["status", "--porcelain=v1", "--untracked-files=all"],
        )
        .unwrap_or_default();
    let dirty: Vec<&str> = porcelain.lines().filter(|line| !line.is_empty()).collect();
    if dirty.is_empty() {
        lines.push("Working tree: clean".to_owned());
    } else {
        lines.push(format!("Working tree: {} uncommitted entries", dirty.len()));
        lines.extend(dirty.iter().map(|line| format!("  {line}")));
        lines.push("See /memfs diff for the changes.".to_owned());
    }
    lines.push(match mirror::url(store) {
        Some(url) => format!(
            "Mirror: {} ({} commits not pushed)",
            mirror::redact(&url),
            mirror::ahead(store)
        ),
        None => "Mirror: not configured".to_owned(),
    });
    let text = lines.join("\n");
    if dirty.is_empty() {
        Reply::info(text)
    } else {
        Reply::warning(text)
    }
}

fn memfs_init(store: &MemoryStore) -> Reply {
    if !repository_missing(store) {
        let head = store
            .head()
            .map_or_else(|| "no commits".to_owned(), |sha| short_sha(&sha));
        return Reply::info(format!(
            "Memory repository {} is already initialized (HEAD {head}).",
            store.paths.repo.display()
        ));
    }
    match store.open() {
        Ok(_) => Reply::info(format!(
            "Initialized memory repository {} (HEAD {}).",
            store.paths.repo.display(),
            store
                .head()
                .map_or_else(|| "no commits".to_owned(), |sha| short_sha(&sha))
        )),
        Err(error) => Reply::error(format!("Could not initialize memory: {error}")),
    }
}

/// Every `memory-backup-*` directory next to `repo/`, sorted.
pub fn backups(store: &MemoryStore) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(&store.paths.root)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| entry.path().is_dir())
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with(BACKUP_PREFIX))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// Copy `repo/` to a new `memory-backup-<stamp>[-n]` directory; never overwrites.
pub fn backup_at(store: &MemoryStore, stamp: &str) -> Result<PathBuf, String> {
    if !store.paths.repo.is_dir() {
        return Err(format!("{} does not exist", store.paths.repo.display()));
    }
    let base = format!("{BACKUP_PREFIX}{stamp}");
    let mut suffix = 1usize;
    loop {
        let name = if suffix == 1 {
            base.clone()
        } else {
            format!("{base}-{suffix}")
        };
        let target = store.paths.root.join(name);
        match std::fs::create_dir(&target) {
            Ok(()) => {
                copy_tree(&store.paths.repo, &target)?;
                return Ok(target);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => suffix += 1,
            Err(error) => return Err(format!("{}: {error}", target.display())),
        }
    }
}

/// [`backup_at`] with the current UTC time.
pub fn backup(store: &MemoryStore) -> Result<PathBuf, String> {
    backup_at(
        store,
        &chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string(),
    )
}

async fn restore(store: &MemoryStore, host: &dyn CommandHost, name: Option<&str>) -> Reply {
    let available = backups(store);
    if available.is_empty() {
        return Reply::error(format!(
            "No memory backups in {}.",
            store.paths.root.display()
        ));
    }
    let listing = available.join(", ");
    let chosen = match name {
        Some(name) => name.to_owned(),
        None if host.has_ui() => {
            match host
                .select("Restore which memory backup?", &available)
                .await
            {
                Some(name) => name,
                None => return Reply::info("Restore cancelled; nothing changed."),
            }
        }
        None => {
            return Reply::error(format!(
                "Name the backup to restore: /memfs restore <name>. Available: {listing}."
            ));
        }
    };
    if !available.contains(&chosen) {
        return Reply::error(format!("No backup named '{chosen}'. Available: {listing}."));
    }
    let _guard = match store.writer_lock("memory-restore") {
        Ok(guard) => guard,
        Err(error) => return Reply::error(format!("Restore failed: {error}")),
    };
    let safety = if store.paths.repo.is_dir() {
        match backup(store) {
            Ok(path) => Some(path),
            Err(error) => return Reply::error(format!("Safety backup failed: {error}")),
        }
    } else {
        None
    };
    let replaced = remove_repo(store)
        .and_then(|()| copy_tree(&store.paths.root.join(&chosen), &store.paths.repo));
    match (replaced, safety) {
        (Ok(()), Some(safety)) => Reply::info(format!(
            "Restored memory from {chosen}. The previous repository was saved to {}.",
            safety.display()
        )),
        (Ok(()), None) => Reply::info(format!("Restored memory from {chosen}.")),
        (Err(error), Some(safety)) => Reply::error(format!(
            "Restore failed: {error}. The previous repository is in {}.",
            safety.display()
        )),
        (Err(error), None) => Reply::error(format!("Restore failed: {error}")),
    }
}

fn remove_repo(store: &MemoryStore) -> Result<(), String> {
    match std::fs::remove_dir_all(&store.paths.repo) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("{}: {error}", store.paths.repo.display())),
    }
}

async fn reset(store: &MemoryStore, host: &dyn CommandHost, force: bool) -> Reply {
    if host.has_ui() {
        let confirmed = host
            .confirm(
                "Reset memory?",
                "The repository is backed up first, then replaced by a fresh store.",
            )
            .await;
        if !confirmed {
            return Reply::info("Reset cancelled; nothing changed.");
        }
    } else if !force {
        return Reply::error(
            "Resetting memory needs confirmation; without a UI pass --force: /memfs reset --force.",
        );
    }
    let saved = if store.paths.repo.is_dir() {
        match backup(store) {
            Ok(path) => Some(path),
            Err(error) => return Reply::error(format!("Backup failed, nothing reset: {error}")),
        }
    } else {
        None
    };
    let removed = match store.writer_lock("memory-reset") {
        Ok(_guard) => remove_repo(store),
        Err(error) => Err(error),
    };
    if let Err(error) = removed.and_then(|()| store.open().map(drop)) {
        return Reply::error(format!("Reset failed: {error}"));
    }
    let head = store
        .head()
        .map_or_else(|| "no commits".to_owned(), |sha| short_sha(&sha));
    Reply::info(match saved {
        Some(path) => format!(
            "Memory reset (HEAD {head}). The old repository was backed up to {}.",
            path.display()
        ),
        None => format!("Memory reset (HEAD {head})."),
    })
}

fn push_reply(store: &MemoryStore, url: &str, verb: &str) -> Reply {
    match mirror::push(store) {
        Ok(outcome) if outcome.ok => {
            Reply::info(format!("{verb} main to {}.", mirror::redact(url)))
        }
        Ok(outcome) => Reply::warning(format!(
            "Push to {} failed: {}\nLocal commits are safe; later memory commits try again.",
            mirror::redact(url),
            mirror::redact(outcome.detail.lines().next_back().unwrap_or("push failed"))
        )),
        Err(error) => Reply::error(error),
    }
}

/// What the skill frontmatter repair found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SkillRepair {
    pub scanned: usize,
    /// Repository paths that lack (or, after a real run, lacked) `name:`.
    pub repaired: Vec<String>,
    pub sha: Option<String>,
}

fn has_name_key(header: &str) -> bool {
    header
        .lines()
        .any(|line| line.trim_start().starts_with("name:"))
}

/// Give every `skills/<slug>/SKILL.md` without `name:` a `name: <slug>` line, in one commit.
pub fn repair_skill_names(store: &MemoryStore, dry_run: bool) -> Result<SkillRepair, String> {
    let mut report = SkillRepair::default();
    let skills = store.paths.repo.join("skills");
    let Ok(entries) = std::fs::read_dir(&skills) else {
        return Ok(report);
    };
    let mut fixes: Vec<(String, String)> = Vec::new();
    let mut slugs: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    slugs.sort();
    for slug in slugs {
        let path = format!("skills/{slug}/SKILL.md");
        let Ok(text) = std::fs::read_to_string(store.paths.repo.join(&path)) else {
            continue;
        };
        report.scanned += 1;
        let fixed = match crate::frontmatter::split_frontmatter(&text) {
            Some((header, _)) if has_name_key(&header) => continue,
            Some(_) => {
                let rest = text
                    .strip_prefix("---\r\n")
                    .or_else(|| text.strip_prefix("---\n"))
                    .unwrap_or(&text);
                format!("---\nname: {slug}\n{rest}")
            }
            None => format!("---\nname: {slug}\n---\n{text}"),
        };
        fixes.push((path, fixed));
    }
    report.repaired = fixes.iter().map(|(path, _)| path.clone()).collect();
    if dry_run || fixes.is_empty() {
        return Ok(report);
    }
    let _guard = store.writer_lock("memory-skill-repair")?;
    for (path, text) in &fixes {
        crate::engine::write_atomic(&store.paths.repo.join(path), text.as_bytes())?;
    }
    report.sha = store.commit_paths(&report.repaired, SKILL_REPAIR_SUBJECT)?;
    Ok(report)
}

/// The git-hook refresh of `/memfs repair` (§13.3).
///
/// Call site only: the hook writer belongs to the git-hooks module (lane l11). When it lands, this
/// returns `Some` with the number of hooks it wrote and the report line below appears.
fn refresh_git_hooks(_store: &MemoryStore) -> Option<Result<usize, String>> {
    None
}

fn repair(scope: &CommandScope) -> Reply {
    let store = &scope.store;
    let mut lines = Vec::new();
    match refresh_git_hooks(store) {
        Some(Ok(count)) => lines.push(format!("Git hooks written: {count}")),
        Some(Err(error)) => lines.push(format!("Git hooks not written: {error}")),
        None => {}
    }
    match repair_skill_names(store, false) {
        Ok(report) => {
            lines.push(format!("Skill files scanned: {}", report.scanned));
            lines.push(format!("Skill files repaired: {}", report.repaired.len()));
            if let Some(sha) = &report.sha {
                lines.push(format!("Committed {}.", short_sha(sha)));
                store.push_in_background(&scope.config);
            }
            Reply::info(lines.join("\n"))
        }
        Err(error) => Reply::error(format!("Skill repair failed: {error}")),
    }
}

fn diff(store: &MemoryStore) -> Reply {
    match store.git(&["diff"]) {
        Ok(output) if output.success => {
            let text = output.text();
            if text.trim().is_empty() {
                Reply::info("No uncommitted changes in tracked memory files.")
            } else {
                Reply::warning(format!("Uncommitted changes:\n{}", text.trim_end()))
            }
        }
        Ok(output) => Reply::error(format!(
            "git diff failed: {}",
            if output.stderr.trim().is_empty() {
                output
                    .code
                    .map_or_else(|| "killed".to_owned(), |code| format!("exit {code}"))
            } else {
                output.stderr.trim().to_owned()
            }
        )),
        Err(error) => Reply::error(format!("git diff failed: {error}")),
    }
}

fn tokens(store: &MemoryStore) -> Reply {
    let files = match store.committed_files() {
        Ok(files) => files,
        Err(error) => return Reply::error(format!("Could not read HEAD: {error}")),
    };
    let mut rows: Vec<(String, u64)> = files
        .into_iter()
        .filter(|file| file.path.starts_with("system/") && file.path.ends_with(".md"))
        .map(|file| (file.path, file.bytes))
        .collect();
    rows.sort();
    let total: u64 = rows.iter().map(|(_, bytes)| bytes).sum();
    let mut table = vec![("total".to_owned(), total)];
    table.extend(rows);
    let path_width = table.iter().map(|(path, _)| path.len()).max().unwrap_or(5);
    let bytes_width = table
        .iter()
        .map(|(_, bytes)| bytes.to_string().len())
        .max()
        .unwrap_or(1)
        .max(5);
    let mut lines = vec![format!(
        "{:<path_width$}  {:>bytes_width$}  {:>8}",
        "path", "bytes", "~tokens"
    )];
    for (path, bytes) in table {
        lines.push(format!(
            "{path:<path_width$}  {bytes:>bytes_width$}  {:>8}",
            bytes / 4
        ));
    }
    Reply::info(lines.join("\n"))
}

/// `/memory-repository <set|unset|status|push> [url]` (§3.6).
pub fn memory_repository(scope: &CommandScope, host: &dyn CommandHost, raw: &str) -> Reply {
    let grammar = format!("/memory-repository {REPOSITORY_HINT}");
    let args = match parse_args(raw, &[], &[]) {
        Ok(args) => args,
        Err(error) => return Reply::usage(&grammar, &error),
    };
    let words: Vec<&str> = args.positionals.iter().map(String::as_str).collect();
    let store = &scope.store;
    let mutating = matches!(words.first(), Some(&("set" | "unset" | "push")));
    if mutating && host.write_denied() {
        return denied(&format!("/memory-repository {}", words[0]));
    }
    if words.first().is_some() && repository_missing(store) {
        return not_initialized(store);
    }
    match words.as_slice() {
        ["set", url] if !url.trim().is_empty() => {
            if let Err(error) = mirror::set_url(store, url.trim()) {
                return Reply::error(format!("Could not store the mirror URL: {error}"));
            }
            push_reply(store, url.trim(), "Mirror set; pushed")
        }
        ["set", ..] => Reply::usage(&grammar, "set needs one non-empty URL."),
        ["unset"] => match mirror::unset_url(store) {
            Ok(true) => Reply::info("Mirror removed; memory commits stay local."),
            Ok(false) => Reply::info("No mirror was configured; memory commits stay local."),
            Err(error) => Reply::error(format!("Could not remove the mirror: {error}")),
        },
        ["status"] => match mirror::url(store) {
            None => Reply::info(
                "No memory repository mirror is configured; add one with /memory-repository set <url>.",
            ),
            Some(url) => {
                let lines = mirror::log_lines(store);
                let tail = &lines[lines.len().saturating_sub(10)..];
                let mut text = format!(
                    "Mirror: {}\nCommits not pushed: {}",
                    mirror::redact(&url),
                    mirror::ahead(store)
                );
                if !tail.is_empty() {
                    text.push_str("\nRecent push log:");
                    for line in tail {
                        text.push_str(&format!("\n  {line}"));
                    }
                }
                Reply::info(text)
            }
        },
        ["push"] => match mirror::url(store) {
            Some(url) => push_reply(store, &url, "Pushed"),
            None => Reply::error(
                "No memory repository mirror is configured; set one with /memory-repository set <url>.",
            ),
        },
        [] => Reply::usage(&grammar, "Missing subcommand."),
        _ => Reply::usage(
            &grammar,
            &format!("Unknown arguments '{}'.", words.join(" ")),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::{FakeHost, block, scope};
    use super::*;
    use serde_json::json;

    #[test]
    fn remember_without_text_sends_nothing() {
        let dir = tempfile::tempdir().expect("dir");
        let scope = scope(dir.path(), json!({}));
        let host = FakeHost::default();
        let reply = block(remember(&scope, &host, "   "));
        assert_eq!(reply.level, super::super::Level::Error);
        assert!(host.sent().is_empty());
    }

    #[test]
    fn remember_sends_one_turn_ending_with_the_text() {
        let dir = tempfile::tempdir().expect("dir");
        let scope = scope(dir.path(), json!({}));
        let host = FakeHost::default();
        let reply = block(remember(&scope, &host, "I use fish shell"));
        assert_eq!(reply.level, super::super::Level::Info);
        let sent = host.sent();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].rsplit("\n\n").next(), Some("I use fish shell"));
        assert!(sent[0].contains("memory_apply_patch"));
    }

    #[test]
    fn init_on_a_fresh_store_sends_the_repo_path() {
        let dir = tempfile::tempdir().expect("dir");
        let scope = scope(dir.path(), json!({}));
        let host = FakeHost::default();
        block(init(&scope, &host));
        let sent = host.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains(&scope.store.paths.repo.display().to_string()));
    }

    #[test]
    fn init_after_a_second_commit_refuses() {
        let dir = tempfile::tempdir().expect("dir");
        let scope = scope(dir.path(), json!({}));
        std::fs::create_dir_all(scope.store.paths.repo.join("notes")).expect("notes");
        std::fs::write(
            scope.store.paths.repo.join("notes/release.md"),
            "---\ndescription: release\n---\nbody\n",
        )
        .expect("note");
        scope
            .store
            .commit_paths(&["notes/release.md".to_owned()], "notes")
            .expect("commit");
        let host = FakeHost::default();
        let reply = block(init(&scope, &host));
        assert_eq!(reply.level, super::super::Level::Error);
        assert!(reply.text.contains("proj-12345678"));
        assert!(host.sent().is_empty());
    }

    #[test]
    fn recompile_lists_dirty_paths() {
        let dir = tempfile::tempdir().expect("dir");
        let scope = scope(dir.path(), json!({}));
        std::fs::write(scope.store.paths.repo.join("system/human.md"), "edited\n").expect("edit");
        let reply = recompile(&scope);
        assert_eq!(reply.level, super::super::Level::Warning);
        assert!(reply.text.contains("system/human.md"));
    }

    #[test]
    fn unknown_memfs_subcommand_lists_all_nine() {
        let dir = tempfile::tempdir().expect("dir");
        let scope = scope(dir.path(), json!({}));
        let reply = block(memfs(&scope, &FakeHost::default(), "bogus"));
        assert_eq!(reply.level, super::super::Level::Error);
        for name in MEMFS_SUBCOMMANDS {
            assert!(reply.text.contains(name), "{name}");
        }
    }

    #[test]
    fn two_backups_in_one_second_do_not_collide() {
        let dir = tempfile::tempdir().expect("dir");
        let scope = scope(dir.path(), json!({}));
        let first = backup_at(&scope.store, "20261210-101010").expect("first");
        let second = backup_at(&scope.store, "20261210-101010").expect("second");
        assert!(first.ends_with("memory-backup-20261210-101010"));
        assert!(second.ends_with("memory-backup-20261210-101010-2"));
        assert!(second.join("system/persona.md").is_file());
    }

    #[test]
    fn restore_without_a_name_and_without_ui_lists_names() {
        let dir = tempfile::tempdir().expect("dir");
        let scope = scope(dir.path(), json!({}));
        backup_at(&scope.store, "20261210-101010").expect("backup");
        let reply = block(memfs(&scope, &FakeHost::default(), "restore"));
        assert_eq!(reply.level, super::super::Level::Error);
        assert!(reply.text.contains("memory-backup-20261210-101010"));
    }

    #[test]
    fn restore_replaces_content_and_keeps_a_safety_backup() {
        let dir = tempfile::tempdir().expect("dir");
        let scope = scope(dir.path(), json!({}));
        let persona = scope.store.paths.repo.join("system/persona.md");
        let original = std::fs::read_to_string(&persona).expect("persona");
        backup_at(&scope.store, "20261210-101010").expect("backup");
        std::fs::write(&persona, "changed after the backup\n").expect("edit");
        let reply = block(memfs(
            &scope,
            &FakeHost::default(),
            "restore memory-backup-20261210-101010",
        ));
        assert_eq!(reply.level, super::super::Level::Info, "{}", reply.text);
        assert_eq!(
            std::fs::read_to_string(&persona).expect("restored"),
            original
        );
        assert_eq!(backups(&scope.store).len(), 2, "a safety backup was taken");
    }

    #[test]
    fn reset_without_ui_or_force_changes_nothing() {
        let dir = tempfile::tempdir().expect("dir");
        let scope = scope(dir.path(), json!({}));
        let persona = scope.store.paths.repo.join("system/persona.md");
        std::fs::write(&persona, "keep me\n").expect("edit");
        let reply = block(memfs(&scope, &FakeHost::default(), "reset"));
        assert_eq!(reply.level, super::super::Level::Error);
        assert!(reply.text.contains("--force"));
        assert_eq!(
            std::fs::read_to_string(&persona).expect("persona"),
            "keep me\n"
        );
        assert!(backups(&scope.store).is_empty());
    }

    #[test]
    fn repair_names_a_skill_once() {
        let dir = tempfile::tempdir().expect("dir");
        let scope = scope(dir.path(), json!({}));
        let skill = scope.store.paths.repo.join("skills/release-notes/SKILL.md");
        std::fs::create_dir_all(skill.parent().expect("parent")).expect("mkdir");
        std::fs::write(
            &skill,
            "---\ndescription: how to write release notes\n---\nbody\n",
        )
        .expect("skill");
        let count = |store: &MemoryStore| {
            store
                .git_ok(&store.paths.repo, &["rev-list", "--count", "HEAD"])
                .expect("count")
                .trim()
                .to_owned()
        };
        let before = count(&scope.store);
        let reply = block(memfs(&scope, &FakeHost::default(), "repair"));
        assert_eq!(reply.level, super::super::Level::Info, "{}", reply.text);
        let text = std::fs::read_to_string(&skill).expect("skill");
        assert!(
            text.starts_with("---\nname: release-notes\ndescription:"),
            "{text}"
        );
        let after = count(&scope.store);
        assert_ne!(before, after);
        block(memfs(&scope, &FakeHost::default(), "repair"));
        assert_eq!(
            count(&scope.store),
            after,
            "a second repair commits nothing"
        );
    }

    #[test]
    fn tokens_total_is_the_sum_of_rows() {
        let dir = tempfile::tempdir().expect("dir");
        let scope = scope(dir.path(), json!({}));
        let reply = block(memfs(&scope, &FakeHost::default(), "tokens"));
        let numbers: Vec<(String, u64)> = reply
            .text
            .lines()
            .skip(1)
            .map(|line| {
                let mut words = line.split_whitespace();
                let path = words.next().expect("path").to_owned();
                let bytes = words.next().expect("bytes").parse().expect("number");
                (path, bytes)
            })
            .collect();
        assert_eq!(numbers[0].0, "total");
        let sum: u64 = numbers[1..].iter().map(|(_, bytes)| bytes).sum();
        assert!(numbers.len() > 1);
        assert_eq!(numbers[0].1, sum);
    }

    #[test]
    fn set_pushes_main_to_a_bare_mirror_and_unset_removes_the_key() {
        let dir = tempfile::tempdir().expect("dir");
        let scope = scope(&dir.path().join("memory"), json!({}));
        let bare = dir.path().join("mirror.git");
        let init = std::process::Command::new("git")
            .args(["init", "-q", "--bare"])
            .arg(&bare)
            .status()
            .expect("git init");
        assert!(init.success());
        let url = format!("file://{}", bare.display());
        let host = FakeHost::default();
        let reply = memory_repository(&scope, &host, &format!("set {url}"));
        assert_eq!(reply.level, super::super::Level::Info, "{}", reply.text);
        let mirrored = std::process::Command::new("git")
            .arg("--git-dir")
            .arg(&bare)
            .args(["rev-parse", "main"])
            .output()
            .expect("rev-parse");
        assert_eq!(
            String::from_utf8_lossy(&mirrored.stdout).trim(),
            scope.store.head().expect("head")
        );
        assert!(
            mirror::log_lines(&scope.store)
                .iter()
                .any(|line| line == "exit=0")
        );
        let reply = memory_repository(&scope, &host, "unset");
        assert_eq!(reply.level, super::super::Level::Info);
        assert_eq!(mirror::url(&scope.store), None);
    }

    #[test]
    fn push_without_a_mirror_is_an_error() {
        let dir = tempfile::tempdir().expect("dir");
        let scope = scope(dir.path(), json!({}));
        let reply = memory_repository(&scope, &FakeHost::default(), "push");
        assert_eq!(reply.level, super::super::Level::Error);
    }

    #[test]
    fn status_shows_only_the_redacted_url() {
        let dir = tempfile::tempdir().expect("dir");
        let scope = scope(dir.path(), json!({}));
        mirror::set_url(&scope.store, "https://u:p@host/x.git").expect("set");
        let reply = memory_repository(&scope, &FakeHost::default(), "status");
        assert!(
            reply.text.contains("https://***@host/x.git"),
            "{}",
            reply.text
        );
        assert!(!reply.text.contains("u:p@"));
    }
}
