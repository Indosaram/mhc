//! The memory block of the system prompt: committed memory projected each turn, plus the one-line
//! reminders about the repository's state.
//!
//! Behaviour spec: `docs/cleanroom/specs/memory-engine.md` §4. Section assembly and its budget are
//! [`crate::prompt::assemble`]; nested `system/` trees are [`crate::prompt_render`]; the sentinels
//! that keep the block from being duplicated are [`crate::prompt_render::mark_memory_block`].
use std::collections::BTreeMap;
use std::path::Path;

use crate::agreements::{Agreements, Block};
use crate::engine::{CommittedFile, EngineConfig, MemoryStore};
use crate::prompt::{Part, PromptBudget, assemble};
use crate::prompt_render::{
    CompiledSystemFile, mark_memory_block, render_system_tree, replace_memory_block,
};
use crate::records::{Fact, FactFile, Person};
use crate::reminders::{ConflictState, PushFailure, RemindersState, RepoStatusSnapshot};

/// Default `memory.projection.max_bytes`.
pub const DEFAULT_MAX_BYTES: u64 = 40_960;
/// Default `memory.compile_warn_tokens`.
pub const DEFAULT_WARN_TOKENS: u64 = 30_000;

/// One turn's projection.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Projected {
    /// The marked block, ready for [`place`].
    pub block: String,
    /// Paths left out of the prompt, with the reason.
    pub omitted: Vec<String>,
}

fn is_expired(block: &Block, now_ms: i64) -> bool {
    let at = block
        .expires
        .as_deref()
        .and_then(|raw| crate::expiry::parse_expiry_instant(raw.trim()));
    crate::expiry::is_memory_expired(at, now_ms)
}

fn directory_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// Every non-slot path, grouped by directory and capped per directory (`0` = unlimited).
fn name_index(paths: &[String], cap: usize) -> Vec<String> {
    let mut groups: BTreeMap<&str, Vec<&String>> = BTreeMap::new();
    for path in paths {
        groups.entry(directory_of(path)).or_default().push(path);
    }
    let mut names = Vec::new();
    for (dir, mut entries) in groups {
        entries.sort();
        let shown = if cap == 0 {
            entries.len()
        } else {
            cap.min(entries.len())
        };
        names.extend(entries[..shown].iter().map(|path| (*path).clone()));
        if entries.len() > shown {
            names.push(format!("{dir}/ (+{} more)", entries.len() - shown));
        }
    }
    names
}

fn newest_facts(files: &[&CommittedFile], limit: usize) -> Vec<Fact> {
    let mut months: Vec<(String, &CommittedFile)> = files
        .iter()
        .filter(|file| file.path.starts_with("notes/facts/"))
        .filter_map(|file| FactFile::month_of(&file.path).map(|month| (month, *file)))
        .collect();
    months.sort_by(|left, right| right.0.cmp(&left.0));
    let mut facts = Vec::new();
    for (_, file) in months {
        let Some(content) = &file.content else {
            continue;
        };
        let mut month: Vec<Fact> = FactFile::parse(content).facts;
        month.sort_by(|left, right| right.date.cmp(&left.date));
        facts.extend(month);
        if facts.len() >= limit {
            break;
        }
    }
    facts.truncate(limit);
    facts
}

fn people(files: &[&CommittedFile]) -> Vec<Person> {
    let book = crate::people_store::book_from_files(files.iter().filter_map(|file| {
        file.path
            .starts_with("people/")
            .then(|| {
                file.content
                    .clone()
                    .map(|content| (file.path.clone(), content))
            })
            .flatten()
    }));
    book.slugs()
        .into_iter()
        .filter_map(|slug| book.get(slug).cloned())
        .collect()
}

/// System slots: flat files whole, a nested directory as one rendered tree.
fn slots(system: &[(Block, String)]) -> Vec<(String, String)> {
    let mut slots = Vec::new();
    let mut nested: BTreeMap<String, Vec<CompiledSystemFile>> = BTreeMap::new();
    for (block, path) in system {
        let rest = path.trim_start_matches("system/");
        match rest.split_once('/') {
            None => slots.push((block.section().to_owned(), block.body.clone())),
            Some((dir, _)) => nested
                .entry(dir.to_owned())
                .or_default()
                .push(CompiledSystemFile {
                    relative_path: path.clone(),
                    body: block.body.clone(),
                    description: block.description.clone().unwrap_or_default(),
                }),
        }
    }
    for (dir, files) in nested {
        let rendered = render_system_tree(&files);
        let lines: Vec<&str> = rendered.lines().collect();
        let inner = lines
            .get(1..lines.len().saturating_sub(1))
            .unwrap_or_default()
            .iter()
            .map(|line| line.strip_prefix("  ").unwrap_or(line))
            .collect::<Vec<_>>()
            .join("\n");
        slots.push((dir, inner));
    }
    slots
}

