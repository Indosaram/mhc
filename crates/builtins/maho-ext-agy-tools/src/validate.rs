//! Checks tool arguments as agy does: nothing is coerced, and every complaint is one line.

use serde_json::{Map, Value};

const PREFIX: &str = "Error invalid tool call: invalid arguments:";

fn type_of(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn is(value: &Value, wanted: &str) -> bool {
    match wanted {
        "integer" => value.as_f64().is_some_and(|number| number.fract() == 0.0),
        _ => type_of(value) == wanted,
    }
}

fn quoted<'a>(names: impl Iterator<Item = &'a str>) -> String {
    names
        .map(|name| format!("'{name}'"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn shown(value: &Value) -> String {
    match value {
        Value::String(text) => format!("'{text}'"),
        other => other.to_string(),
    }
}

fn walk(schema: &Value, value: &Value, path: &str, found: &mut Vec<String>) {
    let Some(schema) = schema.as_object() else {
        return;
    };
    let mut report = |message: String| {
        found.push(if path.is_empty() {
            message
        } else {
            format!("at '{path}': {message}")
        });
    };
    let types: Vec<&str> = match schema.get("type") {
        Some(Value::String(name)) => vec![name],
        Some(Value::Array(names)) => names.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    if !types.is_empty() && !types.iter().any(|wanted| is(value, wanted)) {
        report(format!(
            "got {}, want {}",
            type_of(value),
            types.join(" or ")
        ));
        return;
    }
    if let Some(allowed) = schema.get("enum").and_then(Value::as_array)
        && !allowed.contains(value)
    {
        let allowed: Vec<String> = allowed.iter().map(shown).collect();
        report(format!("value must be one of {}", allowed.join(", ")));
    }
    let limit = |key: &str| schema.get(key).filter(|limit| limit.is_number());
    match value {
        Value::Object(fields) => object(schema, fields, path, found),
        Value::Array(items) => {
            for (key, over) in [("minItems", false), ("maxItems", true)] {
                if let Some(wanted) = limit(key).and_then(Value::as_u64)
                    && (if over {
                        items.len() as u64 > wanted
                    } else {
                        (items.len() as u64) < wanted
                    })
                {
                    report(format!("{key}: got {}, want {wanted}", items.len()));
                }
            }
            if let Some(schema) = schema.get("items") {
                for (index, item) in items.iter().enumerate() {
                    walk(schema, item, &format!("{path}/{index}"), found);
                }
            }
        }
        Value::Number(number) => {
            for (key, over) in [("minimum", false), ("maximum", true)] {
                if let (Some(wanted), Some(got)) = (limit(key), number.as_f64())
                    && let Some(bound) = wanted.as_f64()
                    && (if over { got > bound } else { got < bound })
                {
                    report(format!("{key}: got {number}, want {wanted}"));
                }
            }
        }
        _ => {}
    }
}

fn object(
    schema: &Map<String, Value>,
    fields: &Map<String, Value>,
    path: &str,
    found: &mut Vec<String>,
) {
    let mut report = |message: String| {
        found.push(if path.is_empty() {
            message
        } else {
            format!("at '{path}': {message}")
        });
    };
    let missing: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|name| !fields.contains_key(*name))
        .collect();
    let properties = schema.get("properties").and_then(Value::as_object);
    match missing.len() {
        0 => {}
        1 => report(format!("missing property '{}'", missing[0])),
        _ => report(format!(
            "missing properties {}",
            quoted(missing.into_iter())
        )),
    }
    if schema.get("additionalProperties") == Some(&Value::Bool(false)) {
        let extra: Vec<&str> = fields
            .keys()
            .map(String::as_str)
            .filter(|name| properties.is_none_or(|known| !known.contains_key(*name)))
            .collect();
        if !extra.is_empty() {
            report(format!(
                "additional properties {} not allowed",
                quoted(extra.into_iter())
            ));
        }
    }
    for (name, schema) in properties.into_iter().flatten() {
        if let Some(value) = fields.get(name) {
            walk(schema, value, &format!("{path}/{name}"), found);
        }
    }
}

pub fn check(schema: &Value, args: &Value) -> Result<(), String> {
    let mut found = Vec::new();
    walk(schema, args, "", &mut found);
    if found.is_empty() {
        return Ok(());
    }
    let lines: Vec<String> = found.iter().map(|line| format!("\n- {line}")).collect();
    Err(format!("{PREFIX}{}", lines.concat()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn complaints_read_like_agy() {
        let schema = json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["Path"],
            "properties": {
                "Path": {"type": "string"},
                "Edits": {"type": "array", "minItems": 1, "items": {
                    "type": "object",
                    "required": ["Target", "Replacement"],
                    "properties": {"Target": {"type": "string"}, "Replacement": {"type": "string"}}
                }}
            }
        });
        for (args, expected) in [
            (json!({}), "missing property 'Path'"),
            (
                json!({"Path": "/a", "SpreadsheetOptions": {}}),
                "additional properties 'SpreadsheetOptions' not allowed",
            ),
            (
                json!({"Path": "/a", "Edits": []}),
                "at '/Edits': minItems: got 0, want 1",
            ),
            (
                json!({"Path": "/a", "Edits": [{}]}),
                "at '/Edits/0': missing properties 'Target', 'Replacement'",
            ),
            (
                json!({"Path": "/a", "Edits": [{"Target": null, "Replacement": ""}]}),
                "at '/Edits/0/Target': got null, want string",
            ),
        ] {
            assert_eq!(
                check(&schema, &args),
                Err(format!(
                    "Error invalid tool call: invalid arguments:\n- {expected}"
                ))
            );
        }
        assert_eq!(check(&schema, &json!({"Path": "/a"})), Ok(()));
    }
}
