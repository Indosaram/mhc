//! Deep merge (spec §5) and control-key handling (§6).

use crate::model_string::HARNESS_BLOCKS;
use crate::schema::is_unsafe_key;
use serde_json::{Map, Value};

/// Merges `incoming` over `base`: objects merge key by key, anything else replaces; unsafe keys
/// on the incoming side are dropped at every depth.
pub fn deep_merge(base: &mut Value, incoming: &Value) {
    match (base, incoming) {
        (Value::Object(target), Value::Object(source)) => merge_maps(target, source),
        (base, incoming) => *base = sanitized(incoming),
    }
}

fn merge_maps(target: &mut Map<String, Value>, source: &Map<String, Value>) {
    for (key, value) in source {
        if is_unsafe_key(key) {
            continue;
        }
        match target.get_mut(key) {
            Some(existing) if existing.is_object() && value.is_object() => {
                deep_merge(existing, value)
            }
            _ => {
                target.insert(key.clone(), sanitized(value));
            }
        }
    }
}

fn sanitized(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(key, _)| !is_unsafe_key(key))
                .map(|(key, value)| (key.clone(), sanitized(value)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(sanitized).collect()),
        other => other.clone(),
    }
}

/// Whether `key` steers resolution and never appears in a view.
pub fn is_control_key(key: &str) -> bool {
    key == "profiles" || HARNESS_BLOCKS.contains(&key)
}

/// A copy of `value` without control keys (top level only).
pub fn without_control_keys(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(key, _)| !is_control_key(key))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// The overlay for harness `native`: `[senpi]` first, then `[native]` on top.
pub fn native_overlay(container: &Value) -> Value {
    let mut overlay = Value::Object(Map::new());
    for block in ["[senpi]", "[native]"] {
        if let Some(inner) = container.get(block).filter(|v| v.is_object()) {
            deep_merge(&mut overlay, &without_control_keys(inner));
        }
    }
    overlay
}

#[cfg(test)]
mod boundary_tests {
    use super::{deep_merge, is_control_key, native_overlay, without_control_keys};
    use crate::schema::is_unsafe_key;
    use serde_json::json;

    #[test]
    fn deep_merge_drops_unsafe_keys_recursively() {
        let mut base = json!({"a": 1, "nested": {"keep": true}});
        let incoming = json!({
            "__proto__": {"polluted": true},
            "constructor": {"bad": 1},
            "prototype": {"bad": 2},
            "nested": {
                "__proto__": 1,
                "arr": [{"constructor": 1, "ok": 2}]
            }
        });
        deep_merge(&mut base, &incoming);
        assert!(base.get("__proto__").is_none());
        assert!(base.get("constructor").is_none());
        assert!(base.get("prototype").is_none());
        assert_eq!(base["nested"]["keep"], json!(true));
        assert!(base["nested"].get("__proto__").is_none());
        assert_eq!(base["nested"]["arr"][0], json!({"ok": 2}));
    }

    #[test]
    fn deep_merge_replaces_object_with_scalar_and_sanitizes() {
        let mut base = json!({"a": {"x": 1}});
        let incoming = json!([{"prototype": "bad", "good": 3}]);
        deep_merge(&mut base, &incoming);
        assert_eq!(base, json!([{"good": 3}]));
    }

    #[test]
    fn without_control_keys_strips_top_level_only() {
        let input = json!({
            "profiles": {"p": {}},
            "[native]": {"x": 1},
            "[senpi]": {"x": 2},
            "keep": {"profiles": {"inner": true}}
        });
        let stripped = without_control_keys(&input);
        assert!(stripped.get("profiles").is_none());
        assert!(stripped.get("[native]").is_none());
        assert!(stripped.get("[senpi]").is_none());
        assert_eq!(stripped["keep"]["profiles"]["inner"], json!(true));
        assert!(is_control_key("profiles"));
        assert!(!is_unsafe_key("profiles"));
    }

    #[test]
    fn native_overlay_orders_senpi_before_native() {
        let input = json!({
            "[senpi]": {"a": 1, "b": 2, "profiles": {"drop": true}},
            "[native]": {"b": 3, "c": 4}
        });
        assert_eq!(native_overlay(&input), json!({"a": 1, "b": 3, "c": 4}));
    }
}
