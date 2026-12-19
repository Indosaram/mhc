//! Port of senpi packages/ai/src/api/openai-responses-unissued-reasoning.ts.
//!
//! A replayed reasoning item's `encrypted_content` is bound to the caller (account or key) it was
//! issued to (senpi#1836). Same-model replay sends it back verbatim, so once a request is served as
//! another caller every later request fails with "reasoning encrypted_content was not issued to
//! this caller" and the session is stuck. Removing only `encrypted_content` still fails while the
//! item `id` remains, so recovery drops the whole reasoning item.
//!
//! Only the items replayed by the rejected request are dropped, and they stay dropped for the rest
//! of the session on that route; reasoning issued later (to the current caller) keeps replaying.
//! The local transcript is untouched.

use std::collections::HashSet;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use serde_json::{Map, Value};

use crate::session_resources::register_session_resource_cleanup;

const UNISSUED_REASONING: &str = "encrypted_content was not issued to this caller";

/// `{session_id}\0{base_url}\0{model_id}\0{reasoning_item_id}`.
static UNISSUED_REASONING_ITEMS: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

static UNISSUED_REASONING_CLEANUP: LazyLock<()> = LazyLock::new(|| {
    let _ = register_session_resource_cleanup(Arc::new(|session_id: Option<&str>| {
        let mut items = unissued_reasoning_items();
        match session_id {
            None => items.clear(),
            Some(session_id) => {
                let prefix = format!("{session_id}\u{0}");
                items.retain(|key| !key.starts_with(&prefix));
            }
        }
        Ok(())
    }));
});

fn unissued_reasoning_items() -> MutexGuard<'static, HashSet<String>> {
    UNISSUED_REASONING_ITEMS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn is_unissued_reasoning_error(status: Option<u16>, message: &str) -> bool {
    message.to_lowercase().contains(UNISSUED_REASONING) && status.is_none_or(|status| status == 400)
}

fn reasoning_item_id(item: &Value) -> Option<&str> {
    (item.get("type").and_then(Value::as_str) == Some("reasoning"))
        .then(|| item.get("id").and_then(Value::as_str))
        .flatten()
}

pub struct UnissuedReasoningReplay {
    dropped: HashSet<String>,
    prefix: Option<String>,
}

impl UnissuedReasoningReplay {
    pub fn new(base_url: &str, model_id: &str, session_id: Option<&str>) -> Self {
        LazyLock::force(&UNISSUED_REASONING_CLEANUP);
        let prefix =
            session_id.map(|session_id| format!("{session_id}\u{0}{base_url}\u{0}{model_id}\u{0}"));
        let dropped = prefix
            .as_deref()
            .map(|prefix| {
                unissued_reasoning_items()
                    .iter()
                    .filter_map(|key| key.strip_prefix(prefix).map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        Self { dropped, prefix }
    }

    /// The payload without the reasoning items this session already saw rejected on this route.
    pub fn strip(&self, mut params: Map<String, Value>) -> Map<String, Value> {
        if self.dropped.is_empty() {
            return params;
        }
        if let Some(input) = params.get_mut("input").and_then(Value::as_array_mut) {
            input
                .retain(|item| reasoning_item_id(item).is_none_or(|id| !self.dropped.contains(id)));
        }
        params
    }

    /// True when the failure is the caller-binding rejection and `params` replayed reasoning not
    /// yet dropped.
    pub fn learn_from(
        &mut self,
        status: Option<u16>,
        message: &str,
        params: &Map<String, Value>,
    ) -> bool {
        if !is_unissued_reasoning_error(status, message) {
            return false;
        }
        let Some(input) = params.get("input").and_then(Value::as_array) else {
            return false;
        };
        let mut learned = false;
        for id in input.iter().filter_map(reasoning_item_id) {
            if !self.dropped.insert(id.to_owned()) {
                continue;
            }
            if let Some(prefix) = &self.prefix {
                unissued_reasoning_items().insert(format!("{prefix}{id}"));
            }
            learned = true;
        }
        learned
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const REJECTION: &str = "{\"error\":{\"message\":\"The reasoning encrypted_content was not issued to this caller.\",\"type\":\"invalid_request_error\"}}";

    fn params(ids: &[&str]) -> Map<String, Value> {
        let mut input: Vec<Value> = ids
            .iter()
            .map(|id| json!({ "type": "reasoning", "id": id, "encrypted_content": "sealed", "summary": [] }))
            .collect();
        input.push(json!({ "role": "user", "content": "go on" }));
        json!({ "model": "gpt-5.5", "input": input })
            .as_object()
            .cloned()
            .expect("params object")
    }

    fn reasoning_ids(params: &Map<String, Value>) -> Vec<String> {
        params
            .get("input")
            .and_then(Value::as_array)
            .expect("input")
            .iter()
            .filter_map(reasoning_item_id)
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn only_the_caller_binding_rejection_on_a_400_is_recognized() {
        assert!(is_unissued_reasoning_error(Some(400), REJECTION));
        assert!(is_unissued_reasoning_error(None, REJECTION));
        assert!(!is_unissued_reasoning_error(Some(500), REJECTION));
        assert!(!is_unissued_reasoning_error(
            Some(400),
            "Invalid `encrypted_content` for reasoning item"
        ));
    }

    #[test]
    fn the_rejected_reasoning_is_dropped_and_stays_dropped_for_the_session_route() {
        let session = "unissued-reasoning-session";
        let mut replay =
            UnissuedReasoningReplay::new("https://gw.example/v1", "gpt-5.5", Some(session));
        let rejected = params(&["rs_old"]);
        assert!(replay.learn_from(Some(400), REJECTION, &rejected));
        let stripped = replay.strip(rejected);
        assert!(reasoning_ids(&stripped).is_empty());
        assert_eq!(
            stripped
                .get("input")
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(1)
        );
        assert!(
            !replay.learn_from(Some(400), REJECTION, &stripped),
            "nothing left to drop must not resend again"
        );

        let later = UnissuedReasoningReplay::new("https://gw.example/v1", "gpt-5.5", Some(session));
        assert_eq!(
            reasoning_ids(&later.strip(params(&["rs_old", "rs_new"]))),
            ["rs_new"]
        );
        let other_route =
            UnissuedReasoningReplay::new("https://other.example/v1", "gpt-5.5", Some(session));
        assert_eq!(
            reasoning_ids(&other_route.strip(params(&["rs_old"]))),
            ["rs_old"]
        );

        crate::session_resources::cleanup_session_resources(Some(session)).expect("cleanup");
        let after_cleanup =
            UnissuedReasoningReplay::new("https://gw.example/v1", "gpt-5.5", Some(session));
        assert_eq!(
            reasoning_ids(&after_cleanup.strip(params(&["rs_old"]))),
            ["rs_old"]
        );
    }

    #[test]
    fn an_unrelated_400_learns_nothing() {
        let mut replay = UnissuedReasoningReplay::new("https://gw.example/v1", "gpt-5.5", None);
        let sent = params(&["rs_old"]);
        assert!(!replay.learn_from(
            Some(400),
            "{\"error\":{\"message\":\"bad tool schema\"}}",
            &sent
        ));
        assert_eq!(reasoning_ids(&replay.strip(sent)), ["rs_old"]);
    }
}
