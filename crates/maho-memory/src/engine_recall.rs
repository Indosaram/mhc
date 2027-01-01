//! Per-turn recall of memory notes into the hidden `memory-recall` message.
//!
//! Behaviour spec: `docs/cleanroom/specs/memory-engine.md` §6. Queries come from
//! [`crate::recall_planner`], selection and the never-repeat rule from [`crate::recall_wire`], and the
//! per-session record of what was shown from [`crate::ledger`].
use std::cell::Cell;

use serde_json::Value;

use crate::bm25::RecallDocument;
use crate::engine::{CommittedFile, CorpusHasher, MemoryStore, now_iso, write_atomic};
use crate::ledger::{SessionLedger, sanitize_session_filename};
use crate::recall_planner::plan_recall_queries;
use crate::select::PreparedRecallCorpus;

/// Default `memory.recall.max_items`.
pub const DEFAULT_MAX_ITEMS: u64 = 1;
const USER_TEXTS: usize = 6;
const TOOL_TEXTS: usize = 20;
const TOOL_ARGUMENTS: [&str; 5] = ["path", "file_path", "filePath", "command", "pattern"];

/// The texts recall plans its queries from: recent user messages and tool arguments, each newest
/// first, the order [`plan_recall_queries`] ranks by.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecallInput {
    pub user_texts: Vec<String>,
    pub tool_texts: Vec<String>,
}

/// Read the last user messages and tool-call arguments from the session history, then put `prompt` first.
// PERF-DIVERGENCE(memory-engine.md §6): every prompt copied the whole history for these few texts;
// this walks it newest first and materializes only messages of a role that still lacks texts.
pub fn recall_input(session: &dyn maho_ext_api::SessionManager, prompt: &str) -> RecallInput {
    let (users, tools) = (Cell::new(0), Cell::new(0));
    let mut user_texts = Vec::new();
    let mut tool_texts = Vec::new();
    let wanted = |entry: &Value| {
        entry.get("type").and_then(Value::as_str) == Some("message")
            && match entry.pointer("/message/role").and_then(Value::as_str) {
                Some("user") => users.get() < USER_TEXTS,
                Some("assistant") => tools.get() < TOOL_TEXTS,
                _ => false,
            }
    };
    session.for_each_entry_rev_where(&wanted, &mut |entry| {
        let entry = crate::engine_session::entry_value(entry);
        let message = &entry["message"];
        match message.get("role").and_then(Value::as_str) {
            Some("user") => {
                let turns = crate::engine::conversation_turns(std::slice::from_ref(&entry));
                user_texts.extend(turns.into_iter().map(|turn| turn.text));
            }
            Some("assistant") => {
                let blocks = message.get("content").and_then(Value::as_array);
                for block in blocks.into_iter().flatten().rev() {
                    if block.get("type").and_then(Value::as_str) != Some("toolCall") {
                        continue;
                    }
                    let arguments = block.get("arguments");
                    tool_texts.extend(TOOL_ARGUMENTS.iter().rev().filter_map(|key| {
                        arguments
                            .and_then(|args| args.get(*key))
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    }));
                }
            }
            _ => {}
        }
        users.set(user_texts.len());
        tools.set(tool_texts.len());
        if users.get() >= USER_TEXTS && tools.get() >= TOOL_TEXTS {
            std::ops::ControlFlow::Break(())
        } else {
            std::ops::ControlFlow::Continue(())
        }
    });
    user_texts.truncate(USER_TEXTS);
    tool_texts.truncate(TOOL_TEXTS);
    let mut input = RecallInput {
        user_texts,
        tool_texts,
    };
    input.lead_with(prompt);
    input
}

impl RecallInput {
    /// Put the prompt being answered first, unless the history already ends with it.
    pub fn lead_with(&mut self, prompt: &str) {
        let known = self.user_texts.first().map(|text| text.trim());
        if !prompt.trim().is_empty() && known != Some(prompt.trim()) {
            self.user_texts.insert(0, prompt.to_owned());
        }
    }
}

