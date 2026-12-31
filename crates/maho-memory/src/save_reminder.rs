//! The periodic save reminder: after enough of the person's turns without a memory save, the
//! memory block asks the agent once whether anything from them is worth keeping.
//!
//! Behaviour spec: `docs/cleanroom/specs/memory-surface.md` §7. Turns are counted per session from
//! interactive and RPC inputs (never extension-originated ones), persisted as
//! `omo-memory:accepted-turns` entries so a resumed session keeps its count, and the last save is
//! read back from the `Memory-Session`/`Memory-Turn` trailers of `memory_apply_patch` commits.
use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;

use maho_ext_api::SessionManager;
use serde_json::{Value, json};

use crate::engine::{EngineConfig, MemoryStore};

/// The session entry that persists the count (an interface fact: old sessions carry it).
pub const ACCEPTED_TURNS_ENTRY: &str = "omo-memory:accepted-turns";
/// The trailer naming the session a `memory_apply_patch` commit was made in.
pub const SESSION_TRAILER: &str = "Memory-Session";
/// The trailer carrying the session's user-turn count at that commit.
pub const TURN_TRAILER: &str = "Memory-Turn";

const LOG_SCAN: &str = "300";

/// The history `Counter::restore` reads for `session`, cut to the entry it picks: the newest
/// `ACCEPTED_TURNS_ENTRY` entry (of any entry type, every branch) whose `data.sessionId` is
/// `session`, or none.
// PERF-DIVERGENCE(memory-surface.md §7): the first input of a session copied the whole history
// (`get_entries`); `keep` passes only entries of that custom type, so only they are materialized.
pub fn persisted_count(sessions: &dyn SessionManager, session: &str) -> Vec<Value> {
    let mut newest = None;
    sessions.for_each_entry_where(
        // A resident `customType` token stands for a string of 32 KiB or more, never this type.
        &|entry| entry.get("customType").and_then(Value::as_str) == Some(ACCEPTED_TURNS_ENTRY),
        &mut |entry| {
            if entry
                .data
                .pointer("/data/sessionId")
                .and_then(Value::as_str)
                == Some(session)
            {
                newest = Some(entry.data);
            }
        },
    );
    newest.into_iter().collect()
}

#[derive(Debug, Default)]
struct Counter {
    restored: bool,
    turns: u64,
    baseline: u64,
    save_scanned: bool,
    last_save: Option<u64>,
    last_bucket: Option<u64>,
    pending: BTreeSet<String>,
}

impl Counter {
    fn restore(&mut self, session: &str, entries: &[Value]) {
        if self.restored {
            return;
        }
        self.restored = true;
        let newest = entries.iter().rev().find(|entry| {
            entry.get("customType").and_then(Value::as_str) == Some(ACCEPTED_TURNS_ENTRY)
                && entry.pointer("/data/sessionId").and_then(Value::as_str) == Some(session)
        });
        if let Some(entry) = newest {
            self.turns = entry
                .pointer("/data/priorUserTurns")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            self.baseline = entry
                .pointer("/data/sessionBaselineTurns")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .min(self.turns);
        }
    }
}

/// The turn a commit body records for `session`: the new trailers, or the old build's trailers on
/// a commit its memory tool wrote.
fn recorded_turn(body: &str, session: &str) -> Option<u64> {
    let mut fields: HashMap<&str, &str> = HashMap::new();
    for line in body.lines() {
        if let Some((key, value)) = line.split_once(':') {
            fields.insert(key.trim(), value.trim());
        }
    }
    if fields.get(SESSION_TRAILER) == Some(&session) {
        return fields.get(TURN_TRAILER)?.parse().ok();
    }
    if fields.get("Omo-Session") == Some(&session)
        && fields.get("Omo-Writer") == Some(&"memory-tool")
    {
        return fields.get("Omo-Turn")?.parse().ok();
    }
    None
}

/// The session's newest recorded save, from the repository history.
pub fn last_save_turn(store: &MemoryStore, session: &str) -> Option<u64> {
    let grep = format!("--grep={session}");
    let log = store
        .git_ok(
            &store.paths.repo,
            &["log", "-n", LOG_SCAN, "-F", &grep, "--format=%x1e%B"],
        )
        .ok()?;
    log.split('\x1e')
        .find_map(|body| recorded_turn(body, session))
}

/// Per-session user-turn counts and reminder state for one process.
#[derive(Debug, Default)]
pub struct SaveReminder {
    sessions: Mutex<HashMap<String, Counter>>,
}

