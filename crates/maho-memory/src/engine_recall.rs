//! Per-turn recall of memory notes into the hidden `memory-recall` message.
//!
//! Behaviour spec: `docs/cleanroom/specs/memory-engine.md` §6. Queries come from
//! [`crate::recall_planner`], selection and the never-repeat rule from [`crate::recall_wire`], and the
//! per-session record of what was shown from [`crate::ledger`].
use std::cell::Cell;

use serde_json::Value;

use sha1::{Digest, Sha1};

use crate::bm25::RecallDocument;
use crate::engine::{CommittedFile, MemoryStore, now_iso, write_atomic};
use crate::ledger::{SessionLedger, sanitize_session_filename};
use crate::recall_planner::plan_recall_queries;
use crate::select::PreparedRecallCorpus;

/// Default `memory.recall.max_items`.
pub const DEFAULT_MAX_ITEMS: u64 = 2;
const USER_TEXTS: usize = 6;
const TOOL_TEXTS: usize = 20;
const TOOL_ARGUMENTS: [&str; 5] = ["path", "file_path", "filePath", "command", "pattern"];

/// The texts recall plans its queries from: recent user messages and tool arguments.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecallInput {
    pub user_texts: Vec<String>,
    pub tool_texts: Vec<String>,
}

/// Read the last user messages and tool-call arguments from the session history, then add `prompt`.
// PERF-DIVERGENCE(memory-engine.md §6): every prompt copied the whole history for these few texts;
// this walks it newest first and materializes only messages of a role that still lacks texts.
pub fn recall_input(session: &dyn maho_ext_api::SessionManager, prompt: &str) -> RecallInput {
    let (users, tools) = (Cell::new(0), Cell::new(0));
    // Both newest first.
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
    user_texts.reverse();
    tool_texts.truncate(TOOL_TEXTS);
    tool_texts.reverse();
    if !prompt.trim().is_empty() {
        user_texts.push(prompt.to_owned());
    }
    RecallInput {
        user_texts,
        tool_texts,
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

fn committed_files_fingerprint(files: &[CommittedFile]) -> [u8; 20] {
    let mut hasher = Sha1::new();
    let mut count = 0u64;
    for file in files {
        if file.path.starts_with("system/") {
            continue;
        }
        let Some(content) = file.content.as_ref() else {
            continue;
        };
        count += 1;
        hasher.update((file.path.len() as u64).to_le_bytes());
        hasher.update(file.path.as_bytes());
        hasher.update((content.len() as u64).to_le_bytes());
        hasher.update(content.as_bytes());
    }
    hasher.update(count.to_le_bytes());
    let digest = hasher.finalize();
    let mut out = [0u8; 20];
    out.copy_from_slice(&digest);
    out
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
        &queries,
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

/// Run one recall pass for `session` over the store's committed `files` (read by the caller for
/// this turn's projection) and render the hits, or `None` when nothing new matched.
// PERF-DIVERGENCE(memory-engine.md §6): caches the prepared inverted BM25 index and pre-normalized
// haystacks per `(HEAD, committed_files_fingerprint)` on `MemoryStore`, avoiding full re-indexing
// across consecutive turns on an unchanged commit while invalidating immediately on new commits or
// any file/content change.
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
    let head = store.head();
    let fingerprint = committed_files_fingerprint(files);
    let corpus = store.cached_recall_corpus(head, fingerprint, |head_sha| {
        prepare_committed_corpus(files, head_sha)
    });
    recall_notes_with_corpus(store, session, input, &corpus, max_items)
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
        assert_eq!(input.user_texts, vec!["first question", "and now?"]);
        assert_eq!(input.tool_texts, vec!["src/deploy.rs"]);
    }

    #[test]
    fn recall_keeps_the_newest_texts_in_order_and_reads_no_further_back() {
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
        let users: Vec<String> = (24..30).map(|n| format!("question {n}")).collect();
        assert_eq!(input.user_texts[..USER_TEXTS], users);
        let tools: Vec<String> = (0..30)
            .flat_map(|n| [format!("a{n}"), format!("b{n}"), format!("c{n}")])
            .collect();
        assert_eq!(input.tool_texts, tools[tools.len() - TOOL_TEXTS..]);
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
        let head_v1 = store.head();
        let fp_v1 = committed_files_fingerprint(&files_v1);
        let c1 = store.cached_recall_corpus(head_v1.clone(), fp_v1, |h| {
            prepare_committed_corpus(&files_v1, h)
        });
        let c2 = store.cached_recall_corpus(head_v1.clone(), fp_v1, |h| {
            prepare_committed_corpus(&files_v1, h)
        });
        assert!(
            std::sync::Arc::ptr_eq(&c1, &c2),
            "same HEAD and files should hit the cached PreparedRecallCorpus"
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
        let head_v2 = store.head();
        assert_ne!(head_v1, head_v2);
        let input_helm = recall_input(&ResidentHistory::new(Vec::new()), "helmfile pipeline");
        let hit_committed =
            recall_notes(&store, "s-commit", &input_helm, Ok(&files_v2), 2).expect("recall");
        assert!(
            hit_committed
                .expect("newly committed note must be recalled")
                .contains("notes/deploy.md")
        );
    }
}
