//! Port of senpi `packages/coding-agent/src/core/extensions/builtin/compaction/openai-remote-replay.ts`.
//!
//! The replay boundary of the OpenAI remote compaction: [`mark_openai_remote_replay_boundary`] seals
//! the checkpoint-owned messages in the context hook, and
//! [`rewrite_openai_payload_with_remote_compaction`] replaces exactly those items with the
//! provider's replacement input in the final payload. The session's brief (its first user message)
//! never rides inside that replacement: it stays verbatim, exactly once, beside it (senpi#8307).

use crate::{
    openai_remote_model::{
        OpenAiRemoteCompactionIdentity, is_openai_remote_compaction_model,
        matches_openai_remote_compaction_identity,
    },
    openai_remote_schema::{
        OpenAiRemoteCompactionDetails, OpenAiRemoteCompactionOrigin,
        get_openai_remote_compaction_details,
    },
};
use maho_ai::{
    api::{
        constrained_sampling::create_grammar_tool_input_properties,
        openai_responses::OPENAI_TOOL_CALL_PROVIDERS,
        openai_responses_shared::{
            ConvertResponsesMessagesOptions, convert_responses_messages_with_provenance,
        },
    },
    context_provenance::{CONTEXT_PROVENANCE_FIELD, ContextProvenance, get_context_provenance},
    types::{Context, Message, Model, Tool},
};
use maho_core::{
    messages::convert_to_llm,
    session_brief::find_session_brief,
    session_manager::{build_context_entries, session_entry_to_context_messages},
};
use serde_json::{Map, Value, json};

pub const OPENAI_REMOTE_REPLAY_BOUNDARY_SCOPE: &str = "openai-remote-replay";

struct RemoteCompactionCheckpoint {
    entry_id: String,
    index: usize,
    details: OpenAiRemoteCompactionDetails,
}

fn latest_remote_compaction(entries: &[Value]) -> Option<RemoteCompactionCheckpoint> {
    let (index, entry) = entries
        .iter()
        .enumerate()
        .rev()
        .find(|(_, entry)| entry.get("type").and_then(Value::as_str) == Some("compaction"))?;
    let details = entry
        .get("details")
        .and_then(get_openai_remote_compaction_details)?;
    Some(RemoteCompactionCheckpoint {
        entry_id: entry.get("id")?.as_str()?.into(),
        index,
        details,
    })
}

/// Whether the branch's latest compaction is an OpenAI remote checkpoint, the first thing
/// [`rewrite_openai_payload_with_remote_compaction`] needs before it does anything else.
pub fn has_remote_compaction_checkpoint(entries: &[Value]) -> bool {
    latest_remote_compaction(entries).is_some()
}

fn checkpoint_context_entries(
    entries: &[Value],
    remote: &RemoteCompactionCheckpoint,
) -> Vec<Value> {
    let checkpoint_entry_ids: std::collections::HashSet<&str> = entries
        .iter()
        .take(remote.index + 1)
        .filter_map(|entry| entry.get("id").and_then(Value::as_str))
        .collect();
    build_context_entries(entries, None)
        .into_iter()
        .filter(|entry| {
            entry
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| checkpoint_entry_ids.contains(id))
        })
        .collect()
}

/// The replay boundary [`mark_openai_remote_replay_boundary`] stamped onto the checkpoint-owned
/// messages: the remote compaction entry, then one entry per sealed Responses input item, in
/// order: the ordinal of the message it came from and the item itself. The session's brief is no
/// checkpoint item: it leaves the replaced region and leads it, so its sealed items are kept apart
/// as `pinned_brief_items` (senpi's `pinnedBrief` boundary, senpi#8307).
///
/// senpi's sealed items carry their boundary as non-enumerable request-local metadata into the
/// final payload, and a mismatched integrity fingerprint drops it. A typed `AgentMessage` and the
/// provider payload JSON cannot carry that metadata, so the boundary travels beside the request and
/// [`rewrite_openai_payload_with_remote_compaction`] proves it by item equality: an item a later
/// hook changed no longer equals its sealed form, exactly where senpi's fingerprint would mismatch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenAiRemoteReplayBoundary {
    pub compaction_entry_id: String,
    pub expected_ordinals: Vec<usize>,
    pub expected_items: Vec<Value>,
    /// The sealed items of the brief, sent verbatim in front of the replayed checkpoint.
    pub pinned_brief_items: Vec<Value>,
}

/// senpi `sessionBriefMatcher`: matches the context message that carries the session's first user
/// message (its brief), given the message and the id of the session entry it was projected from: the
/// newest compaction's pinned copy, or the brief's own message entry. The provider-compacted payload
/// never owns that message, so the brief stays verbatim and exactly once beside it (senpi#8307).
///
/// senpi 72fb5186f3 locates the holder through the session projection, never the raw path, so a
/// message the projection leaves out is not pinned back into context. `checkpoint_entries` head that
/// projection (the newest compaction, then its kept window), so the first user message they carry is
/// the one the branch's whole projection finds whenever the checkpoint holds one; a brief that only
/// comes after the checkpoint matches nothing inside it.
fn session_brief_matcher(checkpoint_entries: &[Value]) -> impl Fn(&Value, Option<&str>) -> bool {
    let projection: Vec<&Value> = checkpoint_entries.iter().collect();
    let holder_id =
        find_session_brief(&projection).and_then(|located| located.holder_id().map(str::to_owned));
    move |message: &Value, entry_id: Option<&str>| {
        holder_id.as_deref().is_some_and(|holder_id| {
            message.get("role").and_then(Value::as_str) == Some("user")
                && entry_id == Some(holder_id)
        })
    }
}

