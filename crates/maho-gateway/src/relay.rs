//! The chat relay (`docs/cleanroom/specs/tool-integrations.md` §9.5): a session binds itself to a
//! chat thread of an external connector, reports into a per-binding outbox the connector drains
//! and acknowledges, and receives the answers to its questions as gateway deliveries.

use crate::store::{
    Delivery, Mode, Sender, Store, json_files, now, open_locked, valid_id, write_atomic,
};
use crate::threads::{Outcome, ThreadEnv, fail, message_param, success, text_param, u64_param};
use crate::tools::ToolOutcome;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::PathBuf;

/// `thread_report` kinds (interface facts).
pub const REPORT_KINDS: [&str; 4] = ["milestone", "report", "question", "completion"];
/// `thread_report` request kinds (interface facts).
pub const REQUEST_KINDS: [&str; 5] = ["question", "select", "confirm", "input", "editor"];
/// Longest binding lifetime a caller may ask for (one year).
pub const MAX_TTL_SECONDS: u64 = 365 * 24 * 60 * 60;

/// A session's tie to one chat target.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Binding {
    pub binding_id: String,
    pub session_id: String,
    pub platform: String,
    pub account_id: String,
    pub chat_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
}

impl Binding {
    fn expired(&self) -> bool {
        self.expires_at.as_deref().is_some_and(|at| {
            at.parse::<jiff::Timestamp>()
                .is_ok_and(|at| at <= jiff::Timestamp::now())
        })
    }
}

/// One outbox row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxRow {
    pub cursor: u64,
    pub kind: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_token: Option<String>,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub posted_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_at: Option<String>,
}

fn bindings_dir(store: &Store) -> PathBuf {
    store.root().join("bindings")
}

fn outbox_path(store: &Store, binding_id: &str) -> PathBuf {
    store
        .root()
        .join("outbox")
        .join(format!("{binding_id}.jsonl"))
}

/// Holds the cross-process lock of one binding's outbox. The bound session (`thread_report`) and
/// the connector (`thread_outbox_ack`, `thread_answer`) rewrite the same file, so every
/// read-modify-write of it runs under this lock.
fn lock_outbox(store: &Store, binding_id: &str) -> Outcome<std::fs::File> {
    let mut path = outbox_path(store, binding_id).into_os_string();
    path.push(".lock");
    open_locked(std::path::Path::new(&path)).map_err(|error| {
        fail(
            "io",
            format!("cannot lock the outbox: {error}"),
            Value::Null,
        )
    })
}

fn all_bindings(store: &Store) -> Vec<Binding> {
    json_files(&bindings_dir(store))
        .into_iter()
        .filter_map(|path| serde_json::from_slice(&std::fs::read(path).ok()?).ok())
        .collect()
}

fn load_binding(store: &Store, binding_id: &str) -> Outcome<Binding> {
    let not_found = || fail("not_found", format!("no binding {binding_id}"), Value::Null);
    if !valid_id(binding_id) {
        return Err(not_found());
    }
    std::fs::read(bindings_dir(store).join(format!("{binding_id}.json")))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Binding>(&bytes).ok())
        .filter(|binding| !binding.expired())
        .ok_or_else(not_found)
}

fn read_outbox(store: &Store, binding_id: &str) -> Vec<OutboxRow> {
    std::fs::read_to_string(outbox_path(store, binding_id))
        .map(|text| {
            text.lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect()
        })
        .unwrap_or_default()
}

fn write_outbox(store: &Store, binding_id: &str, rows: &[OutboxRow]) -> Outcome<()> {
    let mut text = String::new();
    for row in rows {
        let line = serde_json::to_string(row)
            .map_err(|error| fail("io", error.to_string(), Value::Null))?;
        text.push_str(&line);
        text.push('\n');
    }
    write_atomic(&outbox_path(store, binding_id), text.as_bytes()).map_err(|error| {
        fail(
            "io",
            format!("cannot write the outbox: {error}"),
            Value::Null,
        )
    })
}

fn required<'a>(params: &'a Value, key: &str) -> Outcome<&'a str> {
    text_param(params, key).ok_or_else(|| {
        fail(
            "invalid_arguments",
            format!("`{key}` is required"),
            Value::Null,
        )
    })
}

fn binding_json(binding: &Binding) -> Value {
    serde_json::to_value(binding).unwrap_or(Value::Null)
}

