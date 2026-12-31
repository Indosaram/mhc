//! Per-turn recall of memory notes into the hidden `memory-recall` message.
//!
//! Behaviour spec: `docs/cleanroom/specs/memory-engine.md` §6. Queries come from
//! [`crate::recall_planner`], selection and the never-repeat rule from [`crate::recall_wire`], and the
//! per-session record of what was shown from [`crate::ledger`].
use std::cell::Cell;

use serde_json::Value;

use crate::bm25::RecallDocument;
use crate::engine::{CommittedFile, MemoryStore, now_iso, write_atomic};
use crate::ledger::{SessionLedger, sanitize_session_filename};
use crate::recall_planner::plan_recall_queries;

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

/// Run one recall pass for `session` over the store's committed `files` (read by the caller for
/// this turn's projection) and render the hits, or `None` when nothing new matched.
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
    let documents = documents(files?);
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
    let recall = crate::recall_wire::recall_for_session(
        &mut ledger,
        &documents,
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
}