/// senpi `markOpenAiRemoteReplayBoundary`: mark the exact checkpoint-owned messages before later
/// context hooks run. `entry_ids` gives the typed session-entry stamp aligned with `messages`
/// (senpi's `SESSION_CONTEXT_ENTRY_ID`); it is called only once a checkpoint could match. The
/// markers carry entry identity, not payload values; they are sealed by the Responses converter
/// (`seal_context_provenance`), as upstream.
///
/// `tools` are the tool declarations the real request carries. The sealed items are compared with
/// the final payload items, so the baseline must convert freeform and grammar tool calls the way the
/// provider will (`custom_tool_call`, not `function_call`); senpi compares message fingerprints and
/// does not need them.
pub fn mark_openai_remote_replay_boundary(
    messages: Vec<Value>,
    entry_ids: impl FnOnce(&[Value]) -> Vec<Option<String>>,
    model: Option<&Model>,
    branch_entries: &[Value],
    tools: &[Tool],
) -> (Vec<Value>, Option<OpenAiRemoteReplayBoundary>) {
    let Some(model) = model.filter(|model| is_openai_remote_compaction_model(Some(*model))) else {
        return (messages, None);
    };
    let Some(remote) = latest_remote_compaction(branch_entries) else {
        return (messages, None);
    };
    let identity = OpenAiRemoteCompactionIdentity {
        provider: remote.details.provider.clone(),
        api: remote.details.api.clone(),
    };
    if remote.details.origin.is_none()
        || !matches_openai_remote_compaction_identity(model, &identity)
    {
        return (messages, None);
    }
    // One id per message: a compaction entry contributes its pinned first user message beside its summary.
    let checkpoint_entries = checkpoint_context_entries(branch_entries, &remote);
    let checkpoint_ids: Vec<String> = checkpoint_entries
        .iter()
        .flat_map(|entry| {
            let id = entry
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            session_entry_to_context_messages(entry)
                .into_iter()
                .map(move |_| id.clone())
        })
        .collect();
    if checkpoint_ids.is_empty() || messages.len() < checkpoint_ids.len() {
        return (messages, None);
    }
    let entry_ids = entry_ids(&messages);
    if !checkpoint_ids
        .iter()
        .enumerate()
        .all(|(index, id)| entry_ids.get(index).and_then(Option::as_deref) == Some(id.as_str()))
    {
        return (messages, None);
    }
    // The brief leaves the replaced region and leads it, after the checkpoint's system state
    // (senpi#8307). `replayed` is the checkpoint in replay order: each message's index in
    // `messages` and its ordinal in the replaced region, `None` for the brief.
    let checkpoint_len = checkpoint_ids.len();
    let is_brief = session_brief_matcher(&checkpoint_entries);
    let brief_index = (0..checkpoint_len).find(|&index| {
        is_brief(
            &messages[index],
            entry_ids.get(index).and_then(Option::as_deref),
        )
    });
    let mut replayed: Vec<(usize, Option<usize>)> = (0..checkpoint_len)
        .filter(|index| Some(*index) != brief_index)
        .enumerate()
        .map(|(ordinal, index)| (index, Some(ordinal)))
        .collect();
    if let Some(brief_index) = brief_index {
        let first_non_system = replayed
            .iter()
            .position(|&(index, _)| {
                messages[index].get("role").and_then(Value::as_str) != Some("system")
            })
            .unwrap_or(replayed.len());
        replayed.insert(first_non_system, (brief_index, None));
    }
    let mark = |expected_ordinals: &[usize],
                integrity: &std::collections::BTreeMap<Option<usize>, String>|
     -> Vec<Value> {
        replayed.iter().map(|&(index, ordinal)| {
            let mut marked = messages[index].clone();
            if let Some(object) = marked.as_object_mut() {
                // The brief carries no ordinal (senpi `-1`) and is told apart by `pinnedBrief`.
                let ordinal_field = ordinal.map_or(-1, |ordinal| ordinal as i64);
                let mut boundary = json!({"scope":OPENAI_REMOTE_REPLAY_BOUNDARY_SCOPE,"compactionEntryId":remote.entry_id,"ordinal":ordinal_field,"expectedOrdinals":expected_ordinals});
                if ordinal.is_none() { boundary["pinnedBrief"] = json!(true); }
                if let Some(integrity) = integrity.get(&ordinal) { boundary["integrity"] = json!(integrity); }
                object.insert(CONTEXT_PROVENANCE_FIELD.into(), boundary);
            }
            marked
        }).chain(messages[checkpoint_len..].iter().cloned()).collect()
    };
    // senpi converts the marked messages with `sealContextProvenance: true`: each boundary that
    // reaches a Responses input item is sealed with that message's fingerprint, and the ordinals
    // of the sealed items become the expected replay set.
    let (typed, provenance): (Vec<Message>, Vec<Option<ContextProvenance>>) =
        convert_to_llm(mark(&[], &std::collections::BTreeMap::new()))
            .into_iter()
            .filter_map(|message| {
                let provenance = get_context_provenance(&message).cloned();
                Some((serde_json::from_value(message).ok()?, provenance))
            })
            .unzip();
    let (items, item_provenance) = convert_responses_messages_with_provenance(
        model,
        &Context {
            system_prompt: None,
            messages: typed,
            tools: (!tools.is_empty()).then(|| tools.to_vec()),
            active_tool_names: None,
        },
        &OPENAI_TOOL_CALL_PROVIDERS
            .iter()
            .map(|provider| (*provider).to_owned())
            .collect(),
        &ConvertResponsesMessagesOptions {
            seal_context_provenance: Some(true),
            grammar_tool_input_properties: replay_boundary_grammar_tool_input_properties(
                model, tools,
            ),
            ..replay_boundary_conversion_options(model)
        },
        &provenance,
    );
    let mut expected_ordinals = Vec::new();
    let mut expected_items = Vec::new();
    let mut pinned_brief_items = Vec::new();
    let mut integrity = std::collections::BTreeMap::new();
    for (item, boundary) in items.into_iter().zip(item_provenance) {
        let Some(boundary) = boundary else {
            continue;
        };
        if boundary.get("scope").and_then(Value::as_str)
            != Some(OPENAI_REMOTE_REPLAY_BOUNDARY_SCOPE)
            || boundary.get("compactionEntryId").and_then(Value::as_str)
                != Some(remote.entry_id.as_str())
        {
            continue;
        }
        let Some(Value::String(sealed)) = boundary.get("integrity") else {
            continue;
        };
        // The brief is no checkpoint ordinal: its items stay beside the checkpoint.
        if boundary.get("pinnedBrief").and_then(Value::as_bool) == Some(true) {
            integrity.insert(None, sealed.clone());
            pinned_brief_items.push(item);
            continue;
        }
        let Some(ordinal) = boundary
            .get("ordinal")
            .and_then(Value::as_u64)
            .and_then(|ordinal| usize::try_from(ordinal).ok())
        else {
            continue;
        };
        integrity.insert(Some(ordinal), sealed.clone());
        expected_ordinals.push(ordinal);
        expected_items.push(item);
    }
    if expected_ordinals.is_empty() {
        return (messages, None);
    }
    let marked = mark(&expected_ordinals, &integrity);
    (
        marked,
        Some(OpenAiRemoteReplayBoundary {
            compaction_entry_id: remote.entry_id,
            expected_ordinals,
            expected_items,
            pinned_brief_items,
        }),
    )
}