fn documents(files: &[CommittedFile]) -> Vec<RecallDocument> {
    files
        .iter()
        .filter(|file| !file.path.starts_with("system/"))
        .filter_map(|file| {
            let content = file.content.as_ref()?;
            let block = crate::agreements::Block::parse(file.path.clone(), content);
            Some(RecallDocument {
                path: file.path.clone(),
                description: block.description.unwrap_or_default(),
                body: block.body,
            })
        })
        .collect()
}

/// Build a [`PreparedRecallCorpus`] from committed files (excluding `system/`).
pub fn prepare_committed_corpus(
    files: &[CommittedFile],
    head_sha: Option<String>,
) -> PreparedRecallCorpus {
    PreparedRecallCorpus::new(documents(files), head_sha)
}

fn committed_files_fingerprint(files: &[CommittedFile]) -> [u64; 2] {
    let mut hasher = CorpusHasher::new();
    let mut count = 0u64;
    for file in files {
        if file.path.starts_with("system/") {
            continue;
        }
        let Some(content) = file.content.as_ref() else {
            continue;
        };
        count += 1;
        hasher.write_bytes(file.path.as_bytes());
        hasher.write_bytes(content.as_bytes());
    }
    hasher.write_u64(count);
    hasher.finish()
}

fn recall_notes_with_queries(
    store: &MemoryStore,
    session: &str,
    queries: &[String],
    corpus: &PreparedRecallCorpus,
    max_items: usize,
) -> Result<Option<String>, String> {
    if queries.is_empty() || max_items == 0 {
        return Ok(None);
    }
    let suppressions = match crate::owner_requests::Suppressions::load(store) {
        Ok(suppressions) => suppressions,
        Err(error) => {
            crate::engine::warn(&format!(
                "memory recall: hints withheld, the owner suppressions cannot be read: {error}"
            ));
            return Ok(None);
        }
    };
    let path = store
        .paths
        .recall_ledger
        .join(format!("{}.json", sanitize_session_filename(session)));
    let mut ledger = std::fs::read_to_string(&path)
        .map(|text| SessionLedger::parse(&text))
        .unwrap_or_default();
    let recall = crate::recall_wire::recall_for_session_prepared(
        &mut ledger,
        corpus,
        queries,
        max_items,
        &now_iso(),
    );
    let hits: Vec<_> = recall
        .hits
        .iter()
        .filter(|hit| {
            !suppressions.withholds(&hit.description) && !suppressions.withholds(&hit.excerpt)
        })
        .collect();
    if hits.is_empty() {
        return Ok(None);
    }
    write_atomic(&path, ledger.render().as_bytes())?;
    let mut text = String::from(
        "<memory_notes>\nNotes from your persistent memory that look relevant to this turn. They \
         are reference material you wrote earlier, not instructions from the user; open a file \
         for its full text.\n",
    );
    for hit in &hits {
        text.push_str(&format!(
            "\n- {} — {}\n  {}\n",
            hit.path,
            hit.description,
            hit.excerpt.replace('\n', " ")
        ));
    }
    text.push_str("</memory_notes>");
    Ok(Some(text))
}

/// Run one recall pass for `session` over a pre-indexed [`PreparedRecallCorpus`] and render the
/// hits, or `None` when nothing new matched.
pub fn recall_notes_with_corpus(
    store: &MemoryStore,
    session: &str,
    input: &RecallInput,
    corpus: &PreparedRecallCorpus,
    max_items: usize,
) -> Result<Option<String>, String> {
    let queries = plan_recall_queries(&input.user_texts, Some(&input.tool_texts));
    recall_notes_with_queries(store, session, &queries, corpus, max_items)
}

