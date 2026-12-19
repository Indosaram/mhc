//! Port of senpi `packages/coding-agent/src/core/session-brief.ts`.
//!
//! The session's first user message (its brief), which every compaction keeps verbatim
//! (oh-my-openagent#9570). A compaction whose kept window starts after the brief stores it on the
//! entry as `firstUserMessage: { entryId, message }`, so the brief survives every later compaction,
//! file trim, and reopen without depending on the summarizer.

use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq)]
pub struct SessionBrief {
    /// Id of the message entry the brief was first written as.
    pub entry_id: String,
    pub message: Value,
}

impl SessionBrief {
    /// The brief a compaction entry stores; session files are unvalidated, so a malformed field reads as none.
    pub fn of_compaction(entry: &Value) -> Option<Self> {
        if !compaction_pins_brief(entry) {
            return None;
        }
        let stored = &entry["firstUserMessage"];
        Some(Self {
            entry_id: stored["entryId"].as_str()?.to_owned(),
            message: stored["message"].clone(),
        })
    }

    pub fn to_value(&self) -> Value {
        json!({ "entryId": self.entry_id, "message": self.message })
    }
}

/// Whether a compaction entry pins a first user message `SessionBrief::of_compaction` reads, without
/// cloning it: the transcript replay counts the messages an entry projects from this.
pub fn compaction_pins_brief(entry: &Value) -> bool {
    entry.get("firstUserMessage").is_some_and(|stored| {
        stored.get("message").is_some_and(Value::is_object)
            && stored.get("entryId").is_some_and(Value::is_string)
    })
}

#[derive(Debug, Clone)]
pub struct LocatedSessionBrief<'a> {
    pub brief: SessionBrief,
    /// The compaction entry that pins the brief, or the brief's own message entry.
    pub holder: &'a Value,
}

impl LocatedSessionBrief<'_> {
    pub fn holder_is_message(&self) -> bool {
        self.holder.get("type").and_then(Value::as_str) == Some("message")
    }

    pub fn holder_id(&self) -> Option<&str> {
        self.holder.get("id").and_then(Value::as_str)
    }
}

/// Locate the brief in a session projection (the compaction-aware context entries of a path, the
/// newest compaction first): the first user message the model still sees, either that compaction's
/// pin or a message entry's own. It is read from the projection, never the raw path, so a message
/// the projection leaves out is never pinned back into context. Only the head compaction of a
/// projection contributes messages, so only its pin counts.
pub fn find_session_brief<'a>(entries: &[&'a Value]) -> Option<LocatedSessionBrief<'a>> {
    for (index, entry) in entries.iter().copied().enumerate() {
        match entry.get("type").and_then(Value::as_str) {
            Some("compaction") if index == 0 => {
                if let Some(brief) = SessionBrief::of_compaction(entry) {
                    return Some(LocatedSessionBrief {
                        brief,
                        holder: entry,
                    });
                }
            }
            Some("message") => {
                let Some(message) = entry
                    .get("message")
                    .filter(|message| message.get("role").and_then(Value::as_str) == Some("user"))
                else {
                    continue;
                };
                return Some(LocatedSessionBrief {
                    brief: SessionBrief {
                        entry_id: entry
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        message: message.clone(),
                    },
                    holder: entry,
                });
            }
            _ => {}
        }
    }
    None
}

/// senpi `_briefBeforeKeptWindow` over a branch path: the brief a compaction keeping
/// `first_kept_entry_id` onward must pin, the one an earlier compaction pinned or the first user
/// message when the new kept window starts after it. `None` when the kept window still holds it.
pub fn brief_before_kept_window<'a>(
    path: &[&'a Value],
    first_kept_entry_id: &str,
) -> Option<LocatedSessionBrief<'a>> {
    let projection = crate::session_manager::context_entry_refs(path.to_vec());
    let located = find_session_brief(&projection)?;
    if located.holder_is_message() {
        let position = |id: Option<&str>| {
            path.iter()
                .position(|entry| id.is_some() && entry.get("id").and_then(Value::as_str) == id)
        };
        if let Some(kept_index) = position(Some(first_kept_entry_id))
            && position(located.holder_id()).is_some_and(|index| index >= kept_index)
        {
            return None;
        }
    }
    Some(located)
}

/// The `firstUserMessage` field the compaction `brief_before_kept_window` describes would store, for
/// a synthetic preview entry that measures a compaction's context over a materialized branch.
// DIVERGENCE(senpi resume-slice.ts, agent-session.ts): upstream previews omit the pin, so their
// estimate falls short of the appended entry's context by the brief; the port's previews carry it.
pub fn pinned_brief_field(path: &[Value], first_kept_entry_id: &str) -> Option<Value> {
    let refs: Vec<&Value> = path.iter().collect();
    brief_before_kept_window(&refs, first_kept_entry_id).map(|located| located.brief.to_value())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_head_compaction_pin_wins_over_a_later_user_message() {
        let compaction = json!({"type": "compaction", "id": "c", "summary": "s", "firstKeptEntryId": "k", "tokensBefore": 1,
            "firstUserMessage": {"entryId": "a", "message": {"role": "user", "content": "brief"}}});
        let kept =
            json!({"type": "message", "id": "k", "message": {"role": "user", "content": "later"}});
        let located = find_session_brief(&[&compaction, &kept]).expect("brief");
        assert_eq!(located.brief.entry_id, "a");
        assert_eq!(located.brief.message["content"], "brief");
        assert!(!located.holder_is_message());

        let unpinned = json!({"type": "compaction", "id": "c", "summary": "s", "firstKeptEntryId": "k", "tokensBefore": 1});
        let located = find_session_brief(&[&unpinned, &kept]).expect("brief");
        assert_eq!(located.holder_id(), Some("k"));
    }
}
