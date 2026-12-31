use crate::{
    policy::TRACK_WINDOW,
    similarity::{BigramCounts, bigram_counts, dice_similarity},
};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolCallRecord {
    pub tool_name: String,
    pub args_json: String,
    pub signature: String,
    pub(crate) target_identity: Option<String>,
    pub(crate) prev_similarity_bits: Option<u64>,
}

impl ToolCallRecord {
    pub(crate) fn prev_similarity(&self) -> Option<f64> {
        self.prev_similarity_bits.map(f64::from_bits)
    }
}

// PERF-DIVERGENCE(loop-guard detectors.ts): upstream parses `record.args_json` with JSON.parse on
// every `detect_similar_run` call; we extract the same target-identity field once from the live
// `Value` when recording the call. Extracted identities are identical.
pub(crate) fn extract_target_identity(tool_name: &str, args: Option<&Value>) -> Option<String> {
    let fields: &[&str] = match tool_name {
        "read" => &["path"],
        "bash_output" => &["bash_id"],
        "task_output" => &["task_id", "name"],
        "task_update" => &["task_id"],
        "task_send" => &["to"],
        "lsp_diagnostics" => &["filePath"],
        _ => return None,
    };
    let object = args?.as_object()?;
    fields.iter().find_map(|field| {
        object
            .get(*field)?
            .as_str()
            .filter(|s| !s.is_empty())
            .map(String::from)
    })
}
pub fn canonicalize_args(args: Option<&Value>) -> String {
    match args {
        None | Some(Value::Null) => "{}".into(),
        Some(value) => stable_stringify(value),
    }
}
fn stable_stringify(value: &Value) -> String {
    match value {
        Value::Object(record) => {
            let mut keys: Vec<_> = record.keys().collect();
            keys.sort_by_cached_key(|key| key.encode_utf16().collect::<Vec<_>>());
            let parts: Vec<_> = keys
                .into_iter()
                .map(|key| {
                    format!(
                        "{}:{}",
                        Value::String(key.clone()),
                        stable_stringify(&record[key])
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(stable_stringify)
                .collect::<Vec<_>>()
                .join(",")
        ),
        Value::Number(number) => number
            .as_f64()
            .map_or_else(|| "null".into(), maho_ai::utils::js::number_to_string),
        Value::Null | Value::Bool(_) | Value::String(_) => value.to_string(),
    }
}
#[derive(Default)]
pub struct ToolCallTracker {
    calls: Vec<ToolCallRecord>,
    last_bigrams: Option<BigramCounts>,
}
impl ToolCallTracker {
    pub fn record(&mut self, tool_name: &str, args: Option<&Value>) -> ToolCallRecord {
        let args_json = canonicalize_args(args);
        // PERF-DIVERGENCE(loop-guard tracker.ts / detectors.ts): upstream recomputes UTF-16 bigram
        // Dice similarity across the full trailing run on every call; we cache only the most recent
        // record's bigrams and compute each adjacent same-tool similarity once at record time,
        // short-circuiting identical canonical args to 1.0.
        let prev_similarity_bits = match self.calls.last() {
            Some(prev) if prev.tool_name == tool_name => {
                let similarity = if prev.args_json == args_json {
                    1.0
                } else {
                    let prev_grams = self
                        .last_bigrams
                        .get_or_insert_with(|| bigram_counts(&prev.args_json));
                    let cur_grams = bigram_counts(&args_json);
                    let score = dice_similarity(prev_grams, &cur_grams);
                    self.last_bigrams = Some(cur_grams);
                    score
                };
                Some(similarity.to_bits())
            }
            _ => {
                self.last_bigrams = None;
                None
            }
        };
        let record = ToolCallRecord {
            tool_name: tool_name.into(),
            signature: format!("{tool_name}\0{args_json}"),
            args_json,
            target_identity: extract_target_identity(tool_name, args),
            prev_similarity_bits,
        };
        self.calls.push(record.clone());
        if self.calls.len() > TRACK_WINDOW {
            self.calls.drain(..self.calls.len() - TRACK_WINDOW);
        }
        record
    }
    pub fn records(&self) -> &[ToolCallRecord] {
        &self.calls
    }
    pub fn reset(&mut self) {
        self.calls.clear();
        self.last_bigrams = None;
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn canonicalization_ignores_key_order() {
        let a: Value = serde_json::from_str("{\"a\":1,\"b\":{\"d\":2,\"c\":[3]}}").unwrap();
        let b: Value = serde_json::from_str("{\"b\":{\"c\":[3],\"d\":2},\"a\":1}").unwrap();
        let result = canonicalize_args(Some(&a));
        assert_eq!(result, canonicalize_args(Some(&b)));
    }
    #[test]
    fn missing_args_default_to_object() {
        let result = canonicalize_args(None);
        assert_eq!(result, "{}");
    }
    #[test]
    fn tracker_caps_window() {
        let mut tracker = ToolCallTracker::default();
        for i in 0..100 {
            tracker.record(
                "bash",
                Some(&serde_json::json!({"command":format!("cmd {i}")})),
            );
        }
        assert_eq!(tracker.records().len(), 64);
    }
    #[test]
    fn reset_clears_records() {
        let mut tracker = ToolCallTracker::default();
        tracker.record("bash", None);
        tracker.reset();
        assert!(tracker.records().is_empty());
    }
    #[test]
    fn canonicalization_uses_javascript_number_serialization() {
        for (source, expected) in [
            ("1.0", "1"),
            ("-0.0", "0"),
            ("1e-6", "0.000001"),
            ("1e-7", "1e-7"),
            ("1e20", "100000000000000000000"),
            ("1e21", "1e+21"),
            ("9007199254740993", "9007199254740992"),
        ] {
            let value: Value = serde_json::from_str(source).unwrap();
            assert_eq!(canonicalize_args(Some(&value)), expected, "{source}");
        }
    }
    #[test]
    fn canonicalization_orders_keys_by_utf16_and_preserves_nested_arrays() {
        let value = serde_json::json!({"\u{e000}":1,"\u{10000}":[1.0,null,{"z":-0.0,"a":true}]});
        assert_eq!(
            canonicalize_args(Some(&value)),
            "{\"\u{10000}\":[1,null,{\"a\":true,\"z\":0}],\"\u{e000}\":1}"
        );
    }
}
