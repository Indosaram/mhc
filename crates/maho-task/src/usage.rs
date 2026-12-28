//! Spend, turns, tool calls and the current activity of a child run, read incrementally from the
//! child's own session file, and the subagent spend of a session tree
//! (`docs/cleanroom/specs/task-integration.md` §2).
use crate::record::{StateDir, TaskRecord, default_state_root};
use crate::steering::session_file;
use serde_json::Value;
use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How often a running child's session file is re-read (and the slowest live-progress rate).
pub const REFRESH_INTERVAL: Duration = Duration::from_millis(500);
/// Longest `activity` line, in characters.
pub const ACTIVITY_MAX_CHARS: usize = 80;

/// Counters of one run.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RunUsage {
    pub cost_usd: f64,
    pub turns: u32,
    pub tool_calls: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
}

/// Reads one run of a child session: only entries appended after the tracker was created count
/// for the run, and every read continues at the byte where the previous one stopped.
#[derive(Debug)]
pub struct UsageTracker {
    sessions_dir: PathBuf,
    session_id: String,
    path: Option<PathBuf>,
    offset: u64,
    /// Bytes of a line the child has not finished writing yet.
    partial: Vec<u8>,
    /// Spend of the earlier runs of the task.
    base_cost: f64,
    run: RunUsage,
    /// Tool calls without a result yet: (call id, description).
    open_calls: Vec<(String, String)>,
    last_text: Option<String>,
}

impl UsageTracker {
    /// A tracker for the run that starts now; `base_cost` is the spend of the earlier runs.
    pub fn start(sessions_dir: &Path, session_id: &str, base_cost: f64) -> Self {
        let path = session_file(sessions_dir, session_id);
        let offset = path
            .as_deref()
            .and_then(|path| std::fs::metadata(path).ok())
            .map_or(0, |meta| meta.len());
        Self {
            sessions_dir: sessions_dir.to_path_buf(),
            session_id: session_id.to_owned(),
            path,
            offset,
            partial: Vec::new(),
            base_cost,
            run: RunUsage::default(),
            open_calls: Vec::new(),
            last_text: None,
        }
    }

    pub fn run(&self) -> &RunUsage {
        &self.run
    }

    /// Reads what the child appended since the last call; returns whether anything was counted.
    pub fn poll(&mut self) -> bool {
        if self.path.is_none() {
            self.path = session_file(&self.sessions_dir, &self.session_id);
        }
        let Some(path) = self.path.clone() else {
            return false;
        };
        let Ok(mut file) = std::fs::File::open(&path) else {
            return false;
        };
        if file.seek(SeekFrom::Start(self.offset)).is_err() {
            return false;
        }
        let mut bytes = Vec::new();
        let Ok(read) = file.read_to_end(&mut bytes) else {
            return false;
        };
        if read == 0 {
            return false;
        }
        self.offset += read as u64;
        self.partial.extend_from_slice(&bytes);
        let mut changed = false;
        while let Some(end) = self.partial.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.partial.drain(..=end).collect();
            if let Ok(entry) = serde_json::from_slice::<Value>(&line) {
                changed |= self.count(&entry);
            }
        }
        changed
    }

    fn count(&mut self, entry: &Value) -> bool {
        if entry.get("type").and_then(Value::as_str) != Some("message") {
            return false;
        }
        let Some(message) = entry.get("message") else {
            return false;
        };
        match message.get("role").and_then(Value::as_str) {
            Some("assistant") => {
                self.run.turns += 1;
                if let Some(usage) = message.get("usage") {
                    let number = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
                    self.run.input_tokens += number("input");
                    self.run.output_tokens += number("output");
                    self.run.cache_read_tokens += number("cacheRead");
                    self.run.cost_usd += usage
                        .get("cost")
                        .and_then(|cost| cost.get("total"))
                        .and_then(Value::as_f64)
                        .filter(|cost| cost.is_finite() && *cost > 0.0)
                        .unwrap_or(0.0);
                }
                let mut text = String::new();
                for part in message
                    .get("content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    match part.get("type").and_then(Value::as_str) {
                        Some("toolCall") => {
                            self.run.tool_calls += 1;
                            let name = part.get("name").and_then(Value::as_str).unwrap_or("tool");
                            let id = part.get("id").and_then(Value::as_str).unwrap_or_default();
                            self.open_calls
                                .push((id.to_owned(), describe_call(name, part.get("arguments"))));
                        }
                        Some("text") => {
                            if let Some(chunk) = part.get("text").and_then(Value::as_str) {
                                text.push_str(chunk);
                                text.push('\n');
                            }
                        }
                        _ => {}
                    }
                }
                if let Some(line) = text.lines().map(str::trim).rfind(|line| !line.is_empty()) {
                    self.last_text = Some(line.to_owned());
                }
                true
            }
            Some("toolResult") => {
                let id = message
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let before = self.open_calls.len();
                self.open_calls.retain(|(call, _)| call != id);
                before != self.open_calls.len()
            }
            _ => false,
        }
    }

    /// The running tool call, else the last line of the last assistant text.
    pub fn activity(&self) -> Option<String> {
        self.open_calls
            .last()
            .map(|(_, description)| description.clone())
            .or_else(|| self.last_text.clone())
            .map(|text| truncate_chars(&text, ACTIVITY_MAX_CHARS))
    }

    /// Writes the counters into `record` (spend over every run, the rest for this run); leaves it
    /// alone while the child session file has not appeared.
    pub fn apply(&self, record: &mut TaskRecord) {
        if self.path.is_none() {
            return;
        }
        let total = self.base_cost + self.run.cost_usd;
        if total > 0.0 || record.cost_usd.is_some() {
            record.cost_usd = Some(total);
        }
        record.turns = Some(self.run.turns);
        record.tool_calls = Some(self.run.tool_calls);
        record.input_tokens = (self.run.input_tokens > 0).then_some(self.run.input_tokens);
        record.output_tokens = (self.run.output_tokens > 0).then_some(self.run.output_tokens);
        record.cache_read_tokens =
            (self.run.cache_read_tokens > 0).then_some(self.run.cache_read_tokens);
        record.activity = self.activity();
    }
}

