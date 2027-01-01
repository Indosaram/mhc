//! Port of senpi packages/ai/src/api/anthropic-tool-references.ts.

use std::borrow::Cow;

use indexmap::{IndexMap, IndexSet};
use serde_json::{Map, Value, json};

use crate::utils::tool_name_match::ToolNameMatcher;
use crate::utils::unavailable_tool_text::{demoted_tool_call_text, demoted_tool_result_text};

struct AvailableToolNames<'a> {
    defined: IndexSet<&'a str>,
    matcher: ToolNameMatcher<'a>,
}

/// Read-only, zero-allocation predicate matching `demote_tool_reference_replay(params) != *params`.
pub fn has_replayable_tool_references(params: &Map<String, Value>) -> bool {
    let Some(messages) = params.get("messages").and_then(Value::as_array) else {
        return false;
    };
    for message in messages {
        let Some(content) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        let assistant = message.get("role").and_then(Value::as_str) == Some("assistant");
        for block in content {
            match block.get("type").and_then(Value::as_str) {
                Some("tool_search_tool_result") if assistant => return true,
                Some("tool_result") => {
                    if let Some(items) = block.get("content").and_then(Value::as_array)
                        && items.iter().any(|item| {
                            item.get("type").and_then(Value::as_str) == Some("tool_reference")
                                && item.get("tool_name").and_then(Value::as_str).is_some()
                        })
                    {
                        return true;
                    }
                }
                _ => {}
            }
        }
    }
    false
}

/// Demote replayed references even when their declarations are available: some endpoints
/// cannot resolve references returned by an earlier request.
pub fn demote_tool_reference_replay(params: &Map<String, Value>) -> Map<String, Value> {
    let mut out = params.clone();
    let Some(messages) = out.get_mut("messages").and_then(Value::as_array_mut) else {
        return out;
    };
    let search_ids: IndexSet<String> = messages
        .iter()
        .filter(|message| message["role"] == "assistant")
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .filter(|block| block["type"] == "tool_search_tool_result")
        .filter_map(|block| block["tool_use_id"].as_str().map(str::to_owned))
        .collect();
    let mut names = IndexSet::new();
    let mut changed = false;
    messages.retain_mut(|message| {
        let assistant = message["role"] == "assistant";
        let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) else {
            return true;
        };
        let mut message_changed = false;
        content.retain_mut(|block| {
            if assistant && block["type"] == "server_tool_use"
                && block["id"].as_str().is_some_and(|id| search_ids.contains(id))
            {
                message_changed = true;
                return false;
            }
            if assistant && block["type"] == "tool_search_tool_result" {
                let found = reference_names(&block["content"]);
                names.extend(found.iter().cloned());
                *block = json!({"type":"text", "text": if found.is_empty() {
                    "Tool search found no tools.".to_owned()
                } else { format!("Tool search found: {}", dedupe_preserving_order(&found).join(", ")) }});
                message_changed = true;
            } else if block["type"] == "tool_result"
                && let Some(items) = block.get_mut("content").and_then(Value::as_array_mut)
            {
                let found: IndexSet<String> = items.iter()
                    .filter(|item| item["type"] == "tool_reference")
                    .filter_map(|item| item["tool_name"].as_str().map(str::to_owned))
                    .collect();
                if !found.is_empty() {
                    items.retain(|item| item["type"] != "tool_reference");
                    items.push(json!({"type":"text", "text":format!("Tools loaded: {}", found.iter().cloned().collect::<Vec<_>>().join(", "))}));
                    names.extend(found);
                    message_changed = true;
                }
            }
            true
        });
        changed |= message_changed;
        !message_changed || !content.is_empty()
    });
    if changed && let Some(tools) = out.get_mut("tools").and_then(Value::as_array_mut) {
        for tool in tools {
            if tool["defer_loading"] == true
                && tool["name"]
                    .as_str()
                    .is_some_and(|name| names.contains(name))
                && let Some(tool) = tool.as_object_mut()
            {
                tool.remove("defer_loading");
            }
        }
    }
    out
}