impl SaveReminder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Run `f` on the session's counter; `entries` restores a resumed count the first time they
    /// are given.
    fn with<T>(
        &self,
        session: &str,
        entries: Option<&[Value]>,
        f: impl FnOnce(&mut Counter) -> T,
    ) -> T {
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let counter = sessions.entry(session.to_owned()).or_default();
        if let Some(entries) = entries {
            counter.restore(session, entries);
        }
        f(counter)
    }

    /// Whether the session's persisted count was already read, so its entries are not needed.
    pub fn restored(&self, session: &str) -> bool {
        self.with(session, None, |counter| counter.restored)
    }

    /// An input arrived; a person's input counts at once so the turn it starts sees it.
    pub fn on_input(&self, session: &str, entries: &[Value], input_id: &str, from_person: bool) {
        if !from_person {
            return;
        }
        self.with(session, Some(entries), |counter| {
            if counter.pending.insert(input_id.to_owned()) {
                counter.turns += 1;
            }
        });
    }

    /// The input's disposition: an accepted person input returns the entry data to persist, a
    /// refused one is uncounted.
    pub fn on_disposition(&self, session: &str, input_id: &str, accepted: bool) -> Option<Value> {
        self.with(session, None, |counter| {
            if !counter.pending.remove(input_id) {
                return None;
            }
            if !accepted {
                counter.turns = counter.turns.saturating_sub(1);
                return None;
            }
            Some(json!({
                "version": 1,
                "sessionId": session,
                "priorUserTurns": counter.turns,
                "sessionBaselineTurns": counter.baseline,
            }))
        })
    }

    /// The session's current user-turn count, for the trailers of a save.
    pub fn turns(&self, session: &str) -> u64 {
        self.with(session, None, |counter| counter.turns)
    }

    /// A `memory_apply_patch` commit landed at `turn`: the count since the last save restarts.
    pub fn on_saved(&self, session: &str, turn: u64) {
        self.with(session, None, |counter| {
            counter.save_scanned = true;
            counter.last_save = Some(turn);
            counter.last_bucket = None;
        });
    }

    /// The reminder line due this turn, once per crossing of `memory.nudge.every_user_turns`.
    pub fn due_line(
        &self,
        session: &str,
        entries: &[Value],
        store: &MemoryStore,
        config: &EngineConfig,
    ) -> Option<String> {
        if !config.flag("/nudge/enabled", true) {
            return None;
        }
        let every = config.number("/nudge/every_user_turns", 10).max(1);
        let scan = self.with(session, Some(entries), |counter| {
            !counter.save_scanned && counter.turns >= every
        });
        let scanned = scan.then(|| last_save_turn(store, session)).flatten();
        self.with(session, Some(entries), |counter| {
            if scan && !counter.save_scanned {
                counter.save_scanned = true;
                counter.last_save = scanned;
            }
            let since = counter
                .turns
                .saturating_sub(counter.last_save.unwrap_or(counter.baseline));
            if since < every {
                counter.last_bucket = None;
                return None;
            }
            let bucket = since / every;
            if counter.last_bucket == Some(bucket) {
                return None;
            }
            counter.last_bucket = Some(bucket);
            Some(format!(
                "MEMORY SAVE CHECK: {since} of the person's turns in this session have passed \
                 without a memory save. If anything from them should outlast this session, keep it \
                 with `memory_apply_patch`."
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(dir: &std::path::Path) -> MemoryStore {
        let store = MemoryStore::new(dir, "proj-12345678");
        store.open().expect("open");
        store
    }

    fn every(n: u64) -> EngineConfig {
        let view = json!({"memory": {"nudge": {"enabled": true, "every_user_turns": n}}});
        EngineConfig::for_identity(&view, "proj-12345678")
    }

    fn turn(reminder: &SaveReminder, store: &MemoryStore, config: &EngineConfig, id: &str) -> bool {
        reminder.on_input("s1", &[], id, true);
        reminder.on_disposition("s1", id, true);
        reminder.due_line("s1", &[], store, config).is_some()
    }

    #[test]
    fn the_reminder_fires_once_per_crossing_and_a_save_restarts_the_count() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let config = every(2);
        let reminder = SaveReminder::new();
        assert!(!turn(&reminder, &store, &config, "i1"));
        assert!(turn(&reminder, &store, &config, "i2"));
        assert!(!turn(&reminder, &store, &config, "i3"));
        assert!(turn(&reminder, &store, &config, "i4"));
        reminder.on_saved("s1", reminder.turns("s1"));
        assert!(!turn(&reminder, &store, &config, "i5"));
    }

    #[test]
    fn extension_inputs_and_refused_inputs_do_not_count() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let config = every(2);
        let reminder = SaveReminder::new();
        reminder.on_input("s1", &[], "x1", false);
        reminder.on_input("s1", &[], "x2", false);
        reminder.on_input("s1", &[], "r1", true);
        assert_eq!(reminder.on_disposition("s1", "r1", false), None);
        assert_eq!(reminder.turns("s1"), 0);
        assert!(!turn(&reminder, &store, &config, "i1"));
    }

    #[test]
    fn a_disabled_nudge_never_fires() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let view = json!({"memory": {"nudge": {"enabled": false, "every_user_turns": 1}}});
        let config = EngineConfig::for_identity(&view, "proj-12345678");
        let reminder = SaveReminder::new();
        for id in ["a", "b", "c"] {
            assert!(!turn(&reminder, &store, &config, id));
        }
    }

    #[test]
    fn a_resumed_session_keeps_its_count_and_triggers_on_the_next_turn() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let config = every(10);
        let entries = vec![json!({"type": "custom", "customType": ACCEPTED_TURNS_ENTRY,
            "data": {"version": 1, "sessionId": "s1", "priorUserTurns": 9, "sessionBaselineTurns": 0}})];
        let reminder = SaveReminder::new();
        reminder.on_input("s1", &entries, "i10", true);
        let persisted = reminder.on_disposition("s1", "i10", true).expect("entry");
        assert_eq!(persisted["priorUserTurns"], 10);
        assert_eq!(persisted["sessionId"], "s1");
        assert!(reminder.due_line("s1", &entries, &store, &config).is_some());
    }

    #[test]
    fn the_persisted_count_restores_what_the_whole_history_restores() {
        let accepted = |kind: &str, session: &str, turns: u64| {
            json!({"type": kind, "customType": ACCEPTED_TURNS_ENTRY, "data": {"version": 1,
                "sessionId": session, "priorUserTurns": turns, "sessionBaselineTurns": 2,
                "note": "x".repeat(100)}})
        };
        let message =
            || json!({"type": "message", "message": {"role": "user", "content": "y".repeat(100)}});
        let histories = [
            Vec::new(),
            vec![message(), accepted("custom", "s2", 4)],
            vec![
                accepted("custom", "s1", 3),
                message(),
                accepted("custom", "s2", 8),
                accepted("custom", "s1", 5),
                accepted("custom", "s2", 9),
            ],
            vec![
                accepted("custom", "s1", 3),
                accepted("custom_message", "s1", 7),
            ],
        ];
        for history in histories {
            let session = crate::engine_session::ResidentHistory::new(history);
            let all: Vec<Value> = session
                .get_entries()
                .into_iter()
                .map(crate::engine_session::entry_value)
                .collect();
            let old = SaveReminder::new();
            old.on_input("s1", &all, "i1", true);
            let new = SaveReminder::new();
            new.on_input("s1", &persisted_count(&session, "s1"), "i1", true);
            assert_eq!(
                new.on_disposition("s1", "i1", true),
                old.on_disposition("s1", "i1", true)
            );
        }
    }

    #[test]
    fn the_last_save_is_read_back_from_commit_trailers() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        std::fs::create_dir_all(store.paths.repo.join("notes")).expect("notes");
        std::fs::write(
            store.paths.repo.join("notes/a.md"),
            "---\ndescription: a\n---\nbody\n",
        )
        .expect("note");
        store
            .commit_paths(
                &["notes/a.md".to_owned()],
                "memory: update notes/a.md\n\nGenerated-By: agent memory\nMemory-Session: s1\nMemory-Turn: 7",
            )
            .expect("commit");
        assert_eq!(last_save_turn(&store, "s1"), Some(7));
        assert_eq!(last_save_turn(&store, "s2"), None);
        assert_eq!(
            recorded_turn(
                "x\n\nOmo-Writer: memory-tool\nOmo-Session: old\nOmo-Turn: 4",
                "old"
            ),
            Some(4)
        );
        assert_eq!(
            recorded_turn(
                "x\n\nOmo-Writer: facts-extractor\nOmo-Session: old\nOmo-Turn: 4",
                "old"
            ),
            None
        );
        let config = every(3);
        let entries = vec![json!({"type": "custom", "customType": ACCEPTED_TURNS_ENTRY,
            "data": {"version": 1, "sessionId": "s1", "priorUserTurns": 8, "sessionBaselineTurns": 0}})];
        let reminder = SaveReminder::new();
        reminder.on_input("s1", &entries, "i9", true);
        assert!(reminder.due_line("s1", &entries, &store, &config).is_none());
    }
}