/// `<tool> <short argument>` on one line.
fn describe_call(name: &str, arguments: Option<&Value>) -> String {
    const KEYS: &[&str] = &[
        "command",
        "path",
        "file_path",
        "pattern",
        "url",
        "query",
        "task",
        "id",
        "to",
    ];
    let argument = arguments.and_then(|arguments| {
        KEYS.iter()
            .find_map(|key| arguments.get(*key).and_then(Value::as_str))
            .or_else(|| arguments.as_object()?.values().find_map(Value::as_str))
    });
    match argument.map(one_line).filter(|text| !text.is_empty()) {
        Some(argument) => format!("{name} {argument}"),
        None => name.to_owned(),
    }
}

/// The first non-empty line with runs of whitespace collapsed.
pub fn one_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// `text` cut to at most `max` characters, the last one an ellipsis when it was cut.
pub fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Spend of every task in the tree rooted at `root_session`: the tasks in `own_state` and, through
/// each task's child session, the state directories of its descendants under
/// `<agent dir>/tasks/`. Running tasks contribute their partial spend.
pub fn subagent_spend(agent_dir: &Path, own_state: &Path, root_session: &str) -> f64 {
    let mut queue = vec![own_state.to_path_buf()];
    let mut seen_dirs: HashSet<PathBuf> = HashSet::new();
    let mut seen_tasks: HashSet<(String, String)> = HashSet::new();
    let mut total = 0.0;
    while let Some(dir) = queue.pop() {
        if !seen_dirs.insert(dir.clone()) {
            continue;
        }
        for record in StateDir::new(&dir).load_all() {
            if record.root_session.as_deref() != Some(root_session) {
                continue;
            }
            if !seen_tasks.insert((record.id.clone(), record.session_id.clone())) {
                continue;
            }
            total += record
                .cost_usd
                .filter(|cost| cost.is_finite() && *cost > 0.0)
                .unwrap_or(0.0);
            queue.push(default_state_root(agent_dir, &record.session_id));
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::sample;
    use serde_json::json;

    fn assistant(cost: f64, content: Value) -> String {
        json!({"type": "message", "id": "a", "parentId": null, "timestamp": "t",
            "message": {"role": "assistant", "content": content, "stopReason": "stop",
                "usage": {"input": 10, "output": 5, "cacheRead": 0, "cacheWrite": 0,
                    "totalTokens": 15, "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0,
                        "cacheWrite": 0.0, "total": cost}}}})
        .to_string()
    }

    fn tool_result(id: &str) -> String {
        json!({"type": "message", "id": "r", "parentId": "a", "timestamp": "t",
            "message": {"role": "toolResult", "toolCallId": id, "content": []}})
        .to_string()
    }

    fn append(path: &Path, lines: &[String]) {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .expect("open");
        for line in lines {
            writeln!(file, "{line}").expect("write");
        }
    }

    /// §2.4 test 1: two assistant messages costing 0.10 and 0.05.
    #[test]
    fn given_two_assistant_messages_when_the_run_settles_then_spend_and_turns_are_recorded() {
        let dir = tempfile::tempdir().expect("tmp");
        let mut tracker = UsageTracker::start(dir.path(), "sid", 0.0);
        let file = dir.path().join("2026-01-01_sid.jsonl");
        append(
            &file,
            &[
                json!({"type": "session", "id": "sid"}).to_string(),
                assistant(0.10, json!([{"type": "text", "text": "looking"}])),
                assistant(0.05, json!([{"type": "text", "text": "done\nall good"}])),
            ],
        );
        assert!(tracker.poll());
        let mut record = sample("T");
        tracker.apply(&mut record);
        // The run settled: the manager clears the activity.
        record.activity = None;
        assert!((record.cost_usd.expect("cost") - 0.15).abs() < 1e-9);
        assert_eq!(record.turns, Some(2));
        assert_eq!(record.input_tokens, Some(20));
        let stored = serde_json::to_value(&record).expect("json");
        assert!(stored.get("activity").is_none(), "{stored}");
        assert!(!tracker.poll(), "nothing new to read");
    }

    /// §2.4 test 2: a resumed run adds its spend; turns count only the new run.
    #[test]
    fn given_a_resumed_task_when_the_second_run_costs_more_then_spend_accumulates() {
        let dir = tempfile::tempdir().expect("tmp");
        let file = dir.path().join("sid.jsonl");
        append(
            &file,
            &[assistant(0.10, json!([])), assistant(0.05, json!([]))],
        );
        let mut tracker = UsageTracker::start(dir.path(), "sid", 0.15);
        append(&file, &[assistant(0.02, json!([]))]);
        assert!(tracker.poll());
        let mut record = sample("T");
        record.cost_usd = Some(0.15);
        tracker.apply(&mut record);
        assert!((record.cost_usd.expect("cost") - 0.17).abs() < 1e-9);
        assert_eq!(record.turns, Some(1));
    }

    /// §2.4 test 5: a running `bash` call is the activity.
    #[test]
    fn given_a_running_bash_call_then_activity_names_it_within_80_characters() {
        let dir = tempfile::tempdir().expect("tmp");
        let mut tracker = UsageTracker::start(dir.path(), "sid", 0.0);
        let file = dir.path().join("sid.jsonl");
        let long = "x".repeat(200);
        append(
            &file,
            &[assistant(
                0.0,
                json!([{"type": "toolCall", "id": "c1", "name": "bash",
                    "arguments": {"command": format!("cargo test {long}")}}]),
            )],
        );
        assert!(tracker.poll());
        let activity = tracker.activity().expect("activity");
        assert!(activity.starts_with("bash cargo test"), "{activity}");
        assert!(activity.chars().count() <= ACTIVITY_MAX_CHARS);
        assert_eq!(tracker.run().tool_calls, 1);
        let mut record = sample("T");
        tracker.apply(&mut record);
        assert_eq!(record.cost_usd, None, "no spend known");
        append(&file, &[tool_result("c1")]);
        assert!(tracker.poll());
        assert_eq!(tracker.activity(), None);
    }

    #[test]
    fn given_a_line_written_in_two_parts_then_it_is_counted_once_complete() {
        use std::io::Write;
        let dir = tempfile::tempdir().expect("tmp");
        let mut tracker = UsageTracker::start(dir.path(), "sid", 0.0);
        let file = dir.path().join("sid.jsonl");
        let line = assistant(0.01, json!([]));
        let (head, tail) = line.split_at(line.len() / 2);
        std::fs::write(&file, head).expect("write");
        assert!(!tracker.poll());
        let mut handle = std::fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .expect("open");
        writeln!(handle, "{tail}").expect("write");
        assert!(tracker.poll());
        assert_eq!(tracker.run().turns, 1);
    }

    /// §2.4 test 3: only tasks of this root count, grandchildren included.
    #[test]
    fn given_tasks_of_two_roots_then_the_spend_sums_this_root_only() {
        let dir = tempfile::tempdir().expect("tmp");
        let agent_dir = dir.path();
        let own = default_state_root(agent_dir, "P");
        let mut child = sample("A");
        child.session_id = "child-a".into();
        child.root_session = Some("P".into());
        child.cost_usd = Some(0.15);
        StateDir::new(&own).save(&child).expect("save");
        let mut grandchild = sample("B");
        grandchild.session_id = "grand-b".into();
        grandchild.root_session = Some("P".into());
        grandchild.cost_usd = Some(0.30);
        StateDir::new(default_state_root(agent_dir, "child-a"))
            .save(&grandchild)
            .expect("save");
        let mut foreign = sample("C");
        foreign.root_session = Some("Q".into());
        foreign.cost_usd = Some(9.0);
        StateDir::new(&own).save(&foreign).expect("save");
        let total = subagent_spend(agent_dir, &own, "P");
        assert!((total - 0.45).abs() < 1e-9, "{total}");
        let empty = subagent_spend(agent_dir, &default_state_root(agent_dir, "none"), "P");
        assert!(empty.abs() < 1e-9, "{empty}");
    }
}