fn collect_available_tool_names<'a>(tools: Option<&'a Value>) -> AvailableToolNames<'a> {
    let mut defined: IndexSet<&'a str> = IndexSet::new();
    if let Some(tools) = tools.and_then(Value::as_array) {
        for tool in tools {
            if let Some(name) = tool.get("name").and_then(Value::as_str) {
                defined.insert(name);
            }
        }
    }
    let matcher = ToolNameMatcher::new(defined.iter().copied());
    AvailableToolNames { defined, matcher }
}

fn resolve_available_tool_name<'a>(
    name: &str,
    available: &AvailableToolNames<'a>,
) -> Option<&'a str> {
    available.matcher.resolve(name)
}

fn is_native_tool_search_result_block(block: &Value) -> bool {
    block.get("type").and_then(Value::as_str) == Some("tool_search_tool_result")
        && block.get("tool_use_id").and_then(Value::as_str).is_some()
        && block.get("content").and_then(Value::as_object).is_some()
        && block
            .get("content")
            .and_then(|content| content.get("tool_references"))
            .and_then(Value::as_array)
            .is_some()
}

fn reference_names(content: &Value) -> Vec<String> {
    content
        .get("tool_references")
        .and_then(Value::as_array)
        .map(|references| {
            references
                .iter()
                .filter(|item| item.get("type").and_then(Value::as_str) == Some("tool_reference"))
                .map(|item| {
                    item.get("tool_name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned()
                })
                .collect()
        })
        .unwrap_or_default()
}

fn dedupe_preserving_order(names: &[String]) -> Vec<String> {
    let mut seen: IndexSet<String> = IndexSet::new();
    for name in names {
        seen.insert(name.clone());
    }
    seen.into_iter().collect()
}

fn tool_result_text(content: &Value) -> String {
    if let Some(text) = content.as_str() {
        return text.to_owned();
    }
    if let Some(items) = content.as_array() {
        let parts: Vec<String> = items
            .iter()
            .filter_map(|item| {
                if item.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(text) = item.get("text").and_then(Value::as_str)
                {
                    return Some(text.to_owned());
                }
                item.get("type")
                    .and_then(Value::as_str)
                    .map(|kind| format!("[{kind}]"))
            })
            .collect();
        if !parts.is_empty() {
            return parts.join("\n");
        }
    }
    "Tool output unavailable.".to_owned()
}

fn key_of(value: &Value) -> String {
    value.to_string()
}

struct Rewrite {
    kept: Vec<Value>,
    omitted: Vec<String>,
}

fn rewrite_tool_reference_items(
    items: &[Value],
    available: &AvailableToolNames<'_>,
) -> Option<Rewrite> {
    if !items
        .iter()
        .any(|item| item.get("type").and_then(Value::as_str) == Some("tool_reference"))
    {
        return None;
    }
    let mut kept: Vec<Value> = Vec::with_capacity(items.len());
    let mut omitted: Vec<String> = Vec::new();
    let mut rewritten = false;
    for item in items {
        if item.get("type").and_then(Value::as_str) != Some("tool_reference") {
            kept.push(item.clone());
            continue;
        }
        let Some(name) = item.get("tool_name").and_then(Value::as_str) else {
            kept.push(item.clone());
            continue;
        };
        match resolve_available_tool_name(name, available) {
            None => {
                omitted.push(name.to_owned());
                rewritten = true;
            }
            Some(resolved) if resolved != name => {
                let mut renamed = item.as_object().cloned().unwrap_or_default();
                renamed.insert("tool_name".to_owned(), Value::String(resolved.to_owned()));
                kept.push(Value::Object(renamed));
                rewritten = true;
            }
            Some(_) => kept.push(item.clone()),
        }
    }
    if rewritten {
        Some(Rewrite { kept, omitted })
    } else {
        None
    }
}

pub fn demote_unavailable_tool_references(params: &Map<String, Value>) -> Map<String, Value> {
    demote_unavailable_tool_references_if_changed(params).unwrap_or_else(|| params.clone())
}

/// Same rewrite as [`demote_unavailable_tool_references`], but `None` when nothing changes so
/// callers can skip copying the payload.
pub fn demote_unavailable_tool_references_if_changed(
    params: &Map<String, Value>,
) -> Option<Map<String, Value>> {
    let messages = params.get("messages").and_then(Value::as_array)?;
    if messages.is_empty() {
        return None;
    }

    let available = collect_available_tool_names(params.get("tools"));
    let resolve = |name: &str| resolve_available_tool_name(name, &available);

    let mut demoted_call_names: IndexMap<String, String> = IndexMap::new();
    let mut renamed_call_names: IndexMap<String, String> = IndexMap::new();
    for message in messages {
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(content) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        for block in content {
            if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                continue;
            }
            let Some(name) = block.get("name").and_then(Value::as_str) else {
                continue;
            };
            match resolve(name) {
                None => {
                    demoted_call_names.insert(
                        key_of(block.get("id").unwrap_or(&Value::Null)),
                        name.to_owned(),
                    );
                }
                Some(resolved) if resolved != name => {
                    renamed_call_names.insert(
                        key_of(block.get("id").unwrap_or(&Value::Null)),
                        resolved.to_owned(),
                    );
                }
                Some(_) => {}
            }
        }
    }

    let available_tool_names: Vec<String> = if demoted_call_names.is_empty() {
        Vec::new()
    } else {
        available
            .defined
            .iter()
            .map(|&name| name.to_owned())
            .collect()
    };
    let has_call_rewrites = !demoted_call_names.is_empty() || !renamed_call_names.is_empty();
    let mut seen_demoted_call_names: IndexSet<String> = IndexSet::new();
    // Stays `None` until the first change; unchanged messages are never copied before then.
    let mut rewritten_messages: Option<Vec<Value>> = None;

    for (index, message) in messages.iter().enumerate() {
        let Some(content) = message.get("content").and_then(Value::as_array) else {
            if let Some(out) = rewritten_messages.as_mut() {
                out.push(message.clone());
            }
            continue;
        };
        let is_assistant = message.get("role").and_then(Value::as_str) == Some("assistant");
        let mut message_changed = false;

        let mut dropped_search_use_ids: IndexSet<String> = IndexSet::new();
        let mut dropped_search_names: IndexMap<String, Vec<String>> = IndexMap::new();
        if is_assistant {
            for block in content {
                if !is_native_tool_search_result_block(block) {
                    continue;
                }
                let names = reference_names(block.get("content").unwrap_or(&Value::Null));
                if !names.is_empty() && names.iter().all(|name| resolve(name).is_none()) {
                    let key = key_of(block.get("tool_use_id").unwrap_or(&Value::Null));
                    dropped_search_use_ids.insert(key.clone());
                    dropped_search_names.insert(key, names);
                }
            }
        }

        let mut next_content: Vec<Cow<'_, Value>> = Vec::new();
        for block in content {
            if has_call_rewrites
                && is_assistant
                && block.get("type").and_then(Value::as_str) == Some("tool_use")
            {
                let key = key_of(block.get("id").unwrap_or(&Value::Null));
                if let Some(name) = demoted_call_names.get(&key) {
                    message_changed = true;
                    let first_occurrence = seen_demoted_call_names.insert(name.clone());
                    next_content.push(Cow::Owned(json!({
                        "type": "text",
                        "text": demoted_tool_call_text(name, &available_tool_names, first_occurrence),
                    })));
                    continue;
                }
                if let Some(name) = renamed_call_names.get(&key) {
                    message_changed = true;
                    let mut renamed = block.as_object().cloned().unwrap_or_default();
                    renamed.insert("name".to_owned(), Value::String(name.clone()));
                    next_content.push(Cow::Owned(Value::Object(renamed)));
                    continue;
                }
            }
            if is_assistant
                && !dropped_search_use_ids.is_empty()
                && block.get("type").and_then(Value::as_str) == Some("server_tool_use")
                && block.get("id").and_then(Value::as_str).is_some()
                && dropped_search_use_ids.contains(&key_of(block.get("id").unwrap_or(&Value::Null)))
            {
                message_changed = true;
                continue;
            }
            if is_assistant && is_native_tool_search_result_block(block) {
                let key = key_of(block.get("tool_use_id").unwrap_or(&Value::Null));
                if let Some(omitted) = dropped_search_names.get(&key) {
                    message_changed = true;
                    next_content.push(Cow::Owned(json!({
                        "type": "text",
                        "text": format!("Tool reference unavailable: {}", dedupe_preserving_order(omitted).join(", ")),
                    })));
                    continue;
                }
                let references = block
                    .get("content")
                    .and_then(|content| content.get("tool_references"))
                    .and_then(Value::as_array)
                    .map_or(&[][..], Vec::as_slice);
                if let Some(rewritten) = rewrite_tool_reference_items(references, &available) {
                    message_changed = true;
                    let mut next_block = block.as_object().cloned().unwrap_or_default();
                    let mut next_content_map = next_block
                        .get("content")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_else(Map::new);
                    next_content_map
                        .insert("tool_references".to_owned(), Value::Array(rewritten.kept));
                    next_block.insert("content".to_owned(), Value::Object(next_content_map));
                    next_content.push(Cow::Owned(Value::Object(next_block)));
                    continue;
                }
            }
            if block.get("type").and_then(Value::as_str) == Some("tool_result") {
                if !demoted_call_names.is_empty() {
                    let key = key_of(block.get("tool_use_id").unwrap_or(&Value::Null));
                    if let Some(name) = demoted_call_names.get(&key) {
                        message_changed = true;
                        let text = demoted_tool_result_text(
                            name,
                            &tool_result_text(block.get("content").unwrap_or(&Value::Null)),
                        );
                        next_content.push(Cow::Owned(json!({ "type": "text", "text": text })));
                        continue;
                    }
                }
                if let Some(items) = block.get("content").and_then(Value::as_array)
                    && let Some(rewritten) = rewrite_tool_reference_items(items, &available)
                {
                    message_changed = true;
                    let next = if rewritten.kept.is_empty() {
                        json!([{
                            "type": "text",
                            "text": format!(
                                "Tool reference unavailable: {}",
                                dedupe_preserving_order(&rewritten.omitted).join(", "),
                            ),
                        }])
                    } else {
                        Value::Array(rewritten.kept)
                    };
                    let mut next_block = block.as_object().cloned().unwrap_or_default();
                    next_block.insert("content".to_owned(), next);
                    next_content.push(Cow::Owned(Value::Object(next_block)));
                    continue;
                }
            }
            next_content.push(Cow::Borrowed(block));
        }

        if next_content.is_empty() {
            rewritten_messages.get_or_insert_with(|| messages[..index].to_vec());
            continue;
        }
        if message_changed {
            let mut next_message = message.as_object().cloned().unwrap_or_default();
            next_message.insert(
                "content".to_owned(),
                Value::Array(next_content.into_iter().map(Cow::into_owned).collect()),
            );
            rewritten_messages
                .get_or_insert_with(|| messages[..index].to_vec())
                .push(Value::Object(next_message));
            continue;
        }
        if let Some(out) = rewritten_messages.as_mut() {
            out.push(message.clone());
        }
    }

    let rewritten_messages = rewritten_messages?;
    // Skip deep-copying the replaced `messages`; the insert keeps its key position.
    let mut out: Map<String, Value> = params
        .iter()
        .map(|(key, value)| {
            (
                key.clone(),
                if key == "messages" {
                    Value::Null
                } else {
                    value.clone()
                },
            )
        })
        .collect();
    out.insert("messages".to_owned(), Value::Array(rewritten_messages));
    Some(out)
}

