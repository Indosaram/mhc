//! Port of senpi packages/ai/src/api/anthropic-cache-breakpoints.ts.

use serde_json::{Map, Value};

/// The Messages API refuses a request whose blocks carry more than four `cache_control` markers
/// (senpi#8628).
pub const MAX_ANTHROPIC_CACHE_BREAKPOINTS: usize = 4;

/// Where a marked block sits: the request field holding it and its JSON Pointer below that field.
struct Marker {
    field: &'static str,
    pointer: String,
}

fn is_marked(value: &Value) -> bool {
    value
        .get("cache_control")
        .is_some_and(|cache_control| !cache_control.is_null())
}

fn marked_blocks(content: &Value, pointer: &str, marked: &mut Vec<String>) {
    let Some(blocks) = content.as_array() else {
        return;
    };
    for (index, block) in blocks.iter().enumerate() {
        let block_pointer = format!("{pointer}/{index}");
        if is_marked(block) {
            marked.push(block_pointer.clone());
        }
        if let Some(nested) = block.get("content") {
            marked_blocks(nested, &format!("{block_pointer}/content"), marked);
        }
    }
}

fn marked_entries(request: &Map<String, Value>, field: &'static str) -> Vec<Marker> {
    request
        .get(field)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
        .filter(|(_, entry)| is_marked(entry))
        .map(|(index, _)| Marker {
            field,
            pointer: format!("/{index}"),
        })
        .collect()
}

/// Every marked block, most valuable first: the system prompt and the tool definitions (a prefix
/// other sessions share), then the turns from the newest back, because the latest checkpoint is
/// what the next request reads.
fn markers_by_value(request: &Map<String, Value>) -> Vec<Marker> {
    let mut markers = marked_entries(request, "system");
    markers.extend(marked_entries(request, "tools"));
    let messages = request
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    for (index, message) in messages.iter().enumerate().rev() {
        let mut marked = Vec::new();
        if let Some(content) = message.get("content") {
            marked_blocks(content, &format!("/{index}/content"), &mut marked);
        }
        markers.extend(marked.into_iter().rev().map(|pointer| Marker {
            field: "messages",
            pointer,
        }));
    }
    markers
}

pub fn count_cache_breakpoints(request: &Map<String, Value>) -> usize {
    markers_by_value(request).len()
}

/// Keeps a request within the API's breakpoint limit: past the limit, the oldest turn markers are
/// dropped first, so the system, tools and the latest checkpoints stay. Every builder that sets
/// `cache_control` ends with this.
pub fn cap_cache_breakpoints(request: &mut Map<String, Value>) {
    let excess = markers_by_value(request)
        .into_iter()
        .skip(MAX_ANTHROPIC_CACHE_BREAKPOINTS);
    for marker in excess {
        if let Some(Value::Object(block)) = request
            .get_mut(marker.field)
            .and_then(|value| value.pointer_mut(&marker.pointer))
        {
            block.remove("cache_control");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request() -> Map<String, Value> {
        let marker = json!({ "type": "ephemeral" });
        json!({
            "system": [{ "type": "text", "text": "SYSTEM", "cache_control": marker }],
            "tools": [{ "name": "read", "cache_control": marker }],
            "messages": [
                { "role": "user", "content": [{ "type": "text", "text": "oldest", "cache_control": marker }] },
                { "role": "assistant", "content": [{ "type": "text", "text": "older", "cache_control": marker }] },
                {
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": "t1",
                        "content": [{ "type": "text", "text": "r", "cache_control": marker }]
                    }]
                },
                { "role": "user", "content": [{ "type": "text", "text": "latest", "cache_control": marker }] }
            ]
        })
        .as_object()
        .cloned()
        .expect("request object")
    }

    #[test]
    fn counts_markers_on_system_tools_turns_and_inside_tool_results() {
        assert_eq!(count_cache_breakpoints(&request()), 6);
    }

    #[test]
    fn drops_the_oldest_turn_markers_first_and_keeps_system_tools_and_latest() {
        let mut capped = request();
        cap_cache_breakpoints(&mut capped);

        assert_eq!(
            count_cache_breakpoints(&capped),
            MAX_ANTHROPIC_CACHE_BREAKPOINTS
        );
        let capped = Value::Object(capped);
        assert!(capped["system"][0].get("cache_control").is_some());
        assert!(capped["tools"][0].get("cache_control").is_some());
        let messages = &capped["messages"];
        assert!(messages[3]["content"][0].get("cache_control").is_some());
        assert!(
            messages[2]["content"][0]["content"][0]
                .get("cache_control")
                .is_some()
        );
        assert!(messages[0]["content"][0].get("cache_control").is_none());
        assert!(messages[1]["content"][0].get("cache_control").is_none());
    }

    #[test]
    fn leaves_a_request_within_the_limit_unchanged() {
        let mut within = json!({
            "system": "SYSTEM",
            "messages": [{ "role": "user", "content": [{ "type": "text", "text": "q", "cache_control": { "type": "ephemeral" } }] }]
        })
        .as_object()
        .cloned()
        .expect("request object");
        let before = within.clone();
        cap_cache_breakpoints(&mut within);
        assert_eq!(within, before);
    }
}