/// `thread_bind`: creates or returns the caller's binding for one chat target.
pub(crate) fn bind(env: &ThreadEnv, params: &Value) -> Outcome<ToolOutcome> {
    let platform = required(params, "platform")?;
    let account_id = required(params, "account_id")?;
    let chat_id = required(params, "chat_id")?;
    let thread_id = text_param(params, "thread_id");
    let ttl = u64_param(params, "ttl_seconds", 1, MAX_TTL_SECONDS)?;
    if let Some(existing) = all_bindings(&env.store).into_iter().find(|binding| {
        binding.session_id == env.caller.session_id
            && binding.platform == platform
            && binding.account_id == account_id
            && binding.chat_id == chat_id
            && binding.thread_id.as_deref() == thread_id
            && !binding.expired()
    }) {
        return Ok(success(json!({
            "binding_id": existing.binding_id,
            "expires_at": existing.expires_at,
        })));
    }
    let expires_at = ttl.map(|seconds| {
        let ts = jiff::Timestamp::now()
            .checked_add(jiff::SignedDuration::from_secs(
                i64::try_from(seconds).unwrap_or(i64::MAX),
            ))
            .unwrap_or(jiff::Timestamp::MAX);
        format!("{ts:.3}")
    });
    let binding = Binding {
        binding_id: uuid::Uuid::new_v4().simple().to_string(),
        session_id: env.caller.session_id.clone(),
        platform: platform.to_owned(),
        account_id: account_id.to_owned(),
        chat_id: chat_id.to_owned(),
        thread_id: thread_id.map(str::to_owned),
        created_at: now(),
        expires_at,
    };
    let bytes = serde_json::to_vec_pretty(&binding)
        .map_err(|error| fail("io", error.to_string(), Value::Null))?;
    write_atomic(
        &bindings_dir(&env.store).join(format!("{}.json", binding.binding_id)),
        &bytes,
    )
    .map_err(|error| {
        fail(
            "io",
            format!("cannot write the binding: {error}"),
            Value::Null,
        )
    })?;
    Ok(success(json!({
        "binding_id": binding.binding_id,
        "expires_at": binding.expires_at,
    })))
}

fn caller_bindings(env: &ThreadEnv) -> Vec<Binding> {
    let mut bindings: Vec<Binding> = all_bindings(&env.store)
        .into_iter()
        .filter(|binding| binding.session_id == env.caller.session_id && !binding.expired())
        .collect();
    bindings.sort_by(|a, b| a.created_at.cmp(&b.created_at));
    bindings
}

/// `thread_bindings`: the caller's live bindings.
pub(crate) fn bindings(env: &ThreadEnv) -> Outcome<ToolOutcome> {
    let bindings: Vec<Value> = caller_bindings(env).iter().map(binding_json).collect();
    Ok(success(json!({"bindings": bindings})))
}

/// `thread_report`: appends a row to the outbox of a binding of the caller.
pub(crate) fn report(env: &ThreadEnv, params: &Value) -> Outcome<ToolOutcome> {
    let kind = required(params, "kind")?;
    if !REPORT_KINDS.contains(&kind) {
        return Err(fail(
            "invalid_arguments",
            format!("`kind` must be one of {}", REPORT_KINDS.join(", ")),
            Value::Null,
        ));
    }
    let text = message_param(params, "text")?;
    let request_kind = text_param(params, "request_kind");
    if request_kind.is_some_and(|request_kind| !REQUEST_KINDS.contains(&request_kind)) {
        return Err(fail(
            "invalid_arguments",
            format!("`request_kind` must be one of {}", REQUEST_KINDS.join(", ")),
            Value::Null,
        ));
    }
    let binding = match text_param(params, "binding_id") {
        Some(id) => {
            let binding = load_binding(&env.store, id)?;
            if binding.session_id != env.caller.session_id {
                return Err(fail(
                    "not_found",
                    format!("binding {id} does not belong to this session"),
                    Value::Null,
                ));
            }
            binding
        }
        None => {
            let mut mine = caller_bindings(env);
            match mine.len() {
                0 => {
                    return Err(fail(
                        "not_found",
                        "this session has no binding; call thread_bind first",
                        Value::Null,
                    ));
                }
                1 => mine.remove(0),
                _ => {
                    return Err(fail(
                        "ambiguous",
                        "this session has several bindings; pass binding_id",
                        json!({"candidates": mine.iter().map(binding_json).collect::<Vec<_>>()}),
                    ));
                }
            }
        }
    };
    let _outbox = lock_outbox(&env.store, &binding.binding_id)?;
    let mut rows = read_outbox(&env.store, &binding.binding_id);
    let cursor = rows.last().map_or(1, |row| row.cursor + 1);
    let reply_token = (kind == "question").then(|| uuid::Uuid::new_v4().simple().to_string());
    rows.push(OutboxRow {
        cursor,
        kind: kind.to_owned(),
        text: text.to_owned(),
        request_id: text_param(params, "request_id").map(str::to_owned),
        request_kind: request_kind.map(str::to_owned),
        reply_token: reply_token.clone(),
        created_at: now(),
        posted_at: None,
        provider_message_id: None,
        answered_at: None,
    });
    write_outbox(&env.store, &binding.binding_id, &rows)?;
    Ok(success(json!({
        "binding_id": binding.binding_id,
        "cursor": cursor,
        "reply_token": reply_token,
    })))
}