#[cfg(test)]
mod replay_tests {
    use super::*;

    #[test]
    fn reference_names_follow_shared_match_specificity_and_ambiguity() {
        for (requested, names, expected) in [
            ("MCP__my_server__Memory", vec!["memory"], Some("memory")),
            (
                "mcp__srv__x__Tool",
                vec!["x__tool", "Tool"],
                Some("x__tool"),
            ),
            (
                "create_issue",
                vec!["mcp_github_create_issue"],
                Some("mcp_github_create_issue"),
            ),
            (
                "create_issue",
                vec!["mcp_a_create_issue", "mcp_b_create_issue"],
                None,
            ),
            ("mcp__sandbox__run_bash", vec!["bash"], None),
            (
                "mcp__a__READ",
                vec!["mcp__a__read", "READ"],
                Some("mcp__a__read"),
            ),
            ("Read", vec!["Read", "read"], Some("Read")),
        ] {
            let tools = json!(
                names
                    .into_iter()
                    .map(|name| json!({"name":name}))
                    .collect::<Vec<_>>()
            );
            let available = collect_available_tool_names(Some(&tools));
            assert_eq!(resolve_available_tool_name(requested, &available), expected);
        }
    }

    #[test]
    fn has_replayable_tool_references_matches_demote_tool_reference_replay_across_edge_cases() {
        let obj = |v: Value| v.as_object().cloned().unwrap_or_default();
        let cases: Vec<(&str, Map<String, Value>, bool)> = vec![
            ("no_messages_key", obj(json!({"model": "claude"})), false),
            ("empty_messages", obj(json!({"messages": []})), false),
            (
                "string_content_only",
                obj(
                    json!({"messages": [{"role": "user", "content": "hi"}, {"role": "assistant", "content": "hello"}]}),
                ),
                false,
            ),
            (
                "orphan_server_tool_use_without_search_result",
                obj(json!({"messages": [{"role": "assistant", "content": [
                    {"type": "server_tool_use", "id": "search_1", "name": "tool_search_tool_bm25"}
                ]}]})),
                false,
            ),
            (
                "non_assistant_tool_search_tool_result_is_not_mutated",
                obj(json!({"messages": [{"role": "user", "content": [
                    {"type": "tool_search_tool_result", "tool_use_id": "search_1", "content": {"tool_references": [{"type": "tool_reference", "tool_name": "read"}]}}
                ]}]})),
                false,
            ),
            (
                "assistant_tool_search_tool_result_empty_refs",
                obj(json!({"messages": [{"role": "assistant", "content": [
                    {"type": "tool_search_tool_result", "tool_use_id": "search_1", "content": {"tool_references": []}}
                ]}]})),
                true,
            ),
            (
                "assistant_tool_search_tool_result_with_defer_loading",
                obj(json!({
                    "tools": [{"name": "read", "defer_loading": true}, {"name": "write", "defer_loading": true}],
                    "messages": [{"role": "assistant", "content": [
                        {"type": "server_tool_use", "id": "search_1", "name": "tool_search_tool_bm25"},
                        {"type": "tool_search_tool_result", "tool_use_id": "search_1", "content": {"tool_references": [{"type": "tool_reference", "tool_name": "read"}]}}
                    ]}]
                })),
                true,
            ),
            (
                "tool_result_with_tool_reference_missing_tool_name",
                obj(json!({"messages": [{"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "call_1", "content": [
                        {"type": "tool_reference"},
                        {"type": "tool_reference", "tool_name": 123}
                    ]}
                ]}]})),
                false,
            ),
            (
                "tool_result_with_valid_tool_reference_and_defer_loading",
                obj(json!({
                    "tools": [{"name": "read", "defer_loading": true}],
                    "messages": [{"role": "user", "content": [
                        {"type": "tool_result", "tool_use_id": "call_1", "content": [
                            {"type": "text", "text": "loaded"},
                            {"type": "tool_reference", "tool_name": "read"}
                        ]}
                    ]}]
                })),
                true,
            ),
            (
                "tool_result_with_images_and_no_tool_reference",
                build_bench_params(10, 20, 2, 1024, false),
                false,
            ),
        ];

        for (label, params, expected) in cases {
            let predicate = has_replayable_tool_references(&params);
            let demoted = demote_tool_reference_replay(&params);
            let actual_changed = demoted != params;
            assert_eq!(
                predicate, actual_changed,
                "predicate mismatch for case {label}"
            );
            assert_eq!(predicate, expected, "unexpected result for case {label}");
        }
    }

    #[test]
    fn demote_unavailable_tool_references_handles_exact_folded_subform_digest_collision_and_images()
    {
        use sha2::{Digest, Sha256};

        let digest_alias = {
            let hash = hex::encode(Sha256::digest(b"eval"));
            format!("clnt_{}", &hash[..12])
        };

        // 1. All-available payload with images returns None (zero copy).
        let clean = build_bench_params(20, 50, 4, 4096, false);
        assert!(demote_unavailable_tool_references_if_changed(&clean).is_none());
        assert!(!has_replayable_tool_references(&clean));

        // 2. Mixed exact, folded, subform, SHA-256 digest, ambiguous collision, and unavailable.
        let params = json!({
            "tools": [
                {"name": "read"},
                {"name": "eval"},
                {"name": "mcp_github_create_issue"},
                {"name": "mcp_a_dup"},
                {"name": "mcp_b_dup"}
            ],
            "messages": [
                {
                    "role": "assistant",
                    "content": [
                        {"type": "tool_use", "id": "c_exact", "name": "read", "input": {}},
                        {"type": "tool_use", "id": "c_folded", "name": "READ", "input": {}},
                        {"type": "tool_use", "id": "c_subform", "name": "create_issue", "input": {}},
                        {"type": "tool_use", "id": "c_digest", "name": digest_alias, "input": {}},
                        {"type": "tool_use", "id": "c_ambig", "name": "dup", "input": {}},
                        {"type": "tool_use", "id": "c_missing", "name": "gone_tool", "input": {}}
                    ]
                },
                {
                    "role": "user",
                    "content": [
                        {"type": "tool_result", "tool_use_id": "c_exact", "content": [
                            {"type": "text", "text": "ok"},
                            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}
                        ]},
                        {"type": "tool_result", "tool_use_id": "c_folded", "content": [
                            {"type": "tool_reference", "tool_name": "create_issue"},
                            {"type": "tool_reference", "tool_name": "gone_tool"}
                        ]},
                        {"type": "tool_result", "tool_use_id": "c_ambig", "content": "ambiguous result"},
                        {"type": "tool_result", "tool_use_id": "c_missing", "content": "missing result"}
                    ]
                }
            ]
        })
        .as_object()
        .cloned()
        .unwrap_or_default();

        let rewritten = demote_unavailable_tool_references_if_changed(&params)
            .expect("mixed payload must rewrite");
        let assistant_blocks = rewritten["messages"][0]["content"]
            .as_array()
            .expect("assistant content array");
        assert_eq!(assistant_blocks[0]["type"], "tool_use");
        assert_eq!(assistant_blocks[0]["name"], "read");
        assert_eq!(assistant_blocks[1]["type"], "tool_use");
        assert_eq!(assistant_blocks[1]["name"], "read");
        assert_eq!(assistant_blocks[2]["type"], "tool_use");
        assert_eq!(assistant_blocks[2]["name"], "mcp_github_create_issue");
        assert_eq!(assistant_blocks[3]["type"], "tool_use");
        assert_eq!(assistant_blocks[3]["name"], "eval");
        // Ambiguous collision and missing tool are both demoted to text blocks.
        assert_eq!(assistant_blocks[4]["type"], "text");
        assert_eq!(assistant_blocks[5]["type"], "text");

        let user_blocks = rewritten["messages"][1]["content"]
            .as_array()
            .expect("user content array");
        // Image tool_result untouched.
        assert_eq!(user_blocks[0]["type"], "tool_result");
        assert_eq!(user_blocks[0]["content"][1]["type"], "image");
        // tool_reference renamed to mcp_github_create_issue and gone_tool stripped.
        assert_eq!(user_blocks[1]["type"], "tool_result");
        assert_eq!(user_blocks[1]["content"].as_array().map(Vec::len), Some(1));
        assert_eq!(
            user_blocks[1]["content"][0]["tool_name"],
            "mcp_github_create_issue"
        );
        // Demoted tool_results become text.
        assert_eq!(user_blocks[2]["type"], "text");
        assert_eq!(user_blocks[3]["type"], "text");

        // Predicate parity holds on this payload too.
        assert_eq!(
            has_replayable_tool_references(&params),
            demote_tool_reference_replay(&params) != params
        );
    }

    #[test]
    fn referenced_tool_becomes_resident_when_replay_is_demoted() {
        let params = json!({"tools":[{"name":"read","defer_loading":true},{"name":"write","defer_loading":true}],
            "messages":[{"role":"assistant","content":[
                {"type":"server_tool_use","id":"search","name":"tool_search_tool_bm25"},
                {"type":"tool_search_tool_result","tool_use_id":"search","content":{"tool_references":[{"type":"tool_reference","tool_name":"read"}]}}
            ]}]}).as_object().cloned().unwrap_or_default();
        let demoted = demote_tool_reference_replay(&params);
        assert_eq!(
            demoted["messages"][0]["content"].as_array().map(Vec::len),
            Some(1)
        );
        assert_eq!(demoted["messages"][0]["content"][0]["type"], "text");
        assert!(demoted["tools"][0].get("defer_loading").is_none());
        assert_eq!(demoted["tools"][1]["defer_loading"], true);
        assert_eq!(params["tools"][0]["defer_loading"], true);
    }

    fn build_bench_params(
        turns: usize,
        num_tools: usize,
        image_count: usize,
        image_bytes: usize,
        fuzzy_calls: bool,
    ) -> Map<String, Value> {
        use sha2::{Digest, Sha256};

        let tools: Vec<Value> = (0..num_tools)
            .map(|i| {
                json!({
                    "name": format!("mcp_srv_tool_{i:03}"),
                    "description": format!("Bench tool {i}"),
                    "input_schema": {
                        "type": "object",
                        "properties": { "arg": { "type": "string" } }
                    }
                })
            })
            .collect();

        let digest_alias = {
            let hash = hex::encode(Sha256::digest(b"mcp_srv_tool_007"));
            format!("clnt_{}", &hash[..12])
        };

        let base64_blob = "A".repeat(image_bytes);
        let mut messages = Vec::with_capacity(turns * 2);
        for turn in 0..turns {
            let tool_idx = turn % num_tools;
            let call_name = if fuzzy_calls {
                match turn % 4 {
                    0 => format!("mcp_srv_tool_{tool_idx:03}"),
                    1 => format!("MCP-SRV-TOOL-{tool_idx:03}"),
                    2 => format!("tool_{tool_idx:03}"),
                    _ => digest_alias.clone(),
                }
            } else {
                format!("mcp_srv_tool_{tool_idx:03}")
            };
            let call_id = format!("toolu_{turn:06}");
            messages.push(json!({
                "role": "assistant",
                "content": [{
                    "type": "tool_use",
                    "id": call_id,
                    "name": call_name,
                    "input": { "arg": "hello" }
                }]
            }));
            let mut result_items = vec![json!({
                "type": "text",
                "text": format!("result for turn {turn}")
            })];
            if turn < image_count {
                result_items.push(json!({
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": "image/png",
                        "data": base64_blob
                    }
                }));
            }
            messages.push(json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": call_id,
                    "content": result_items
                }]
            }));
        }

        let mut params = Map::new();
        params.insert("model".to_owned(), json!("claude-sonnet-4-5"));
        params.insert("tools".to_owned(), Value::Array(tools));
        params.insert("messages".to_owned(), Value::Array(messages));
        params
    }

    #[test]
    #[ignore]
    fn bench_anthropic_tool_reference_hot_paths() {
        use std::hint::black_box;
        use std::time::Instant;

        let scenarios = [
            (
                "1000t_200tools_4x4MB_exact",
                build_bench_params(1000, 200, 4, 4 * 1024 * 1024, false),
                5usize,
            ),
            (
                "1000t_200tools_0img_exact",
                build_bench_params(1000, 200, 0, 0, false),
                10usize,
            ),
            (
                "1000t_200tools_0img_fuzzy",
                build_bench_params(1000, 200, 0, 0, true),
                5usize,
            ),
        ];

        for (label, params, iters) in &scenarios {
            // Warmup
            let d = demote_tool_reference_replay(params);
            assert_eq!(has_replayable_tool_references(params), d != *params);
            black_box(demote_unavailable_tool_references_if_changed(params));

            let t_old_replay = Instant::now();
            for _ in 0..*iters {
                let demoted = demote_tool_reference_replay(black_box(params));
                black_box(demoted != *params);
            }
            let old_replay_us = t_old_replay.elapsed().as_micros() as f64 / (*iters as f64);

            let replay_iters = (*iters) * 200;
            let t_new_replay = Instant::now();
            for _ in 0..replay_iters {
                black_box(has_replayable_tool_references(black_box(params)));
            }
            let new_replay_us = t_new_replay.elapsed().as_micros() as f64 / (replay_iters as f64);

            let unavail_iters = (*iters) * 20;
            let t_unavail = Instant::now();
            for _ in 0..unavail_iters {
                black_box(demote_unavailable_tool_references_if_changed(black_box(
                    params,
                )));
            }
            let unavail_us = t_unavail.elapsed().as_micros() as f64 / (unavail_iters as f64);

            eprintln!(
                "BENCH_AFTER {label}: old_replay={old_replay_us:.1}us ({:.3}ms), new_replay={new_replay_us:.2}us ({:.1}x), unavail_pass={unavail_us:.1}us ({:.3}ms)",
                old_replay_us / 1000.0,
                old_replay_us / new_replay_us.max(0.001),
                unavail_us / 1000.0,
            );
        }
    }
}
