//! Labels, descriptions and parameter schemas of the `thread_*` tools. Tool and parameter names
//! and enums are interface facts (`docs/cleanroom/specs/tool-integrations.md` §9.3-§9.5).

use serde_json::{Value, json};

fn object(properties: Value, required: &[&str]) -> Value {
    json!({"type": "object", "properties": properties, "required": required})
}

fn with_common(mut properties: Value, scoped: bool) -> Value {
    if let Value::Object(map) = &mut properties {
        map.insert(
            "idempotency_key".into(),
            json!({"type": "string", "description": "Repeat-safe key: the same key from this session within 10 minutes returns the first result without acting again"}),
        );
        if scoped {
            map.insert(
                "all_scope".into(),
                json!({"type": "boolean", "description": "Look at every session on this machine, not only those of this workspace"}),
            );
        }
    }
    properties
}

const THREAD: &str = "Target session: id, unique id prefix (4+ characters), alias or name";

/// `(label, description, parameters)` of thread tool `name`.
pub fn tool_spec(name: &str) -> (&'static str, &'static str, Value) {
    match name {
        "thread_list" => (
            "Threads",
            "List the mhc sessions of this workspace (all_scope: every session on this machine) with their status (running, idle, inactive, archived); archived sessions only when `state` asks for them.",
            object(
                with_common(
                    json!({"state": {"type": "array", "minItems": 1, "items": {"type": "string", "enum": ["running", "idle", "inactive", "archived"]}}}),
                    true,
                ),
                &[],
            ),
        ),
        "thread_read" => (
            "Read thread",
            "Read another session's transcript (user and assistant text, tool-call summaries) after `cursor`, or its tail. Pass the returned cursor back to read only what is new; `wait_ms` waits for new output or the end of its turn.",
            object(
                with_common(
                    json!({
                        "thread": {"type": "string", "description": THREAD},
                        "cursor": {"type": "string"},
                        "max_bytes": {"type": "integer", "minimum": 1, "maximum": 1_048_576},
                        "wait_ms": {"type": "integer", "minimum": 0, "maximum": 600_000}
                    }),
                    true,
                ),
                &["thread"],
            ),
        ),
        "thread_send" => (
            "Send to thread",
            "Send a message to another running session. `auto` delivery steers a running session and queues a follow-up for an idle one.",
            object(
                with_common(
                    json!({
                        "thread": {"type": "string", "description": THREAD},
                        "message": {"type": "string", "maxLength": 32_768},
                        "delivery": {"type": "string", "enum": ["auto", "steer", "follow_up"]},
                        "expected_turn_id": {"type": "string"},
                        "summary": {"type": "string", "maxLength": 200},
                        "collapse_key": {"type": "string", "minLength": 1, "maxLength": 200}
                    }),
                    true,
                ),
                &["thread", "message"],
            ),
        ),
        "thread_interrupt" => (
            "Interrupt thread",
            "Abort the running turn of another session (only that turn when `turn_id` is given).",
            object(
                with_common(
                    json!({"thread": {"type": "string", "description": THREAD}, "turn_id": {"type": "string"}}),
                    true,
                ),
                &["thread"],
            ),
        ),
        "thread_close" => (
            "Close thread",
            "End a session (default: this one). Refuses while it has unread messages unless `force`; `graceful` waits for its running turn to end first.",
            object(
                with_common(
                    json!({
                        "thread": {"type": "string", "description": THREAD},
                        "force": {"type": "boolean"},
                        "graceful": {"type": "boolean"},
                        "wait_ms": {"type": "integer", "minimum": 1, "maximum": 600_000}
                    }),
                    true,
                ),
                &[],
            ),
        ),
        "thread_handoff" => (
            "Hand off",
            "Move the current request to an existing session that has the context (reopening it when it is no longer running), then stop working on it here.",
            object(
                with_common(
                    json!({
                        "thread": {"type": "string", "description": THREAD},
                        "message": {"type": "string", "maxLength": 32_768},
                        "match": {"type": "string", "enum": ["exact", "fuzzy"]},
                        "expected_turn_id": {"type": "string"},
                        "summary": {"type": "string", "maxLength": 200}
                    }),
                    true,
                ),
                &["thread", "message"],
            ),
        ),
        "thread_rename" => (
            "Rename thread",
            "Set the name and/or alias of a session (default: this one).",
            object(
                with_common(
                    json!({
                        "thread": {"type": "string", "description": THREAD},
                        "name": {"type": "string", "minLength": 1, "maxLength": 200},
                        "alias": {"type": "string", "minLength": 1, "maxLength": 64, "pattern": "^[A-Za-z0-9_.-]+$"}
                    }),
                    true,
                ),
                &[],
            ),
        ),
        "thread_set_model" => (
            "Set thread model",
            "Switch another session's model at its next idle point.",
            object(
                with_common(
                    json!({
                        "thread": {"type": "string", "description": THREAD},
                        "model": {"type": "string", "minLength": 1},
                        "provider": {"type": "string"}
                    }),
                    true,
                ),
                &["thread", "model"],
            ),
        ),
        "thread_set_reasoning" => (
            "Set thread reasoning",
            "Set another session's thinking level for the session or its next turn only.",
            object(
                with_common(
                    json!({
                        "thread": {"type": "string", "description": THREAD},
                        "level": {"type": "string", "enum": ["off", "minimal", "low", "medium", "high", "xhigh", "max"]},
                        "scope": {"type": "string", "enum": ["session", "turn"]}
                    }),
                    true,
                ),
                &["thread", "level"],
            ),
        ),
        "thread_archive" => (
            "Archive thread",
            "Archive a session (hidden from thread_list unless asked for) or, with archived: false, restore it.",
            object(
                with_common(
                    json!({"thread": {"type": "string", "description": THREAD}, "archived": {"type": "boolean"}}),
                    true,
                ),
                &["thread"],
            ),
        ),
        "thread_create" => (
            "Create thread",
            "Start a new long-lived mhc session (in a terminal pane when one can be opened, otherwise headless), optionally in a new git worktree, with `message` as its first prompt.",
            object(
                with_common(
                    json!({
                        "message": {"type": "string", "maxLength": 32_768},
                        "name": {"type": "string", "minLength": 1, "maxLength": 200},
                        "alias": {"type": "string", "minLength": 1, "maxLength": 64, "pattern": "^[A-Za-z0-9_.-]+$"},
                        "cwd": {"type": "string"},
                        "worktree": {
                            "type": "object",
                            "properties": {"branch": {"type": "string"}, "base": {"type": "string"}},
                            "required": ["branch"]
                        }
                    }),
                    false,
                ),
                &[],
            ),
        ),
        "thread_bind" => (
            "Bind chat",
            "Bind this session to a chat thread of an external connector (creates the binding or returns the existing one).",
            object(
                json!({
                    "platform": {"type": "string"},
                    "account_id": {"type": "string"},
                    "chat_id": {"type": "string"},
                    "thread_id": {"type": "string"},
                    "ttl_seconds": {"type": "integer", "minimum": 1}
                }),
                &["platform", "account_id", "chat_id"],
            ),
        ),
        "thread_bindings" => (
            "Chat bindings",
            "List this session's live chat bindings.",
            object(json!({}), &[]),
        ),
        "thread_report" => (
            "Report to chat",
            "Post a milestone, report, question or completion to a chat binding's outbox; questions get a reply token.",
            object(
                with_common(
                    json!({
                        "kind": {"type": "string", "enum": ["milestone", "report", "question", "completion"]},
                        "text": {"type": "string", "maxLength": 32_768},
                        "binding_id": {"type": "string"},
                        "request_id": {"type": "string"},
                        "request_kind": {"type": "string", "enum": ["question", "select", "confirm", "input", "editor"]}
                    }),
                    false,
                ),
                &["kind", "text"],
            ),
        ),
        "thread_outbox" => (
            "Chat outbox",
            "Read a binding's outbox rows after `after_cursor` that are not acknowledged yet.",
            object(
                with_common(
                    json!({
                        "binding_id": {"type": "string"},
                        "after_cursor": {"type": "integer", "minimum": 0},
                        "limit": {"type": "integer", "minimum": 1, "maximum": 500}
                    }),
                    false,
                ),
                &["binding_id"],
            ),
        ),
        "thread_outbox_ack" => (
            "Acknowledge outbox",
            "Mark a binding's outbox rows up to `cursor` as posted.",
            object(
                with_common(
                    json!({
                        "binding_id": {"type": "string"},
                        "cursor": {"type": "integer", "minimum": 1},
                        "provider_message_id": {"type": "string", "minLength": 1, "maxLength": 256}
                    }),
                    false,
                ),
                &["binding_id", "cursor"],
            ),
        ),
        "thread_answer" => (
            "Answer question",
            "Answer the open question with `reply_token`: the answer is delivered to the bound session.",
            object(
                with_common(
                    json!({
                        "binding_id": {"type": "string"},
                        "reply_token": {"type": "string"},
                        "answer": {"type": "string", "maxLength": 32_768}
                    }),
                    false,
                ),
                &["binding_id", "reply_token", "answer"],
            ),
        ),
        _ => ("Thread", "Thread tool", object(json!({}), &[])),
    }
}
