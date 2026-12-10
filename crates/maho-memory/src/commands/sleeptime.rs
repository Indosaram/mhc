//! `/sleeptime` (`docs/cleanroom/specs/memory-surface.md` §3.7): the effective scheduling settings
//! of the bound identity, from config only.
use serde_json::Value;

use super::Reply;

/// The keys shown, relative to `memory.`, grouped by their first segment.
pub const KEYS: [&str; 27] = [
    "reflection.enabled",
    "reflection.trigger.step_count",
    "reflection.trigger.on_compaction",
    "reflection.merge",
    "reflection.category",
    "reflection.timeout_minutes",
    "reflection.sandbox",
    "reflection.max_concurrent_runs",
    "nudge.enabled",
    "nudge.every_user_turns",
    "facts.enabled",
    "facts.debounce_settles",
    "dream.enabled",
    "dream.idle_minutes",
    "dream.min_hours_between",
    "dream.shutdown_launch",
    "dream.auto_select_max",
    "dream.auto_select_max_chars",
    "people.enabled",
    "people.max_entries",
    "people.max_entry_chars",
    "agreements.enabled",
    "agreements.needs_human_threshold",
    "agreements.max_items",
    "recall.enabled",
    "recall.max_items",
    "soul.edit_notice",
];

const OVERRIDE_MARKER: &str = "(agent override)";

fn pointer(key: &str) -> String {
    format!("/{}", key.replace('.', "/"))
}

/// The schema defaults of the `memory` section.
fn schema_defaults() -> Value {
    let mut document = serde_json::json!({ "memory": {} });
    let _issues = maho_config::schema::validate(&mut document, maho_config::schema::Mode::Full);
    document.get("memory").cloned().unwrap_or(Value::Null)
}

fn render(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "(unset)".to_owned(),
        other => other.to_string(),
    }
}

/// The `/sleeptime` text for `identity` under config `view`.
pub fn sleeptime(view: &Value, identity: &str) -> Reply {
    let defaults = schema_defaults();
    let base = view.get("memory").cloned().unwrap_or(Value::Null);
    let overlay = base
        .get("agents")
        .and_then(|agents| agents.get(identity))
        .cloned()
        .unwrap_or(Value::Null);
    let mut lines = vec![format!("Memory scheduling for {identity}")];
    let mut group = "";
    for key in KEYS {
        let section = key.split('.').next().unwrap_or(key);
        if section != group {
            group = section;
            lines.push(String::new());
            lines.push(format!("[{section}]"));
        }
        let path = pointer(key);
        let line = match overlay.pointer(&path) {
            Some(value) => format!("{key}: {} {OVERRIDE_MARKER}", render(value)),
            None => format!(
                "{key}: {}",
                render(
                    base.pointer(&path)
                        .or_else(|| defaults.pointer(&path))
                        .unwrap_or(&Value::Null)
                )
            ),
        };
        lines.push(line);
    }
    Reply::info(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_agent_override_is_marked_and_defaults_are_not() {
        let view = json!({"memory": {"agents": {"proj-12345678": {"reflection": {"trigger": {"step_count": 5}}}}}});
        let text = sleeptime(&view, "proj-12345678").text;
        let line = |key: &str| {
            text.lines()
                .find(|line| line.starts_with(&format!("{key}:")))
                .expect("line")
                .to_owned()
        };
        assert_eq!(
            line("reflection.trigger.step_count"),
            format!("reflection.trigger.step_count: 5 {OVERRIDE_MARKER}")
        );
        assert_eq!(
            line("reflection.trigger.on_compaction"),
            "reflection.trigger.on_compaction: true"
        );
        assert_eq!(line("nudge.every_user_turns"), "nudge.every_user_turns: 10");
        for key in KEYS {
            assert!(text.contains(&format!("{key}:")), "{key}");
        }
    }
}