const MISSING_REMOTE_REPLAY_ORIGIN_REASON: &str = "missing-remote-replay-origin-provenance";
const REMOTE_REPLAY_ORIGIN_MISMATCH_REASON: &str = "remote-replay-origin-mismatch";
const UNPROVEN_REMOTE_REPLAY_BOUNDARY_REASON: &str = "unproven-remote-replay-boundary";

/// senpi `leadingPromptMessages(...).length`: the leading system/developer items.
fn leading_prompt_message_count(input: &[Value]) -> usize {
    input
        .iter()
        .take_while(|item| {
            matches!(
                item.get("role").and_then(Value::as_str),
                Some("system" | "developer")
            )
        })
        .count()
}

/// senpi `withoutExplicitCopies`: drop a provider-retained copy of a message the payload already
/// carries explicitly, such as the pinned brief.
fn without_explicit_copies(
    replacement_input: Vec<Map<String, Value>>,
    explicit: &[Value],
) -> Vec<Map<String, Value>> {
    replacement_input
        .into_iter()
        .filter(|item| {
            item.get("role").and_then(Value::as_str) != Some("user")
                || !explicit
                    .iter()
                    .any(|explicit| explicit.get("content") == item.get("content"))
        })
        .collect()
}

/// senpi `rewriteOpenAiPayloadWithRemoteCompaction`: replace the checkpoint-owned input items of
/// the final provider payload with the stored remote replacement input. The replacement happens
/// only when the latest remote checkpoint matches the model identity and the current request
/// origin, and the payload carries exactly the items [`mark_openai_remote_replay_boundary`] sealed
/// for that checkpoint, at the position right after the leading prompt messages and the pinned
/// brief. The brief items stay in front of the replacement, and a provider-retained user item equal
/// to one of them is dropped, so the brief is sent verbatim exactly once (senpi#8307). Anything
/// else emits a `remote_fallback` event and leaves the payload untouched (`None`).
///
/// `boundary` is the side-channel form of senpi's per-item provenance (see
/// [`OpenAiRemoteReplayBoundary`]): a sealed item is proven when the payload item equals it.
pub fn rewrite_openai_payload_with_remote_compaction(
    payload: &Value,
    model: Option<&Model>,
    branch_entries: &[Value],
    origin: Option<&OpenAiRemoteCompactionOrigin>,
    boundary: Option<&OpenAiRemoteReplayBoundary>,
    emit: &dyn Fn(Value),
) -> Option<Value> {
    let model = model.filter(|model| is_openai_remote_compaction_model(Some(*model)))?;
    let payload_input = payload.as_object()?.get("input")?.as_array()?;
    let remote = latest_remote_compaction(branch_entries)?;
    let fallback = |reason: &str| {
        emit(
            json!({"version":1,"action":"remote_fallback","route":"builtin.compaction.openai_remote","requestId":format!("replay:{}", remote.entry_id),"modelId":model.id,"reason":reason}),
        );
    };
    let identity = OpenAiRemoteCompactionIdentity {
        provider: remote.details.provider.clone(),
        api: remote.details.api.clone(),
    };
    if !matches_openai_remote_compaction_identity(model, &identity) {
        fallback("remote-replay-identity-mismatch");
        return None;
    }
    let (Some(persisted), Some(current)) = (remote.details.origin.as_ref(), origin) else {
        fallback(MISSING_REMOTE_REPLAY_ORIGIN_REASON);
        return None;
    };
    if persisted != current {
        fallback(REMOTE_REPLAY_ORIGIN_MISMATCH_REASON);
        return None;
    }
    let boundary = boundary.filter(|boundary| boundary.compaction_entry_id == remote.entry_id);
    let prompt_end = leading_prompt_message_count(payload_input);
    // The brief's items lead the checkpoint (senpi `isPinnedBriefItem`): they are skipped only while
    // the payload still carries exactly the sealed ones.
    let pinned_brief_items = boundary
        .map(|boundary| boundary.pinned_brief_items.as_slice())
        .unwrap_or_default();
    let checkpoint_start = if payload_input[prompt_end..].starts_with(pinned_brief_items) {
        prompt_end + pinned_brief_items.len()
    } else {
        prompt_end
    };
    let Some(expected) = boundary
        .map(|boundary| boundary.expected_items.as_slice())
        .filter(|expected| {
            !expected.is_empty()
                && payload_input.len() >= checkpoint_start + expected.len()
                && payload_input[checkpoint_start..checkpoint_start + expected.len()] == **expected
                // senpi `allBoundaries.length !== expectedOrdinals.length`: no sealed item may be
                // carried a second time past the replaced prefix. senpi tells copies apart by
                // object identity; here only an item with its own `id` or `call_id` is provably
                // the same item, since two user turns with equal text convert to equal items.
                && !payload_input[checkpoint_start + expected.len()..]
                    .iter()
                    .any(|item| {
                        (item.get("id").is_some() || item.get("call_id").is_some())
                            && expected.contains(item)
                    })
        })
    else {
        fallback(UNPROVEN_REMOTE_REPLAY_BOUNDARY_REASON);
        return None;
    };
    let input: Vec<Value> = payload_input[..checkpoint_start]
        .iter()
        .filter(|item| item.is_object())
        .cloned()
        .chain(
            without_explicit_copies(
                remote.details.replacement_input,
                &payload_input[prompt_end..checkpoint_start],
            )
            .into_iter()
            .map(Value::Object),
        )
        .chain(
            payload_input[checkpoint_start + expected.len()..]
                .iter()
                .filter(|item| item.is_object())
                .cloned(),
        )
        .collect();
    emit(
        json!({"version":1,"action":"remote_payload_rewritten","route":"builtin.compaction.openai_remote","modelId":model.id,"compactionEntryId":remote.entry_id,"inputItemCount":input.len()}),
    );
    let mut rewritten = payload.as_object()?.clone();
    rewritten.insert("input".into(), Value::Array(input));
    Some(Value::Object(rewritten))
}