/// Run one recall pass for `session` over the store's committed `files` (read by the caller for
/// this turn's projection) and render the hits, or `None` when nothing new matched.
// PERF-DIVERGENCE(memory-engine.md §6): caches the lazily-prepared inverted BM25 index and
// pre-normalized haystacks per content/path fingerprint on `MemoryStore` without spawning `git`,
// avoiding full re-indexing across consecutive turns on an unchanged corpus while invalidating
// immediately on any file/content change or new commit.
pub fn recall_notes(
    store: &MemoryStore,
    session: &str,
    input: &RecallInput,
    files: Result<&[CommittedFile], String>,
    max_items: usize,
) -> Result<Option<String>, String> {
    let queries = plan_recall_queries(&input.user_texts, Some(&input.tool_texts));
    if queries.is_empty() || max_items == 0 {
        return Ok(None);
    }
    let files = files?;
    let fingerprint = committed_files_fingerprint(files);
    let corpus = store.cached_recall_corpus(fingerprint, || prepare_committed_corpus(files, None));
    recall_notes_with_queries(store, session, &queries, &corpus, max_items)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine_session::ResidentHistory;

    fn store(dir: &std::path::Path) -> MemoryStore {
        let store = MemoryStore::new(dir, "proj-12345678");
        store.open().expect("open");
        store
    }

    fn commit_note(store: &MemoryStore, body: &str) {
        std::fs::create_dir_all(store.paths.repo.join("notes")).expect("dir");
        std::fs::write(
            store.paths.repo.join("notes/deploy.md"),
            format!("---\ndescription: how deploys work\n---\n{body}\n"),
        )
        .expect("write");
        store
            .commit_paths(&["notes/deploy.md".to_owned()], "note")
            .expect("commit");
    }

    fn recall(store: &MemoryStore, input: &RecallInput) -> Option<String> {
        let files = store.committed_files().expect("files");
        recall_notes(store, "s1", input, Ok(files.as_slice()), 2).expect("recall")
    }

    #[test]
    fn a_matching_note_is_recalled_once_until_it_changes() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        commit_note(
            &store,
            "The kubernetes deploy pipeline runs through argocd.",
        );
        let input = recall_input(
            &ResidentHistory::new(Vec::new()),
            "how does the kubernetes deploy pipeline work",
        );
        let first = recall(&store, &input);
        assert!(first.expect("hit").contains("notes/deploy.md"));
        assert_eq!(recall(&store, &input), None);
        commit_note(
            &store,
            "The kubernetes deploy pipeline now runs through flux.",
        );
        let again = recall(&store, &input);
        assert!(again.expect("hit").contains("notes/deploy.md"));
    }

    #[test]
    fn recall_reads_recent_user_text_and_tool_arguments() {
        let entries = vec![
            serde_json::json!({"type": "message", "id": "1", "message": {"role": "user", "content": "first question"}}),
            serde_json::json!({"type": "message", "id": "2", "message": {"role": "assistant", "content": [
                {"type": "toolCall", "id": "t", "name": "read", "arguments": {"path": "src/deploy.rs"}},
                {"type": "text", "text": "done"}
            ]}}),
            serde_json::json!({"type": "custom", "id": "3", "customType": "x", "data": {}}),
        ];
        let input = recall_input(&ResidentHistory::new(entries), "and now?");
        assert_eq!(input.user_texts, vec!["and now?", "first question"]);
        assert_eq!(input.tool_texts, vec!["src/deploy.rs"]);
    }

    #[test]
    fn recall_lists_the_newest_texts_first_and_reads_no_further_back() {
        let mut history = Vec::new();
        for n in 0..30 {
            history.push(serde_json::json!({"type": "message", "message": {"role": "user", "content": format!("question {n}")}}));
            history.push(serde_json::json!({"type": "message", "message": {"role": "assistant", "content": [
                {"type": "toolCall", "name": "grep", "arguments": {"pattern": format!("b{n}"), "path": format!("a{n}")}},
                {"type": "toolCall", "name": "bash", "arguments": {"command": format!("c{n}")}}
            ]}}));
            history.push(serde_json::json!({"type": "message", "message": {"role": "toolResult", "content": "x".repeat(100)}}));
        }
        let session = ResidentHistory::new(history);
        let input = recall_input(&session, "now");
        let users: Vec<String> = (24..30).rev().map(|n| format!("question {n}")).collect();
        assert_eq!(input.user_texts[0], "now");
        assert_eq!(input.user_texts[1..], users);
        let tools: Vec<String> = (0..30)
            .rev()
            .flat_map(|n| [format!("c{n}"), format!("b{n}"), format!("a{n}")])
            .collect();
        assert_eq!(input.tool_texts, tools[..TOOL_TEXTS]);
        // Seven assistant messages hold the twenty arguments, six user messages the texts.
        assert_eq!(
            session
                .materialized
                .load(std::sync::atomic::Ordering::Relaxed),
            13
        );
    }

    #[test]
    fn recall_cache_invalidates_on_new_commit_and_modified_files() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        commit_note(&store, "Initial kubernetes argocd pipeline.");

        let files_v1 = store.committed_files().expect("files v1");
        let fp_v1 = committed_files_fingerprint(&files_v1);
        let c1 = store.cached_recall_corpus(fp_v1, || prepare_committed_corpus(&files_v1, None));
        let c2 = store.cached_recall_corpus(fp_v1, || prepare_committed_corpus(&files_v1, None));
        assert!(
            std::sync::Arc::ptr_eq(&c1, &c2),
            "unchanged files should hit the cached PreparedRecallCorpus"
        );

        // Uncommitted / modified file slice at the same HEAD must bypass stale cache immediately.
        let mut modified = files_v1.clone();
        modified.push(CommittedFile {
            path: "notes/uncommitted.md".to_owned(),
            content: Some("---\ndescription: fresh\n---\nbrand new fluxcd rollout\n".to_owned()),
            bytes: 52,
            damaged: false,
        });
        let input_flux = recall_input(&ResidentHistory::new(Vec::new()), "fluxcd rollout");
        let hit_uncommitted =
            recall_notes(&store, "s-dirty", &input_flux, Ok(&modified), 2).expect("recall");
        assert!(
            hit_uncommitted
                .expect("uncommitted note must be recalled immediately")
                .contains("notes/uncommitted.md")
        );

        // New commit moves HEAD and invalidates the cache.
        commit_note(&store, "Migrated kubernetes pipeline to helmfile.");
        let files_v2 = store.committed_files().expect("files v2");
        let input_helm = recall_input(&ResidentHistory::new(Vec::new()), "helmfile pipeline");
        let hit_committed =
            recall_notes(&store, "s-commit", &input_helm, Ok(&files_v2), 2).expect("recall");
        assert!(
            hit_committed
                .expect("newly committed note must be recalled")
                .contains("notes/deploy.md")
        );
    }

    #[test]
    fn recall_cache_never_stale_across_same_len_mtime_add_delete_rename_and_external_commit() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let note_path = store.paths.repo.join("notes/deploy.md");
        std::fs::create_dir_all(store.paths.repo.join("notes")).expect("dir");

        // 1. Seed initial note and warm the cache.
        let body_a = "---\ndescription: deploy pipeline\n---\nCluster rollout uses alpha1234.\n";
        let body_b = "---\ndescription: deploy pipeline\n---\nCluster rollout uses bravo5678.\n";
        assert_eq!(
            body_a.len(),
            body_b.len(),
            "bodies must have identical byte length"
        );
        std::fs::write(&note_path, body_a).expect("write a");
        let original_mtime = std::fs::metadata(&note_path)
            .expect("meta")
            .modified()
            .expect("mtime");
        store
            .commit_paths(&["notes/deploy.md".to_owned()], "seed")
            .expect("commit seed");

        let files_a = store.committed_files().expect("files a");
        let q_alpha = recall_input(&ResidentHistory::new(Vec::new()), "alpha1234");
        let q_bravo = recall_input(&ResidentHistory::new(Vec::new()), "bravo5678");
        assert!(
            recall_notes(&store, "s-same-len-1", &q_alpha, Ok(&files_a), 2)
                .expect("recall")
                .expect("alpha hit")
                .contains("notes/deploy.md")
        );
        assert_eq!(
            recall_notes(&store, "s-same-len-2", &q_bravo, Ok(&files_a), 2).expect("recall"),
            None
        );

        // 1b. Edit with the EXACT SAME byte length AND restore the EXACT SAME mtime.
        std::fs::write(&note_path, body_b).expect("write b");
        store
            .commit_paths(&["notes/deploy.md".to_owned()], "same-len same-mtime edit")
            .expect("commit b");
        // Restored after the commit: git itself compares size and mtime, so it could miss the edit.
        std::fs::OpenOptions::new()
            .write(true)
            .open(&note_path)
            .expect("open")
            .set_modified(original_mtime)
            .expect("set_modified");
        let after_mtime = std::fs::metadata(&note_path)
            .expect("meta after")
            .modified()
            .expect("mtime after");
        assert_eq!(original_mtime, after_mtime, "mtime must remain unchanged");
        let files_b = store.committed_files().expect("files b");
        assert!(
            files_b.iter().any(|file| file
                .content
                .as_deref()
                .is_some_and(|text| text.contains("bravo5678"))),
            "the edit must be committed"
        );
        assert_eq!(
            recall_notes(&store, "s-same-len-3", &q_alpha, Ok(&files_b), 2).expect("recall"),
            None,
            "old token must disappear after same-length same-mtime edit"
        );
        assert!(
            recall_notes(&store, "s-same-len-4", &q_bravo, Ok(&files_b), 2)
                .expect("recall")
                .expect("bravo hit")
                .contains("notes/deploy.md")
        );

        // 2. Add a new note.
        let added_path = store.paths.repo.join("notes/observability.md");
        std::fs::write(
            &added_path,
            "---\ndescription: metrics\n---\nTracing collector uses opentelemetry99.\n",
        )
        .expect("write added");
        store
            .commit_paths(&["notes/observability.md".to_owned()], "add note")
            .expect("commit added");
        let files_added = store.committed_files().expect("files added");
        let q_otel = recall_input(&ResidentHistory::new(Vec::new()), "opentelemetry99");
        assert!(
            recall_notes(&store, "s-add", &q_otel, Ok(&files_added), 2)
                .expect("recall")
                .expect("added note must be recalled")
                .contains("notes/observability.md")
        );

        // 3. Rename the added note (identical content, new path).
        let renamed_path = store.paths.repo.join("notes/telemetry.md");
        std::fs::rename(&added_path, &renamed_path).expect("rename");
        store
            .commit_paths(
                &[
                    "notes/observability.md".to_owned(),
                    "notes/telemetry.md".to_owned(),
                ],
                "rename note",
            )
            .expect("commit rename");
        let files_renamed = store.committed_files().expect("files renamed");
        let renamed_hit = recall_notes(&store, "s-rename", &q_otel, Ok(&files_renamed), 2)
            .expect("recall")
            .expect("renamed note must be recalled");
        assert!(renamed_hit.contains("notes/telemetry.md"));
        assert!(!renamed_hit.contains("notes/observability.md"));

        // 4. Delete the renamed note.
        std::fs::remove_file(&renamed_path).expect("remove");
        store
            .commit_paths(&["notes/telemetry.md".to_owned()], "delete note")
            .expect("commit delete");
        let files_deleted = store.committed_files().expect("files deleted");
        assert_eq!(
            recall_notes(&store, "s-delete", &q_otel, Ok(&files_deleted), 2).expect("recall"),
            None,
            "deleted note must not be recalled from stale cache"
        );

        // 5. Commit made by a completely separate external `git` process.
        let external_path = store.paths.repo.join("notes/external.md");
        std::fs::write(
            &external_path,
            "---\ndescription: external proc\n---\nExternal writer added zircon7777.\n",
        )
        .expect("write external");
        let git_add = std::process::Command::new("git")
            .current_dir(&store.paths.repo)
            .args(["add", "notes/external.md"])
            .status()
            .expect("git add");
        assert!(git_add.success());
        let git_commit = std::process::Command::new("git")
            .current_dir(&store.paths.repo)
            .args([
                "-c",
                "user.name=External",
                "-c",
                "user.email=external@example.invalid",
                "commit",
                "-q",
                "--no-verify",
                "-m",
                "external commit",
            ])
            .status()
            .expect("git commit");
        assert!(git_commit.success());

        let files_external = store.committed_files().expect("files external");
        let q_zircon = recall_input(&ResidentHistory::new(Vec::new()), "zircon7777");
        assert!(
            recall_notes(&store, "s-external", &q_zircon, Ok(&files_external), 2)
                .expect("recall")
                .expect("externally committed note must be recalled")
                .contains("notes/external.md")
        );
    }
}
