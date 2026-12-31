//! `get_snapshot` (senpi `get-snapshot.ts`): the session state and the newest history entries captured at once,
//! with a marker id the connection enqueues as `snapshot_marker` right after the capture, so a client knows which
//! live records followed the snapshot. Capture and mark happen before any response-writing await.
use crate::get_entries_page::{
    DEFAULT_ENTRY_PAGE_BYTES, EntrySliceSource, current_response_byte_budget, json_serialized_len,
};
use serde_json::{Value, json};

/// The snapshot record type the connection enqueues after the capture (senpi `RpcSnapshotMarker`).
pub const SNAPSHOT_MARKER: &str = "snapshot_marker";

/// Validates `tail` (default 100, non-negative) and `maxBytes` (default 8 MiB, positive).
pub fn snapshot_bounds(
    tail: Option<&Value>,
    max_bytes: Option<&Value>,
) -> Result<(usize, usize), String> {
    let tail = match tail {
        None => 100,
        Some(value) => value
            .as_u64()
            .filter(|value| *value <= 9_007_199_254_740_991)
            .and_then(|value| usize::try_from(value).ok())
            .ok_or("tail must be a non-negative integer")?,
    };
    let max_bytes = match max_bytes {
        None => DEFAULT_ENTRY_PAGE_BYTES,
        Some(value) => value
            .as_u64()
            .filter(|value| *value > 0 && *value <= 9_007_199_254_740_991)
            .and_then(|value| usize::try_from(value).ok())
            .ok_or("maxBytes must be a positive integer")?,
    };
    Ok((tail, max_bytes))
}

/// The `RpcSnapshot` data for `state` and the session's entries in append order; returns it with its marker id.
// PERF-DIVERGENCE(senpi get-snapshot.ts): accepts `EntrySliceSource` and uses stack-only
// `json_serialized_len` so `get_snapshot` materializes only the newest `tail` entries (within
// `max_bytes`) instead of cloning and rehydrating the entire session history.
pub fn build_snapshot<S: EntrySliceSource + ?Sized>(
    state: Value,
    history: &S,
    tail: usize,
    max_bytes: usize,
) -> (Value, String) {
    let limit = max_bytes.min(current_response_byte_budget());
    let total = history.len();
    let mut entries = Vec::with_capacity(tail.min(total).min(256));
    let mut bytes = 2;
    if tail > 0 && total > 0 {
        let min_start = total.saturating_sub(tail);
        history.for_each_in_range_rev(min_start, total, &mut |entry| {
            if entries.len() >= tail {
                return std::ops::ControlFlow::Break(());
            }
            let projected =
                maho_core::retry_fallback::usage_limit::describe_usage_limit_entry(entry);
            let size = json_serialized_len(&projected) + usize::from(!entries.is_empty());
            if bytes + size > limit {
                return std::ops::ControlFlow::Break(());
            }
            entries.push(projected);
            bytes += size;
            std::ops::ControlFlow::Continue(())
        });
    }
    entries.reverse();
    let history_truncated = entries.len() < total;
    let next_before = if history_truncated {
        entries
            .first()
            .and_then(|entry| entry["id"].as_str())
            .map_or(Value::Null, Into::into)
    } else {
        Value::Null
    };
    let marker_id = uuid::Uuid::new_v4().to_string();
    (
        json!({
            "state": state,
            "entries": entries,
            "history_truncated": history_truncated,
            "next_before": next_before,
            "markerId": marker_id,
        }),
        marker_id,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounds_default_and_reject_negative_or_zero() {
        assert_eq!(
            snapshot_bounds(None, None).unwrap(),
            (100, DEFAULT_ENTRY_PAGE_BYTES)
        );
        assert_eq!(snapshot_bounds(Some(&json!(0)), None).unwrap().0, 0);
        assert_eq!(
            snapshot_bounds(Some(&json!(-1)), None).unwrap_err(),
            "tail must be a non-negative integer"
        );
        assert_eq!(
            snapshot_bounds(None, Some(&json!(0))).unwrap_err(),
            "maxBytes must be a positive integer"
        );
    }
    #[test]
    fn a_truncated_snapshot_names_the_backward_cursor_and_its_marker() {
        let history: Vec<Value> = (0..3)
            .map(|i| json!({"id":format!("e{i}"),"type":"custom"}))
            .collect();
        let (data, marker) = build_snapshot(json!({"isStreaming":false}), &history, 2, usize::MAX);
        assert_eq!(data["entries"].as_array().unwrap().len(), 2);
        assert_eq!(data["entries"][0]["id"], "e1");
        assert_eq!(data["history_truncated"], true);
        assert_eq!(data["next_before"], "e1");
        assert_eq!(data["markerId"], marker);
        let (whole, _) = build_snapshot(json!({}), &history, 100, usize::MAX);
        assert_eq!(whole["history_truncated"], false);
        assert!(whole["next_before"].is_null());
    }
}