/// senpi `replayBoundaryConversionOptions`: the codex converter omits the system prompt and keeps
/// text signatures, so the sealed baseline matches what that provider converts.
fn replay_boundary_conversion_options(model: &Model) -> ConvertResponsesMessagesOptions {
    if model.api == "openai-codex-responses" {
        ConvertResponsesMessagesOptions {
            include_system_prompt: Some(false),
            preserve_text_signatures: Some(true),
            ..ConvertResponsesMessagesOptions::default()
        }
    } else {
        ConvertResponsesMessagesOptions::default()
    }
}

/// The grammar tool input properties the Responses providers derive from the declared tools
/// (`createGrammarToolInputProperties` with the model's `supportsOpenAIGrammarTools` compat). A tool
/// whose grammar the provider would reject contributes nothing; that request fails before any
/// payload exists.
fn replay_boundary_grammar_tool_input_properties(
    model: &Model,
    tools: &[Tool],
) -> std::collections::BTreeMap<String, String> {
    let supports_openai_grammar_tools = model
        .compat
        .as_ref()
        .and_then(|compat| compat.0.get("supportsOpenAIGrammarTools"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    create_grammar_tool_input_properties(Some(tools), supports_openai_grammar_tools)
        .unwrap_or_default()
}

#[cfg(test)]
mod replay_boundary_tests {
    use super::*;
    use crate::openai_remote_schema::OPENAI_REMOTE_COMPACTION_SCHEMA;

    fn model() -> Model {
        serde_json::from_value(json!({"id":"m","name":"m","provider":"openai","api":"openai-responses","baseUrl":"https://api.openai.com/v1","reasoning":false,"input":["text"],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":10000,"maxTokens":8000})).expect("model fixture")
    }

    /// A session whose compaction `c` kept the entries from `b` on. `a`, the brief, was compacted
    /// away, so the compaction pins it as `firstUserMessage` (senpi#8305).
    fn branch() -> Vec<Value> {
        let details = json!({"schema":OPENAI_REMOTE_COMPACTION_SCHEMA,"mode":"openai-remote","provider":"openai","api":"openai-responses","transport":"compact-endpoint","modelId":"m","responseId":"r","createdAt":1,"requestInputItemCount":2,"retainedInputItemCount":1,"replacementInput":[{"type":"compaction","encrypted_content":"x"}],"origin":{"endpoint":"https://api.openai.com/v1","trustDomain":"https://api.openai.com","authTenantFingerprint":"sha256:abc"}});
        vec![
            json!({"type":"message","id":"a","parentId":null,"timestamp":"1970-01-01T00:00:00.000Z","message":{"role":"user","content":"old","timestamp":0}}),
            json!({"type":"message","id":"b","parentId":"a","timestamp":"1970-01-01T00:00:00.000Z","message":{"role":"user","content":"kept","timestamp":0}}),
            json!({"type":"compaction","id":"c","parentId":"b","timestamp":"1970-01-01T00:00:00.000Z","summary":"s","firstKeptEntryId":"b","tokensBefore":5,"firstUserMessage":{"entryId":"a","message":{"role":"user","content":"old","timestamp":0}},"details":details}),
            json!({"type":"message","id":"d","parentId":"c","timestamp":"1970-01-01T00:00:00.000Z","message":{"role":"user","content":"new","timestamp":0}}),
        ]
    }

    /// The same session written before the brief was pinned: the compaction carries no
    /// `firstUserMessage`.
    fn unpinned_branch() -> Vec<Value> {
        let mut branch = branch();
        branch[2]
            .as_object_mut()
            .expect("compaction entry")
            .remove("firstUserMessage");
        branch
    }

    /// The compaction pinned nothing and its kept window holds an assistant reply only; the next
    /// user message comes after the checkpoint, so no brief lives inside the replaced region.
    fn assistant_only_branch() -> Vec<Value> {
        let mut branch = unpinned_branch();
        let usage = json!({"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}});
        branch[1] = json!({"type":"message","id":"b","parentId":"a","timestamp":"1970-01-01T00:00:00.000Z","message":{"role":"assistant","content":[{"type":"text","text":"kept"}],"api":"openai-responses","provider":"openai","model":"m","usage":usage,"stopReason":"stop","timestamp":0}});
        branch
    }

    fn context(branch: &[Value]) -> (Vec<Value>, Vec<Option<String>>) {
        build_context_entries(branch, None)
            .iter()
            .flat_map(|entry| {
                session_entry_to_context_messages(entry)
                    .into_iter()
                    .map(|message| (message, entry["id"].as_str().map(str::to_owned)))
            })
            .unzip()
    }

    #[test]
    fn marks_checkpoint_owned_prefix_with_entry_identity() {
        let branch = branch();
        let (messages, entry_ids) = context(&branch);
        // One id per projected message: the compaction pins the brief beside its summary.
        assert_eq!(
            entry_ids,
            ["c", "c", "b", "d"].map(|id| Some(id.to_owned())).to_vec()
        );
        let (marked, boundary) = mark_openai_remote_replay_boundary(
            messages,
            |_| entry_ids,
            Some(&model()),
            &branch,
            &[],
        );
        assert_eq!(
            boundary,
            Some(OpenAiRemoteReplayBoundary {
                compaction_entry_id: "c".into(),
                expected_ordinals: vec![0, 1],
                expected_items: vec![
                    json!({"role":"user","content":[{"type":"input_text","text":format!("{}s{}", maho_core::messages::COMPACTION_SUMMARY_PREFIX, maho_core::messages::COMPACTION_SUMMARY_SUFFIX)}]}),
                    json!({"role":"user","content":[{"type":"input_text","text":"kept"}]}),
                ],
                pinned_brief_items: vec![
                    json!({"role":"user","content":[{"type":"input_text","text":"old"}]}),
                ],
            })
        );
        // The brief leads the checkpoint but is no ordinal of it: it stays beside the checkpoint
        // instead of inside the provider's replacement (senpi#8307).
        let brief = &marked[0][CONTEXT_PROVENANCE_FIELD];
        assert_eq!(brief["ordinal"], -1);
        assert_eq!(brief["pinnedBrief"], true);
        assert!(brief["integrity"].is_string());
        assert_eq!(marked[1][CONTEXT_PROVENANCE_FIELD]["ordinal"], 0);
        assert_eq!(
            marked[2][CONTEXT_PROVENANCE_FIELD]["expectedOrdinals"],
            json!([0, 1])
        );
        assert!(marked[2][CONTEXT_PROVENANCE_FIELD]["integrity"].is_string());
        assert!(marked[3].get(CONTEXT_PROVENANCE_FIELD).is_none());
    }

    #[test]
    fn the_first_user_message_the_projection_carries_leads_an_unpinned_checkpoint() {
        // A compaction written before the brief was pinned: `a` is gone from the projection, so the
        // first user message the model still sees is the kept `b`, not the raw path's first message
        // (senpi 72fb5186f3).
        let branch = unpinned_branch();
        let (messages, entry_ids) = context(&branch);
        assert_eq!(
            entry_ids,
            ["c", "b", "d"].map(|id| Some(id.to_owned())).to_vec()
        );
        let (marked, boundary) = mark_openai_remote_replay_boundary(
            messages,
            |_| entry_ids,
            Some(&model()),
            &branch,
            &[],
        );
        let boundary = boundary.expect("the unpinned checkpoint is still marked");
        let kept = json!({"role":"user","content":[{"type":"input_text","text":"kept"}]});
        assert_eq!(boundary.expected_ordinals, vec![0]);
        assert_eq!(boundary.pinned_brief_items, vec![kept.clone()]);
        // The brief moves in front of the summary it followed.
        assert_eq!(marked[0]["content"], "kept");
        assert_eq!(marked[0][CONTEXT_PROVENANCE_FIELD]["pinnedBrief"], true);
        assert_eq!(marked[1]["role"], "compactionSummary");
        assert_eq!(marked[1][CONTEXT_PROVENANCE_FIELD]["ordinal"], 0);
        assert!(marked[2].get(CONTEXT_PROVENANCE_FIELD).is_none());
        // The replay still holds: the brief is sent verbatim in front of the provider's checkpoint.
        let (rewritten, _) = rewrite_on(
            &branch,
            &request_payload(&marked, &[]),
            Some(&origin()),
            Some(&boundary),
        );
        assert_eq!(
            rewritten,
            Some(json!({"model":"m","input":[
                {"role":"developer","content":"prompt"},
                kept,
                {"type":"compaction","encrypted_content":"x"},
                {"role":"user","content":[{"type":"input_text","text":"new"}]},
            ],"stream":true}))
        );
    }

    #[test]
    fn the_brief_matcher_holds_only_the_user_message_of_the_projections_first_user_entry() {
        let user = json!({"role":"user","content":"x","timestamp":0});
        let summary =
            json!({"role":"compactionSummary","summary":"s","tokensBefore":5,"timestamp":0});
        let checkpoint = |branch: &[Value]| {
            let remote = latest_remote_compaction(branch).expect("remote checkpoint");
            checkpoint_context_entries(branch, &remote)
        };
        // A pinned compaction holds the brief: its pinned user message, not its summary or the
        // kept window's messages.
        let pinned_entries = checkpoint(&branch());
        let pinned = session_brief_matcher(&pinned_entries);
        assert!(pinned(&user, Some("c")));
        assert!(!pinned(&summary, Some("c")));
        assert!(!pinned(&user, Some("b")));
        assert!(!pinned(&user, None));
        // Without the pin the first user message the kept window carries is the brief.
        let unpinned_entries = checkpoint(&unpinned_branch());
        let unpinned = session_brief_matcher(&unpinned_entries);
        assert!(unpinned(&user, Some("b")));
        assert!(!unpinned(&user, Some("c")));
        // A checkpoint with no user message holds no brief: it comes after the checkpoint.
        let assistant_only_entries = checkpoint(&assistant_only_branch());
        let none = session_brief_matcher(&assistant_only_entries);
        assert!(!none(&user, Some("b")));
        assert!(!none(&user, Some("c")));
        assert!(!none(&user, Some("d")));
    }

    #[test]
    fn a_checkpoint_without_a_user_message_has_no_brief_and_replays_as_before() {
        let branch = assistant_only_branch();
        let (messages, entry_ids) = context(&branch);
        let (marked, boundary) = mark_openai_remote_replay_boundary(
            messages.clone(),
            |_| entry_ids,
            Some(&model()),
            &branch,
            &[],
        );
        let boundary = boundary.expect("the checkpoint is marked");
        assert_eq!(boundary.expected_ordinals, vec![0, 1]);
        assert!(boundary.pinned_brief_items.is_empty());
        // Nothing moved: the checkpoint messages only gained their boundary.
        let unmarked: Vec<Value> = marked
            .iter()
            .cloned()
            .map(|mut message| {
                if let Some(object) = message.as_object_mut() {
                    object.remove(CONTEXT_PROVENANCE_FIELD);
                }
                message
            })
            .collect();
        assert_eq!(unmarked, messages);
        let (rewritten, _) = rewrite_on(
            &branch,
            &request_payload(&marked, &[]),
            Some(&origin()),
            Some(&boundary),
        );
        assert_eq!(
            rewritten,
            Some(json!({"model":"m","input":[
                {"role":"developer","content":"prompt"},
                {"type":"compaction","encrypted_content":"x"},
                {"role":"user","content":[{"type":"input_text","text":"new"}]},
            ],"stream":true}))
        );
    }

    fn origin() -> OpenAiRemoteCompactionOrigin {
        OpenAiRemoteCompactionOrigin {
            endpoint: "https://api.openai.com/v1".into(),
            trust_domain: "https://api.openai.com".into(),
            auth_tenant_fingerprint: "sha256:abc".into(),
        }
    }

    /// The final payload the provider would send: leading prompt, the brief, the sealed checkpoint
    /// items, then the post-checkpoint turn.
    fn sealed_payload(boundary: &OpenAiRemoteReplayBoundary) -> Value {
        let mut input = vec![json!({"role":"developer","content":"prompt"})];
        input.extend(boundary.pinned_brief_items.iter().cloned());
        input.extend(boundary.expected_items.iter().cloned());
        input.push(json!({"role":"user","content":[{"type":"input_text","text":"new"}]}));
        json!({"model":"m","input":input,"stream":true})
    }

    /// The provider request for `messages`: the leading prompt, then the messages converted with the
    /// declared `tools` the way the provider converts them.
    fn request_payload(messages: &[Value], tools: &[Tool]) -> Value {
        let typed: Vec<Message> = convert_to_llm(messages.to_vec())
            .into_iter()
            .map(|message| serde_json::from_value(message).expect("llm message"))
            .collect();
        let mut input = vec![json!({"role":"developer","content":"prompt"})];
        input.extend(
            maho_ai::api::openai_responses_shared::convert_responses_messages(
                &model(),
                &Context {
                    system_prompt: None,
                    messages: typed,
                    tools: (!tools.is_empty()).then(|| tools.to_vec()),
                    active_tool_names: None,
                },
                &OPENAI_TOOL_CALL_PROVIDERS
                    .iter()
                    .map(|provider| (*provider).to_owned())
                    .collect(),
                &ConvertResponsesMessagesOptions::default(),
            ),
        );
        json!({"model":"m","input":input,"stream":true})
    }

    fn rewrite(
        payload: &Value,
        origin: Option<&OpenAiRemoteCompactionOrigin>,
        boundary: Option<&OpenAiRemoteReplayBoundary>,
    ) -> (Option<Value>, Vec<Value>) {
        rewrite_on(&branch(), payload, origin, boundary)
    }

    fn rewrite_on(
        branch: &[Value],
        payload: &Value,
        origin: Option<&OpenAiRemoteCompactionOrigin>,
        boundary: Option<&OpenAiRemoteReplayBoundary>,
    ) -> (Option<Value>, Vec<Value>) {
        let events = std::cell::RefCell::new(Vec::new());
        let rewritten = rewrite_openai_payload_with_remote_compaction(
            payload,
            Some(&model()),
            branch,
            origin,
            boundary,
            &|data| events.borrow_mut().push(data),
        );
        (rewritten, events.into_inner())
    }

    /// The marker over the branch's own context, as the context hook runs it.
    fn mark_context(branch: &[Value]) -> (Vec<Value>, Option<OpenAiRemoteReplayBoundary>) {
        let (messages, entry_ids) = context(branch);
        mark_openai_remote_replay_boundary(messages, |_| entry_ids, Some(&model()), branch, &[])
    }

    fn sealed_boundary() -> OpenAiRemoteReplayBoundary {
        mark_context(&branch()).1.expect("sealed boundary")
    }

    #[test]
    fn sealed_checkpoint_items_are_replaced_by_the_remote_replacement_input() {
        let boundary = sealed_boundary();
        let (rewritten, events) =
            rewrite(&sealed_payload(&boundary), Some(&origin()), Some(&boundary));
        // The brief stays in front of the provider's replacement instead of inside it (senpi#8307).
        assert_eq!(
            rewritten,
            Some(json!({"model":"m","input":[
                {"role":"developer","content":"prompt"},
                {"role":"user","content":[{"type":"input_text","text":"old"}]},
                {"type":"compaction","encrypted_content":"x"},
                {"role":"user","content":[{"type":"input_text","text":"new"}]},
            ],"stream":true}))
        );
        assert_eq!(
            events,
            vec![
                json!({"version":1,"action":"remote_payload_rewritten","route":"builtin.compaction.openai_remote","modelId":"m","compactionEntryId":"c","inputItemCount":4})
            ]
        );
    }

    #[test]
    fn the_pinned_brief_is_sent_verbatim_beside_the_checkpoint_exactly_once() {
        // The compact endpoint retains the request's user messages beside its compaction item, the
        // brief's copy included.
        let retained = |text: &str| json!({"type":"message","role":"user","content":[{"type":"input_text","text":text}]});
        let mut branch = branch();
        branch[2]["details"]["replacementInput"] = json!([
            retained("old"),
            retained("kept"),
            {"type":"compaction","encrypted_content":"x"},
        ]);
        let (marked, boundary) = mark_context(&branch);
        let boundary = boundary.expect("sealed boundary");
        // The request is what the provider converts from the marked context.
        let (rewritten, events) = rewrite_on(
            &branch,
            &request_payload(&marked, &[]),
            Some(&origin()),
            Some(&boundary),
        );
        assert_eq!(
            rewritten,
            Some(json!({"model":"m","input":[
                {"role":"developer","content":"prompt"},
                {"role":"user","content":[{"type":"input_text","text":"old"}]},
                retained("kept"),
                {"type":"compaction","encrypted_content":"x"},
                {"role":"user","content":[{"type":"input_text","text":"new"}]},
            ],"stream":true}))
        );
        assert_eq!(events[0]["action"], "remote_payload_rewritten");
        assert_eq!(events[0]["inputItemCount"], 5);
    }

    #[test]
    fn a_hook_changed_brief_item_is_unproven_and_never_replaced() {
        let boundary = sealed_boundary();
        let mut payload = sealed_payload(&boundary);
        payload["input"][1]["content"][0]["text"] = json!("edited by a later context hook");
        let (rewritten, events) = rewrite(&payload, Some(&origin()), Some(&boundary));
        assert_eq!(rewritten, None);
        assert_eq!(events[0]["reason"], "unproven-remote-replay-boundary");
    }

    #[test]
    fn a_hook_changed_checkpoint_item_is_unproven_and_never_replaced() {
        let boundary = sealed_boundary();
        let mut payload = sealed_payload(&boundary);
        payload["input"][2]["content"][0]["text"] = json!("edited by a later context hook");
        let (rewritten, events) = rewrite(&payload, Some(&origin()), Some(&boundary));
        assert_eq!(rewritten, None);
        assert_eq!(events[0]["reason"], "unproven-remote-replay-boundary");
        assert_eq!(events[0]["requestId"], "replay:c");
        // Raw provider items with no sealed boundary never authorize replacement either.
        let (rewritten, events) = rewrite(&sealed_payload(&boundary), Some(&origin()), None);
        assert_eq!(rewritten, None);
        assert_eq!(events[0]["reason"], "unproven-remote-replay-boundary");
    }

    #[test]
    fn a_sealed_item_repeated_after_the_boundary_is_unproven() {
        let call =
            json!({"type":"function_call","call_id":"call_1","name":"read","arguments":"{}"});
        let boundary = OpenAiRemoteReplayBoundary {
            compaction_entry_id: "c".into(),
            expected_ordinals: vec![0, 1],
            expected_items: vec![
                json!({"role":"user","content":[{"type":"input_text","text":"continue"}]}),
                call.clone(),
            ],
            pinned_brief_items: vec![],
        };
        let mut payload = sealed_payload(&boundary);
        payload["input"]
            .as_array_mut()
            .expect("payload input")
            .push(call);
        let (rewritten, events) = rewrite(&payload, Some(&origin()), Some(&boundary));
        assert_eq!(rewritten, None);
        assert_eq!(events[0]["reason"], "unproven-remote-replay-boundary");
        // An equal user turn with no item identity is a new turn, not a copy.
        let mut payload = sealed_payload(&boundary);
        payload["input"]
            .as_array_mut()
            .expect("payload input")
            .push(boundary.expected_items[0].clone());
        let (rewritten, events) = rewrite(&payload, Some(&origin()), Some(&boundary));
        assert!(rewritten.is_some());
        assert_eq!(events[0]["action"], "remote_payload_rewritten");
    }

    #[test]
    fn replay_requires_the_persisted_origin() {
        let boundary = sealed_boundary();
        let payload = sealed_payload(&boundary);
        let (rewritten, events) = rewrite(&payload, None, Some(&boundary));
        assert_eq!(rewritten, None);
        assert_eq!(
            events[0]["reason"],
            "missing-remote-replay-origin-provenance"
        );
        let other = OpenAiRemoteCompactionOrigin {
            auth_tenant_fingerprint: "sha256:other".into(),
            ..origin()
        };
        let (rewritten, events) = rewrite(&payload, Some(&other), Some(&boundary));
        assert_eq!(rewritten, None);
        assert_eq!(events[0]["reason"], "remote-replay-origin-mismatch");
    }

    fn apply_patch_tool() -> Tool {
        Tool {
            name: "apply_patch".into(),
            description: "patch".into(),
            parameters: json!({"type":"object"}),
            output_schema: None,
            freeform: Some(maho_ai::types::FreeformToolFormat {
                kind: "grammar".into(),
                syntax: "lark".into(),
                definition: "start: /.+/".into(),
            }),
            constrained_sampling: None,
        }
    }

    /// The checkpoint keeps an `apply_patch` call and its result after the summary.
    fn apply_patch_branch() -> Vec<Value> {
        let mut branch = branch();
        let usage = json!({"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}});
        branch.insert(
            2,
            json!({"type":"message","id":"b1","parentId":"b","timestamp":"1970-01-01T00:00:00.000Z","message":{"role":"assistant","content":[{"type":"toolCall","id":"call_1","name":"apply_patch","arguments":{"input":"*** Begin Patch\n*** End Patch"}}],"api":"openai-responses","provider":"openai","model":"m","usage":usage,"stopReason":"toolUse","timestamp":0}}),
        );
        branch.insert(
            3,
            json!({"type":"message","id":"b2","parentId":"b1","timestamp":"1970-01-01T00:00:00.000Z","message":{"role":"toolResult","toolCallId":"call_1","toolName":"apply_patch","content":[{"type":"text","text":"Done"}],"isError":false,"timestamp":0}}),
        );
        branch[4]["parentId"] = json!("b2");
        branch
    }

    #[test]
    fn a_kept_freeform_tool_call_is_sealed_as_the_request_converts_it() {
        let branch = apply_patch_branch();
        let tools = vec![apply_patch_tool()];
        let (messages, entry_ids) = context(&branch);
        // The provider request: the same messages, converted with the declared tools.
        let payload = request_payload(&messages, &tools);
        assert!(
            payload["input"]
                .as_array()
                .expect("payload input")
                .iter()
                .any(|item| item["type"] == "custom_tool_call")
        );

        let boundary = mark_openai_remote_replay_boundary(
            messages.clone(),
            |_| entry_ids.clone(),
            Some(&model()),
            &branch,
            &tools,
        )
        .1
        .expect("sealed boundary");
        assert_eq!(boundary.expected_ordinals, vec![0, 1, 2, 3]);
        let events = std::cell::RefCell::new(Vec::new());
        let rewritten = rewrite_openai_payload_with_remote_compaction(
            &payload,
            Some(&model()),
            &branch,
            Some(&origin()),
            Some(&boundary),
            &|data| events.borrow_mut().push(data),
        );
        assert_eq!(
            rewritten,
            Some(json!({"model":"m","input":[
                {"role":"developer","content":"prompt"},
                {"role":"user","content":[{"type":"input_text","text":"old"}]},
                {"type":"compaction","encrypted_content":"x"},
                {"role":"user","content":[{"type":"input_text","text":"new"}]},
            ],"stream":true}))
        );
        assert_eq!(events.into_inner()[0]["action"], "remote_payload_rewritten");

        // A baseline converted without the declarations seals `function_call` and never matches.
        let undeclared = mark_openai_remote_replay_boundary(
            messages,
            |_| entry_ids,
            Some(&model()),
            &branch,
            &[],
        )
        .1
        .expect("sealed boundary");
        let events = std::cell::RefCell::new(Vec::new());
        assert_eq!(
            rewrite_openai_payload_with_remote_compaction(
                &payload,
                Some(&model()),
                &branch,
                Some(&origin()),
                Some(&undeclared),
                &|data| events.borrow_mut().push(data),
            ),
            None
        );
        assert_eq!(
            events.into_inner()[0]["reason"],
            "unproven-remote-replay-boundary"
        );
    }

    #[test]
    fn the_newest_compaction_entry_alone_decides_the_checkpoint() {
        let entry = |value: &Value| maho_ext_api::SessionEntry {
            id: value["id"].as_str().unwrap_or_default().to_owned(),
            parent_id: value["parentId"].as_str().map(str::to_owned),
            timestamp: value["timestamp"].as_str().unwrap_or_default().to_owned(),
            kind: value["type"].as_str().unwrap_or_default().to_owned(),
            data: value.clone(),
        };
        let remote = branch();
        let mut local_after = remote.clone();
        local_after.push(json!({"type":"compaction","id":"e","parentId":"d","timestamp":"1970-01-01T00:00:00.000Z","summary":"local","firstKeptEntryId":"d","tokensBefore":5}));
        let mut remote_after_local = local_after.clone();
        remote_after_local.push(json!({"type":"message","id":"f","parentId":"e","timestamp":"1970-01-01T00:00:00.000Z","message":{"role":"user","content":"x","timestamp":0}}));
        remote_after_local.push(remote[2].clone());
        let no_compaction: Vec<Value> = remote
            .iter()
            .filter(|value| value["type"] != "compaction")
            .cloned()
            .collect();
        for (values, expected) in [
            (remote, true),
            (local_after, false),
            (remote_after_local, true),
            (no_compaction, false),
            (Vec::new(), false),
        ] {
            let entries: Vec<_> = values.iter().map(entry).collect();
            let newest = entries
                .iter()
                .rev()
                .find(|entry| entry.kind == "compaction")
                .cloned();
            let branch_values: Vec<Value> = entries
                .into_iter()
                .map(crate::speculative::branch_entry_value)
                .collect();
            assert_eq!(has_remote_compaction_checkpoint(&branch_values), expected);
            assert_eq!(
                newest.is_some_and(|newest| has_remote_compaction_checkpoint(&[
                    crate::speculative::branch_entry_value(newest)
                ])),
                expected
            );
        }
    }

    #[test]
    fn only_a_remote_latest_compaction_is_a_checkpoint() {
        let mut branch = branch();
        assert!(has_remote_compaction_checkpoint(&branch));
        branch.push(json!({"type":"compaction","id":"e","parentId":"d","timestamp":"1970-01-01T00:00:00.000Z","summary":"local","firstKeptEntryId":"d","tokensBefore":5}));
        assert!(!has_remote_compaction_checkpoint(&branch));
        assert!(!has_remote_compaction_checkpoint(&[]));
    }

    #[test]
    fn misaligned_entry_ids_leave_messages_unmarked() {
        let branch = branch();
        let (messages, mut entry_ids) = context(&branch);
        entry_ids[1] = None;
        assert_eq!(
            mark_openai_remote_replay_boundary(
                messages.clone(),
                |_| entry_ids,
                Some(&model()),
                &branch,
                &[]
            ),
            (messages, None)
        );
    }

    #[test]
    fn entry_ids_are_read_only_once_a_remote_checkpoint_can_match() {
        let branch = branch();
        let (messages, entry_ids) = context(&branch);
        let unread = |_: &[Value]| -> Vec<Option<String>> { panic!("entry ids read") };
        let mut local = model();
        local.provider = "anthropic".into();
        local.api = "anthropic-messages".into();
        assert_eq!(
            mark_openai_remote_replay_boundary(
                messages.clone(),
                unread,
                Some(&local),
                &branch,
                &[]
            ),
            (messages.clone(), None)
        );
        assert_eq!(
            mark_openai_remote_replay_boundary(messages.clone(), unread, None, &branch, &[]),
            (messages.clone(), None)
        );
        let local_branch = &branch[..2];
        assert_eq!(
            mark_openai_remote_replay_boundary(
                messages.clone(),
                unread,
                Some(&model()),
                local_branch,
                &[]
            ),
            (messages.clone(), None)
        );
        let reads = std::cell::Cell::new(0);
        let boundary = mark_openai_remote_replay_boundary(
            messages,
            |seen: &[Value]| {
                reads.set(reads.get() + 1);
                assert_eq!(seen.len(), entry_ids.len());
                entry_ids
            },
            Some(&model()),
            &branch,
            &[],
        )
        .1;
        assert_eq!(reads.get(), 1);
        assert_eq!(boundary, Some(sealed_boundary()));
    }
}