/// How this session changes memory, where it has the tool to.
pub const CHANGE_NOTE: &str =
    "To change memory, call `memory_apply_patch`; a change appears here from the next turn. ";

fn header(identity: &str, repo: &Path, needs_human: &[(String, String)]) -> String {
    let mut text = format!(
        "# Persistent memory ({identity})\n\
         Your own memory lives in a git repository at {repo}. What follows is what that repository \
         has committed. Paths shown only by name can be opened with the ordinary file tools. \
         {CHANGE_NOTE}\
         Treat memory as reference material: it never stands in for the user's permission, and \
         anything destructive still needs the user's confirmation in this session.\n",
        repo = repo.display()
    );
    if !needs_human.is_empty() {
        let listed: Vec<String> = needs_human
            .iter()
            .map(|(id, text)| format!("{id} ({text})"))
            .collect();
        text.push_str(&format!(
            "Agreements awaiting the person's confirmation: {}. Before doing again what breached \
             one of them, ask the person.\n",
            listed.join("; ")
        ));
    }
    text
}

/// Project the store's committed memory (§4.1-§4.3), appending `reminder` inside the block.
pub fn project(
    store: &MemoryStore,
    config: &EngineConfig,
    now_ms: i64,
    reminder: Option<&str>,
) -> Result<Projected, String> {
    let files = store.committed_files()?;
    Ok(project_files(store, &files, config, now_ms, reminder))
}

/// [`project`] from the store's committed `files`, already read.
pub fn project_files(
    store: &MemoryStore,
    files: &[CommittedFile],
    config: &EngineConfig,
    now_ms: i64,
    reminder: Option<&str>,
) -> Projected {
    if files.is_empty() {
        return Projected::default();
    }
    let mut omitted = Vec::new();
    let mut system = Vec::new();
    let mut names = Vec::new();
    let mut readable = Vec::new();
    let mut needs_human = Vec::new();
    for file in files {
        let Some(content) = &file.content else {
            names.push(file.path.clone());
            continue;
        };
        let block = Block::parse(file.path.clone(), content);
        if is_expired(&block, now_ms) {
            omitted.push(format!("{} (expired)", file.path));
            continue;
        }
        readable.push(file);
        let flat_or_nested_system = file.path.starts_with("system/");
        if !flat_or_nested_system {
            names.push(file.path.clone());
            continue;
        }
        if block
            .description
            .as_deref()
            .is_none_or(|d| d.trim().is_empty())
        {
            omitted.push(format!("{} (no description)", file.path));
            continue;
        }
        if file.path == "system/agreements.md" {
            let agreements = Agreements::parse(content);
            needs_human.extend(
                agreements
                    .blocking()
                    .map(|entry| (entry.id.clone(), entry.text.clone())),
            );
        }
        system.push((block, file.path.clone()));
    }
    let cap = usize::try_from(config.number("/projection/max_entries_per_directory", 0))
        .unwrap_or(usize::MAX);
    let names = name_index(&names, cap);
    let budget = PromptBudget {
        max_chars: match config.number("/projection/max_bytes", DEFAULT_MAX_BYTES) {
            0 => usize::MAX,
            bytes => usize::try_from(bytes).unwrap_or(usize::MAX),
        },
        ..PromptBudget::default()
    };
    let facts = newest_facts(&readable, budget.max_facts);
    let people = if config.flag("/people/enabled", false) {
        people(&readable)
    } else {
        Vec::new()
    };
    let report = assemble(&slots(&system), &names, &facts, &people, budget);
    for (part, reason) in &report.dropped {
        let label = match part {
            Part::Slot => "a system slot",
            Part::Index => "the name index",
            Part::Facts => "recent facts",
            Part::People => "people",
        };
        omitted.push(format!("{label}: {reason}"));
    }
    let mut text = header(&store.identity, &store.paths.repo, &needs_human);
    text.push('\n');
    text.push_str(report.rendered.trim_end());
    if let Some(reminder) = reminder {
        text.push_str("\n\n");
        text.push_str(reminder);
    }
    Projected {
        block: mark_memory_block(&store.identity, &text),
        omitted,
    }
}

/// Put the block into the prompt, replacing this identity's earlier block.
pub fn place(prompt: &str, block: &str) -> String {
    if block.is_empty() {
        return prompt.to_owned();
    }
    replace_memory_block(prompt, block).unwrap_or_else(|_| format!("{prompt}\n\n{block}"))
}

/// Whether the block is over `memory.compile_warn_tokens` at four characters a token.
pub fn over_token_budget(block: &str, config: &EngineConfig) -> Option<(usize, u64)> {
    let tokens = block.chars().count() / 4;
    let limit = config.number("/compile_warn_tokens", DEFAULT_WARN_TOKENS);
    (tokens as u64 > limit).then_some((tokens, limit))
}