/// `thread_outbox`: rows after `after_cursor` that are not acknowledged yet.
pub(crate) fn outbox(env: &ThreadEnv, params: &Value) -> Outcome<ToolOutcome> {
    let binding = load_binding(&env.store, required(params, "binding_id")?)?;
    let after = u64_param(params, "after_cursor", 0, u64::MAX)?.unwrap_or(0);
    let limit = u64_param(params, "limit", 1, 500)?.unwrap_or(100);
    let rows: Vec<OutboxRow> = read_outbox(&env.store, &binding.binding_id)
        .into_iter()
        .filter(|row| row.cursor > after && row.posted_at.is_none())
        .take(usize::try_from(limit).unwrap_or(usize::MAX))
        .collect();
    let next_cursor = rows.last().map_or(after, |row| row.cursor);
    Ok(success(json!({
        "binding_id": binding.binding_id,
        "rows": rows,
        "next_cursor": next_cursor,
    })))
}

/// `thread_outbox_ack`: marks every row up to `cursor` as posted.
pub(crate) fn outbox_ack(env: &ThreadEnv, params: &Value) -> Outcome<ToolOutcome> {
    let binding = load_binding(&env.store, required(params, "binding_id")?)?;
    let cursor = u64_param(params, "cursor", 1, u64::MAX)?
        .ok_or_else(|| fail("invalid_arguments", "`cursor` is required", Value::Null))?;
    let provider_message_id = text_param(params, "provider_message_id");
    if provider_message_id.is_some_and(|id| id.chars().count() > 256) {
        return Err(fail(
            "invalid_arguments",
            "`provider_message_id` is longer than 256 characters",
            Value::Null,
        ));
    }
    let _outbox = lock_outbox(&env.store, &binding.binding_id)?;
    let mut rows = read_outbox(&env.store, &binding.binding_id);
    let posted_at = now();
    let mut acknowledged = 0_u64;
    for row in rows.iter_mut().filter(|row| row.cursor <= cursor) {
        if row.posted_at.is_none() {
            row.posted_at = Some(posted_at.clone());
            acknowledged += 1;
        }
        if row.cursor == cursor
            && let Some(id) = provider_message_id
        {
            row.provider_message_id = Some(id.to_owned());
        }
    }
    write_outbox(&env.store, &binding.binding_id, &rows)?;
    Ok(success(json!({
        "binding_id": binding.binding_id,
        "cursor": cursor,
        "acknowledged": acknowledged,
    })))
}

/// `thread_answer`: resolves the open question with `reply_token` by delivering `answer` to the
/// bound session; a used or unknown token is `not_found`.
pub(crate) fn answer(env: &ThreadEnv, params: &Value) -> Outcome<ToolOutcome> {
    let binding = load_binding(&env.store, required(params, "binding_id")?)?;
    let token = required(params, "reply_token")?;
    let answer = message_param(params, "answer")?;
    let _outbox = lock_outbox(&env.store, &binding.binding_id)?;
    let mut rows = read_outbox(&env.store, &binding.binding_id);
    let Some(row) = rows.iter_mut().find(|row| {
        row.kind == "question"
            && row.reply_token.as_deref() == Some(token)
            && row.answered_at.is_none()
    }) else {
        return Err(fail(
            "not_found",
            "no open question has this reply token",
            Value::Null,
        ));
    };
    row.answered_at = Some(now());
    let delivery = Delivery::new(
        answer,
        Sender::Connector {
            platform: binding.platform.clone(),
        },
        Mode::FollowUp,
        1,
    );
    env.store
        .deliver(&binding.session_id, &delivery)
        .map_err(|error| {
            fail(
                "io",
                format!("could not write the delivery: {error}"),
                Value::Null,
            )
        })?;
    write_outbox(&env.store, &binding.binding_id, &rows)?;
    Ok(success(json!({
        "binding_id": binding.binding_id,
        "thread": binding.session_id,
        "delivery_id": delivery.delivery_id,
    })))
}