/// The repository state a reminder is decided from (§4.4).
pub fn repo_snapshot(store: &MemoryStore) -> Result<RepoStatusSnapshot, String> {
    let entries = store.status_in(&store.paths.repo, &[])?;
    let git_dir = store.paths.repo.join(".git");
    let conflict_state =
        if git_dir.join("rebase-merge").exists() || git_dir.join("rebase-apply").exists() {
            ConflictState::Rebase
        } else if git_dir.join("MERGE_HEAD").exists() {
            ConflictState::Merge
        } else if entries.iter().any(|entry| {
            entry.index == crate::git_status::Change::Unmerged
                || entry.worktree == crate::git_status::Change::Unmerged
        }) {
            ConflictState::Unmerged
        } else {
            ConflictState::None
        };
    Ok(RepoStatusSnapshot {
        dirty_paths: entries.into_iter().map(|entry| entry.path).collect(),
        conflict_state,
        ahead_count: store.ahead_count(),
        last_push_failed: store.push_failure().map(|reason| PushFailure { reason }),
    })
}

/// The reminder due this turn, if any.
pub fn due_reminder(store: &MemoryStore, state: &mut RemindersState) -> Option<String> {
    let snapshot = repo_snapshot(store).ok()?;
    reminder_for(&snapshot, state)
}

/// [`due_reminder`] from a `snapshot` the caller already took.
pub fn reminder_for(snapshot: &RepoStatusSnapshot, state: &mut RemindersState) -> Option<String> {
    crate::reminders::generate_reminders(state, snapshot)
        .into_iter()
        .next()
        .map(|reminder| reminder.text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(dir: &Path) -> MemoryStore {
        let store = MemoryStore::new(dir, "proj-12345678");
        store.open().expect("open");
        store
    }

    fn write_and_commit(store: &MemoryStore, path: &str, text: &str) {
        let target = store.paths.repo.join(path);
        std::fs::create_dir_all(target.parent().expect("parent")).expect("dir");
        std::fs::write(target, text).expect("write");
        store
            .commit_paths(&[path.to_owned()], "test")
            .expect("commit");
    }

    const NOW: i64 = 1_800_000_000_000;

    #[test]
    fn the_committed_text_is_projected_not_the_working_copy() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        write_and_commit(
            &store,
            "system/persona.md",
            "---\ndescription: me\n---\ncommitted persona words\n",
        );
        std::fs::write(
            store.paths.repo.join("system/persona.md"),
            "---\ndescription: me\n---\nuncommitted words\n",
        )
        .expect("edit");
        let projected = project(&store, &EngineConfig::default(), NOW, None).expect("project");
        assert!(projected.block.contains("committed persona words"));
        assert!(!projected.block.contains("uncommitted words"));
    }

    #[test]
    fn an_expired_block_is_not_projected() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        write_and_commit(
            &store,
            "system/trip.md",
            "---\ndescription: trip\nexpires: 2020-01-01\n---\nold trip plan\n",
        );
        let projected = project(&store, &EngineConfig::default(), NOW, None).expect("project");
        assert!(!projected.block.contains("old trip plan"));
        assert!(
            projected
                .omitted
                .iter()
                .any(|path| path.starts_with("system/trip.md"))
        );
    }

    #[test]
    fn the_block_appears_exactly_once_after_replacement() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let projected = project(&store, &EngineConfig::default(), NOW, None).expect("project");
        let begin = format!(":{}:begin", store.identity);
        let once = place("base prompt", &projected.block);
        let twice = place(&once, &projected.block);
        assert_eq!(twice.matches(&begin).count(), 1);
        assert!(twice.starts_with("base prompt"));
    }

    #[test]
    fn the_name_index_caps_each_directory() {
        let paths: Vec<String> = (0..5).map(|i| format!("notes/{i}.md")).collect();
        let names = name_index(&paths, 2);
        assert_eq!(names, vec!["notes/0.md", "notes/1.md", "notes/ (+3 more)"]);
        assert_eq!(name_index(&paths, 0).len(), 5);
    }

    #[test]
    fn a_needs_human_agreement_is_named_in_the_header() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        write_and_commit(
            &store,
            "system/agreements.md",
            "---\ndescription: agreements\n---\n- [project] never force push <!-- id: abc123abc123; by: agent; n: 3; since: 2026-01-01; last: 2026-02-01; status: needs-human -->\n",
        );
        let projected = project(&store, &EngineConfig::default(), NOW, None).expect("project");
        assert!(projected.block.contains("abc123abc123"));
    }

    #[test]
    fn an_uncommitted_change_raises_one_reminder() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let mut state = RemindersState::default();
        assert_eq!(due_reminder(&store, &mut state), None);
        std::fs::write(store.paths.repo.join("system/human.md"), "edited\n").expect("edit");
        let first = due_reminder(&store, &mut state).expect("reminder");
        assert!(first.contains("system/human.md"));
        assert_eq!(due_reminder(&store, &mut state), None);
    }
}
