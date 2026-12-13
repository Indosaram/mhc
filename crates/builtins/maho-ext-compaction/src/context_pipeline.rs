use crate::{
    context_reduction::{ReduceContextOptions, reduce_context_messages},
    context_reduction_frontier::{ContextReductionState, reduce_context_with_frontier},
    emergency_prune::{EmergencyPruneLatch, engaged_emergency_prune},
    openai_remote::{OpenAiRemoteReplayBoundary, mark_openai_remote_replay_boundary},
    orchestration::{admit_owned_context_tool_results_tracked, inject_token_budget_reminder},
    overflow_retry::estimate_total_tokens,
    repair_tool_pairs::repair_orphaned_tool_results,
};
use maho_ai::types::{Message, StopReason};
use serde_json::Value;
use std::borrow::Cow;

pub struct CompactionContextInput<'a> {
    /// The context messages as JSON; owned when the caller has no further use for them, so
    /// admission rewrites them in place instead of copying them.
    pub messages: Cow<'a, [Value]>,
    /// `messages` converted to provider messages exactly as `convert_to_llm` over the JSON and a
    /// deserialize of each result would (`maho_core::messages::convert_agent_messages_to_llm` of
    /// the agent messages `messages` serializes), when the caller has them; `None` converts the JSON.
    pub typed_messages: Option<Vec<Message>>,
    /// Session entry stamp per message (senpi `SESSION_CONTEXT_ENTRY_ID`), index-aligned with
    /// `messages`. Called only when the replay boundary reads the stamps.
    pub entry_ids: &'a dyn Fn() -> Vec<Option<String>>,
    pub model: Option<&'a maho_ai::types::Model>,
    pub branch_entries: &'a [Value],
    /// The tool declarations the provider request carries; see `mark_openai_remote_replay_boundary`.
    pub tools: &'a [maho_ai::types::Tool],
    pub context_window: u64,
    pub prompt_context_window: u64,
    pub usage_tokens: Option<f64>,
    pub provider_native_path: bool,
    pub tool_admission_enabled: bool,
    pub breaker_fallback: bool,
    pub lane_owns_compaction: bool,
    pub context_reduction_state: Option<&'a mut ContextReductionState>,
    pub unreduced_messages: Option<&'a [Message]>,
    pub context_overhead_tokens: u64,
    pub reduction_ceiling_tokens: Option<u64>,
    pub reduction_block_budget_ratio: Option<f64>,
    pub append_only_transcript: bool,
    pub emergency_prune_latch: &'a mut EmergencyPruneLatch,
    pub reminder: Option<&'a str>,
    pub now: i64,
}

pub struct CompactionContextOutput {
    pub messages: Vec<Message>,
    pub emergency_prune_tokens: Option<(u64, u64)>,
    pub replay_boundary: Option<OpenAiRemoteReplayBoundary>,
}

fn typed_messages(messages: &[Value]) -> Result<Vec<Message>, serde_json::Error> {
    maho_core::messages::convert_to_llm(messages.to_vec())
        .into_iter()
        .map(serde_json::from_value)
        .collect()
}

/// `typed_messages(admitted)` from `typed` = `typed_messages(messages)`, where `admitted` is
/// `messages` with the `content` of the tool results at `changed` (ascending) rewritten.
/// `convert_to_llm` passes a tool result through untouched and drops one only for its
/// `toolCallId`, which admission keeps, so the conversions differ only in those tool results; the
/// converted tool results are matched to theirs in order by call id. `None` when one is not
/// matched or a rewritten one does not deserialize: the caller converts `admitted` itself.
fn readmit_typed(typed: &[Message], admitted: &[Value], changed: &[usize]) -> Option<Vec<Message>> {
    let mut results = admitted
        .iter()
        .enumerate()
        .filter(|(_, message)| message.get("role").and_then(Value::as_str) == Some("toolResult"));
    let mut output = typed.to_vec();
    for message in &mut output {
        let Message::ToolResult(result) = &*message else {
            continue;
        };
        let (index, _) = results.find(|(_, candidate)| {
            candidate.get("toolCallId").and_then(Value::as_str)
                == Some(result.tool_call_id.as_str())
        })?;
        if changed.binary_search(&index).is_ok() {
            *message = serde_json::from_value(admitted[index].clone()).ok()?;
        }
    }
    Some(output)
}

/// [`readmit_typed`] that takes the typed messages over when admission rewrote nothing.
fn admitted_typed(
    typed: Vec<Message>,
    admitted: &[Value],
    changed: &[usize],
) -> Option<Vec<Message>> {
    if changed.is_empty() {
        return Some(typed);
    }
    readmit_typed(&typed, admitted, changed)
}

/// `typed_messages` of the JSON of `reduced` (provider messages a reduction returned) without
/// converting it: `convert_to_llm` passes every provider role through and drops only failed
/// assistant turns and their tool results, so with no failed turn it reads back each message's
/// JSON round trip. `None` when that is not proven (the caller converts the JSON).
fn reconvert_reduced(reduced: Vec<Message>) -> Option<Vec<Message>> {
    let failed = reduced.iter().any(|message| {
        matches!(message, Message::Assistant(assistant)
            if matches!(assistant.stop_reason, StopReason::Error | StopReason::Aborted))
    });
    if failed {
        return None;
    }
    maho_core::messages::round_trip_messages_through_json(reduced)
}

/// Identity of a message that the later stages cannot change: the emergency prune rewrites
/// tool-result content and drops whole messages, and reduction projects custom roles onto user
/// turns, so timestamp and tool-call id still pair a survivor with its source in order.
fn prune_key(message: &Value) -> [Option<&Value>; 2] {
    [message.get("timestamp"), message.get("toolCallId")]
}

/// Carry each entry stamp onto the surviving message, the way senpi's stamp rides on the message object.
fn realign_entry_ids(
    source: &[Value],
    entry_ids: &[Option<String>],
    next: &[Value],
) -> Vec<Option<String>> {
    if source.len() == next.len() {
        return (0..next.len())
            .map(|index| entry_ids.get(index).cloned().flatten())
            .collect();
    }
    let mut cursor = 0;
    next.iter()
        .map(|message| {
            let found = source[cursor..]
                .iter()
                .position(|candidate| prune_key(candidate) == prune_key(message))?;
            cursor += found + 1;
            entry_ids.get(cursor - 1).cloned().flatten()
        })
        .collect()
}

// PERF-DIVERGENCE(senpi compaction context-pipeline.ts): upstream runs each stage over the message objects; the port serialized the transcript once, copied it for admission and converted and deserialized it up to three times per provider request, and now admits the owned JSON in place, converts the typed messages once (the caller's, when proven equal) and reuses that conversion wherever the stage between left the messages unchanged.
pub fn build_compaction_context(
    input: CompactionContextInput<'_>,
) -> Result<CompactionContextOutput, serde_json::Error> {
    if input.lane_owns_compaction {
        let typed = match input.typed_messages {
            Some(typed) => typed,
            None => typed_messages(&input.messages)?,
        };
        return Ok(CompactionContextOutput {
            messages: repair_orphaned_tool_results(&typed, input.now),
            emergency_prune_tokens: None,
            replay_boundary: None,
        });
    }
    let (window, admission) = (input.context_window, input.tool_admission_enabled);
    let native = input.provider_native_path;
    let managed = !input.append_only_transcript && !native;
    let mut reduction_state = input.context_reduction_state;
    let mut local_reduction_state = ContextReductionState::default();
    // Admission keeps every message's timestamp and tool-call id, so `admitted` realigns the entry
    // stamps exactly as the unadmitted messages did. `typed_source` is `typed_messages(&source)`
    // where it is known without converting `source`.
    let (source, admitted_for_ids, typed_source) = if managed {
        let state = reduction_state
            .as_deref_mut()
            .unwrap_or(&mut local_reduction_state);
        let unreduced_converted = match input.typed_messages {
            Some(typed) => typed,
            None => typed_messages(&input.messages)?,
        };
        let (admitted, changed) = admit_owned_context_tool_results_tracked(
            input.messages.into_owned(),
            window,
            admission,
        );
        let readmitted = if changed.is_empty() {
            None
        } else {
            Some(
                match readmit_typed(&unreduced_converted, &admitted, &changed) {
                    Some(typed) => typed,
                    None => typed_messages(&admitted)?,
                },
            )
        };
        let reduced = reduce_context_with_frontier(
            readmitted.as_deref().unwrap_or(&unreduced_converted),
            input.unreduced_messages.unwrap_or(&unreduced_converted),
            state,
            crate::context_reduction_frontier::ReductionBudget {
                window: input.context_window,
                ceiling: input
                    .reduction_ceiling_tokens
                    .unwrap_or(input.prompt_context_window),
                overhead: input.context_overhead_tokens,
                block_ratio: input.reduction_block_budget_ratio,
                force: input.breaker_fallback,
            },
        );
        let source = reduced
            .iter()
            .map(serde_json::to_value)
            .collect::<Result<Vec<_>, _>>()?;
        (source, Some(admitted), reconvert_reduced(reduced))
    } else if native && input.breaker_fallback && !input.append_only_transcript {
        let (admitted, changed) = admit_owned_context_tool_results_tracked(
            input.messages.into_owned(),
            window,
            admission,
        );
        let typed = match input
            .typed_messages
            .and_then(|typed| admitted_typed(typed, &admitted, &changed))
        {
            Some(typed) => typed,
            None => typed_messages(&admitted)?,
        };
        let reduced = reduce_context_messages(&typed, &ReduceContextOptions::builtin()).messages;
        let source = reduced
            .iter()
            .map(serde_json::to_value)
            .collect::<Result<Vec<_>, _>>()?;
        (source, Some(admitted), reconvert_reduced(reduced))
    } else {
        let (admitted, changed) = admit_owned_context_tool_results_tracked(
            input.messages.into_owned(),
            window,
            admission,
        );
        let typed = input
            .typed_messages
            .and_then(|typed| admitted_typed(typed, &admitted, &changed));
        (admitted, None, typed)
    };
    // A released latch leaves `source` as-is: no token report and the same entry stamps.
    let reduction_engaged = managed
        && reduction_state
            .as_deref()
            .unwrap_or(&local_reduction_state)
            .engaged;
    let emergency_window = if reduction_engaged {
        input
            .prompt_context_window
            .saturating_sub(input.context_overhead_tokens)
    } else {
        input.prompt_context_window
    };
    let emergency =
        engaged_emergency_prune(&source, emergency_window, Some(input.emergency_prune_latch));
    // senpi context-pipeline.ts:90-100: a prompt that is legal only because the emergency prune
    // rewrote it must hand off to a real compaction rather than ride the prune forever.
    let check_legality = managed && (reduction_engaged || emergency.is_some());
    let source_tokens = check_legality.then(|| estimate_total_tokens(&source));
    // `prune_source` keeps `source` (moved, not copied) when the prune replaced it, for the stamps.
    let (pruned, prune_source, emergency_prune_tokens, aggressive) = match emergency {
        None => (source, None, None, false),
        Some(emergency) => {
            let tokens = (emergency.needs_aggressive_compaction || emergency.messages != source)
                .then(|| {
                    (
                        source_tokens.unwrap_or_else(|| estimate_total_tokens(&source)),
                        estimate_total_tokens(&emergency.messages),
                    )
                });
            (
                emergency.messages,
                Some(source),
                tokens,
                emergency.needs_aggressive_compaction,
            )
        }
    };
    let pruned_changed = prune_source.is_some();
    // PERF-DIVERGENCE(senpi context-pipeline.ts): the stamps ride on the message objects upstream;
    // here they are carried through admission, the reduction and the prune only when the boundary
    // reads them. Without a prune `pruned` is `source`; `admitted_for_ids` is `None` where
    // `source` is the admitted JSON itself.
    let original_entry_ids = input.entry_ids;
    let entry_ids = |pruned: &[Value]| {
        let source = prune_source.as_deref().unwrap_or(pruned);
        let source_entry_ids = realign_entry_ids(
            admitted_for_ids.as_deref().unwrap_or(source),
            &original_entry_ids(),
            source,
        );
        match prune_source.as_deref() {
            Some(source) => realign_entry_ids(source, &source_entry_ids, pruned),
            None => source_entry_ids,
        }
    };
    let (marked, replay_boundary) = mark_openai_remote_replay_boundary(
        pruned,
        entry_ids,
        input.model,
        input.branch_entries,
        input.tools,
    );
    let reminder = input.reminder.filter(|reminder| !reminder.is_empty());
    // Unpruned, unmarked (the marker returns its input when it seals no boundary) and with no
    // reminder, the outgoing messages are `source` itself.
    let typed_outgoing =
        typed_source.filter(|_| !pruned_changed && replay_boundary.is_none() && reminder.is_none());
    let outgoing = match typed_outgoing {
        Some(typed) => typed,
        None => {
            let reminded = if reminder.is_some() {
                inject_token_budget_reminder(&marked, reminder)
            } else {
                marked
            };
            typed_messages(&reminded)?
        }
    };
    let outgoing = repair_orphaned_tool_results(&outgoing, input.now);
    if let Some(source_tokens) = source_tokens {
        let overhead = input.context_overhead_tokens;
        let before_prune = source_tokens.saturating_add(overhead);
        let after_prune = estimate_total_tokens(
            &outgoing
                .iter()
                .filter_map(|message| serde_json::to_value(message).ok())
                .collect::<Vec<_>>(),
        )
        .saturating_add(overhead);
        if aggressive
            || after_prune > input.prompt_context_window
            || (after_prune < before_prune && input.emergency_prune_latch.engaged)
        {
            reduction_state
                .unwrap_or(&mut local_reduction_state)
                .compaction_required = true;
        }
    }
    Ok(CompactionContextOutput {
        messages: outgoing,
        emergency_prune_tokens,
        replay_boundary,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn entry_ids_follow_survivors_when_messages_are_dropped() {
        let source = [
            json!({"role":"user","timestamp":1}),
            json!({"role":"toolResult","toolCallId":"t","timestamp":2}),
            json!({"role":"user","timestamp":3}),
        ];
        let ids = [
            Some("a".to_owned()),
            Some("b".to_owned()),
            Some("c".to_owned()),
        ];
        assert_eq!(
            realign_entry_ids(&source, &ids, &[source[0].clone(), source[2].clone()]),
            vec![Some("a".to_owned()), Some("c".to_owned())]
        );
    }

    #[test]
    fn emergency_prune_that_keeps_the_prompt_legal_still_requires_compaction() {
        let oversized = "x".repeat(40_000);
        let messages = [
            json!({"role":"user","content":"task","timestamp":1}),
            json!({"role":"assistant","content":[{"type":"toolCall","id":"c","name":"read","arguments":{}}],"api":"a","provider":"p","model":"m","usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},"stopReason":"toolUse","timestamp":2}),
            json!({"role":"toolResult","toolCallId":"c","toolName":"read","content":[{"type":"text","text":oversized}],"isError":false,"timestamp":3}),
        ];
        let mut latch = EmergencyPruneLatch::default();
        let mut state = ContextReductionState {
            engaged: true,
            ..Default::default()
        };
        let output = build_compaction_context(CompactionContextInput {
            messages: Cow::Borrowed(&messages[..]),
            typed_messages: None,
            entry_ids: &Vec::<Option<String>>::new,
            model: None,
            branch_entries: &[],
            tools: &[],
            context_window: 12_000,
            prompt_context_window: 12_000,
            usage_tokens: None,
            provider_native_path: false,
            tool_admission_enabled: false,
            breaker_fallback: false,
            lane_owns_compaction: false,
            append_only_transcript: false,
            context_reduction_state: Some(&mut state),
            unreduced_messages: None,
            context_overhead_tokens: 0,
            reduction_ceiling_tokens: None,
            reduction_block_budget_ratio: None,
            emergency_prune_latch: &mut latch,
            reminder: None,
            now: 0,
        })
        .expect("valid context");
        assert!(output.emergency_prune_tokens.is_some());
        assert!(latch.engaged);
        assert!(state.compaction_required);
    }

    #[test]
    fn preview_context_skips_breaker_reduction() {
        let messages = [json!({"role":"user","content":"keep this transcript","timestamp":1})];
        let mut latch = EmergencyPruneLatch::default();
        let output = build_compaction_context(CompactionContextInput {
            messages: Cow::Borrowed(&messages[..]),
            typed_messages: None,
            entry_ids: &Vec::<Option<String>>::new,
            model: None,
            branch_entries: &[],
            tools: &[],
            context_window: 100_000,
            prompt_context_window: 100_000,
            usage_tokens: Some(90_000.0),
            provider_native_path: false,
            tool_admission_enabled: false,
            breaker_fallback: true,
            lane_owns_compaction: false,
            append_only_transcript: false,
            context_reduction_state: None,
            unreduced_messages: None,
            context_overhead_tokens: 0,
            reduction_ceiling_tokens: None,
            reduction_block_budget_ratio: None,
            emergency_prune_latch: &mut latch,
            reminder: None,
            now: 0,
        })
        .expect("valid context");
        assert_eq!(output.messages.len(), 1);
        assert_eq!(
            serde_json::to_value(&output.messages[0]).expect("message serializes")["content"],
            "keep this transcript"
        );
    }

    fn assistant(stop: &str, content: Value, timestamp: i64) -> Value {
        json!({"role":"assistant","content":content,"api":"a","provider":"p","model":"m","usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},"stopReason":stop,"timestamp":timestamp})
    }

    fn tool_result(id: &str, content: Value, timestamp: i64) -> Value {
        json!({"role":"toolResult","toolCallId":id,"toolName":"read","content":content,"isError":false,"timestamp":timestamp})
    }

    /// Every agent message kind, a failed turn with its tool result, an excluded bash run, tool
    /// results over the admission caps of the smaller windows (one beside an image) and one under.
    fn transcript() -> Vec<maho_ext_api::AgentMessage> {
        let large = "word ".repeat(12_000);
        [
            json!({"role":"user","content":"task","timestamp":1}),
            json!({"role":"custom","customType":"note","content":"remember","display":true,"timestamp":2}),
            json!({"role":"bashExecution","command":"ls","output":"a b","exitCode":0,"cancelled":false,"truncated":false,"timestamp":3}),
            json!({"role":"bashExecution","command":"x","output":"","cancelled":false,"truncated":false,"excludeFromContext":true,"timestamp":4}),
            assistant("toolUse", json!([{"type":"toolCall","id":"c1","name":"read","arguments":{}}]), 5),
            tool_result("c1", json!([{"type":"text","text":large},{"type":"image","data":"aGk=","mimeType":"image/png"}]), 6),
            assistant("error", json!([{"type":"toolCall","id":"c2","name":"read","arguments":{}}]), 7),
            tool_result("c2", json!([{"type":"text","text":large}]), 8),
            json!({"role":"compactionSummary","summary":"earlier","tokensBefore":9,"details":{"files":[]},"timestamp":9}),
            assistant("toolUse", json!([{"type":"toolCall","id":"c3","name":"read","arguments":{}}]), 10),
            tool_result("c3", json!([{"type":"text","text":"small"}]), 11),
            assistant("toolUse", json!([{"type":"toolCall","id":"c4","name":"read","arguments":{}}]), 12),
            tool_result("c4", json!([{"type":"text","text":large}]), 13),
            assistant("stop", json!([{"type":"text","text":"done"}]), 14),
            json!({"role":"user","content":"next","timestamp":15}),
        ]
        .into_iter()
        .map(|value| serde_json::from_value(value).expect("agent message"))
        .collect()
    }

    type Build =
        fn(CompactionContextInput<'_>) -> Result<CompactionContextOutput, serde_json::Error>;
    type Built = (
        Vec<Message>,
        Option<(u64, u64)>,
        Option<OpenAiRemoteReplayBoundary>,
    );
    type Outcome = (Result<Built, String>, ContextReductionState, bool);

    #[derive(Clone, Copy, Debug)]
    struct Scenario {
        window: u64,
        native: bool,
        breaker: bool,
        append_only: bool,
        lane_owns: bool,
        admission: bool,
        engaged: bool,
        reminder: Option<&'static str>,
    }

    fn scenarios(windows: &[u64]) -> Vec<Scenario> {
        let mut scenarios = Vec::new();
        for &window in windows {
            for (native, breaker, append_only, lane_owns) in [
                (false, false, false, false),
                (false, true, false, false),
                (true, false, false, false),
                (true, true, false, false),
                (false, false, true, false),
                (true, true, true, false),
                (false, false, false, true),
            ] {
                for admission in [true, false] {
                    for engaged in [false, true] {
                        for reminder in [None, Some(""), Some("budget")] {
                            scenarios.push(Scenario {
                                window,
                                native,
                                breaker,
                                append_only,
                                lane_owns,
                                admission,
                                engaged,
                                reminder,
                            });
                        }
                    }
                }
            }
        }
        scenarios
    }

    fn run(
        build: Build,
        raw: &[Value],
        typed: Option<Vec<Message>>,
        scenario: Scenario,
    ) -> Outcome {
        let mut state = ContextReductionState {
            engaged: scenario.engaged,
            ..Default::default()
        };
        let mut latch = EmergencyPruneLatch {
            engaged: scenario.engaged,
        };
        let entry_ids: Vec<Option<String>> = (0..raw.len())
            .map(|index| Some(format!("e{index}")))
            .collect();
        let output = build(CompactionContextInput {
            messages: Cow::Borrowed(raw),
            typed_messages: typed,
            entry_ids: &|| entry_ids.clone(),
            model: None,
            branch_entries: &[],
            tools: &[],
            context_window: scenario.window,
            prompt_context_window: scenario.window,
            usage_tokens: None,
            provider_native_path: scenario.native,
            tool_admission_enabled: scenario.admission,
            breaker_fallback: scenario.breaker,
            lane_owns_compaction: scenario.lane_owns,
            context_reduction_state: Some(&mut state),
            unreduced_messages: None,
            context_overhead_tokens: 100,
            reduction_ceiling_tokens: None,
            reduction_block_budget_ratio: None,
            append_only_transcript: scenario.append_only,
            emergency_prune_latch: &mut latch,
            reminder: scenario.reminder,
            now: 7,
        })
        .map(|output| {
            (
                output.messages,
                output.emergency_prune_tokens,
                output.replay_boundary,
            )
        })
        .map_err(|error| error.to_string());
        (output, state, latch.engaged)
    }

    /// The pipeline before typed reuse, verbatim but for reading the borrowed JSON and calling the
    /// entry-stamp closure eagerly: every stage over a copy of the JSON and `typed_messages` at each
    /// typed boundary.
    fn old_build_compaction_context(
        input: CompactionContextInput<'_>,
    ) -> Result<CompactionContextOutput, serde_json::Error> {
        if input.lane_owns_compaction {
            return Ok(CompactionContextOutput {
                messages: repair_orphaned_tool_results(
                    &typed_messages(&input.messages)?,
                    input.now,
                ),
                emergency_prune_tokens: None,
                replay_boundary: None,
            });
        }
        let admitted = crate::orchestration::admit_owned_context_tool_results(
            input.messages.to_vec(),
            input.context_window,
            input.tool_admission_enabled,
        );
        let native = input.provider_native_path;
        let managed = !input.append_only_transcript && !native;
        let mut reduction_state = input.context_reduction_state;
        let mut local_reduction_state = ContextReductionState::default();
        let source = if managed {
            let state = reduction_state
                .as_deref_mut()
                .unwrap_or(&mut local_reduction_state);
            let unreduced_converted = typed_messages(&input.messages)?;
            let reduced = reduce_context_with_frontier(
                &typed_messages(&admitted)?,
                input.unreduced_messages.unwrap_or(&unreduced_converted),
                state,
                crate::context_reduction_frontier::ReductionBudget {
                    window: input.context_window,
                    ceiling: input
                        .reduction_ceiling_tokens
                        .unwrap_or(input.prompt_context_window),
                    overhead: input.context_overhead_tokens,
                    block_ratio: input.reduction_block_budget_ratio,
                    force: input.breaker_fallback,
                },
            );
            reduced
                .into_iter()
                .map(serde_json::to_value)
                .collect::<Result<Vec<_>, _>>()?
        } else if native && input.breaker_fallback && !input.append_only_transcript {
            reduce_context_messages(
                &typed_messages(&admitted)?,
                &ReduceContextOptions::builtin(),
            )
            .messages
            .into_iter()
            .map(serde_json::to_value)
            .collect::<Result<Vec<_>, _>>()?
        } else {
            admitted
        };
        let source_entry_ids = realign_entry_ids(&input.messages, &(input.entry_ids)(), &source);
        let reduction_engaged = managed
            && reduction_state
                .as_deref()
                .unwrap_or(&local_reduction_state)
                .engaged;
        let emergency_window = if reduction_engaged {
            input
                .prompt_context_window
                .saturating_sub(input.context_overhead_tokens)
        } else {
            input.prompt_context_window
        };
        let (pruned, entry_ids, emergency_prune_tokens, aggressive, pruned_changed) =
            match engaged_emergency_prune(
                &source,
                emergency_window,
                Some(input.emergency_prune_latch),
            ) {
                None => (source.clone(), source_entry_ids, None, false, false),
                Some(emergency) => {
                    let tokens = (emergency.needs_aggressive_compaction
                        || emergency.messages != source)
                        .then(|| {
                            (
                                estimate_total_tokens(&source),
                                estimate_total_tokens(&emergency.messages),
                            )
                        });
                    let entry_ids =
                        realign_entry_ids(&source, &source_entry_ids, &emergency.messages);
                    (
                        emergency.messages,
                        entry_ids,
                        tokens,
                        emergency.needs_aggressive_compaction,
                        true,
                    )
                }
            };
        let (marked, replay_boundary) = mark_openai_remote_replay_boundary(
            pruned,
            |_| entry_ids,
            input.model,
            input.branch_entries,
            input.tools,
        );
        let reminded = if input.reminder.is_some_and(|reminder| !reminder.is_empty()) {
            inject_token_budget_reminder(&marked, input.reminder)
        } else {
            marked
        };
        let outgoing = repair_orphaned_tool_results(&typed_messages(&reminded)?, input.now);
        if managed && (reduction_engaged || pruned_changed) {
            let overhead = input.context_overhead_tokens;
            let before_prune = estimate_total_tokens(&source).saturating_add(overhead);
            let after_prune = estimate_total_tokens(
                &outgoing
                    .iter()
                    .filter_map(|message| serde_json::to_value(message).ok())
                    .collect::<Vec<_>>(),
            )
            .saturating_add(overhead);
            if aggressive
                || after_prune > input.prompt_context_window
                || (after_prune < before_prune && input.emergency_prune_latch.engaged)
            {
                reduction_state
                    .unwrap_or(&mut local_reduction_state)
                    .compaction_required = true;
            }
        }
        Ok(CompactionContextOutput {
            messages: outgoing,
            emergency_prune_tokens,
            replay_boundary,
        })
    }

    #[test]
    fn typed_reuse_matches_the_json_pipeline_in_every_lane() {
        let transcript = transcript();
        let raw: Vec<Value> = transcript
            .iter()
            .map(|message| serde_json::to_value(message).expect("message serializes"))
            .collect();
        let typed = maho_core::messages::convert_agent_messages_to_llm(&transcript).expect("typed");
        assert_eq!(typed, typed_messages(&raw).expect("json conversion"));
        let windows = [400_000, 40_000, 12_000];
        // Admission rewrites nothing in the largest window and some tool results in the others.
        let changed = |window| {
            crate::orchestration::admit_owned_context_tool_results_tracked(
                raw.clone(),
                window,
                true,
            )
            .1
        };
        assert!(changed(windows[0]).is_empty());
        assert!(!changed(windows[2]).is_empty());
        let mut pruned = false;
        for scenario in scenarios(&windows) {
            let old = run(old_build_compaction_context, &raw, None, scenario);
            assert_eq!(
                run(build_compaction_context, &raw, None, scenario),
                old,
                "json input, {scenario:?}"
            );
            assert_eq!(
                run(
                    build_compaction_context,
                    &raw,
                    Some(typed.clone()),
                    scenario
                ),
                old,
                "typed input, {scenario:?}"
            );
            pruned |= matches!(&old.0, Ok((_, Some(_), _)));
        }
        assert!(pruned, "some scenario engages the emergency prune");
    }

    #[test]
    fn json_only_input_fails_like_the_json_pipeline() {
        // A tool result with string content: admission projects a large one onto a text block and
        // leaves a small one a string, which no longer deserializes.
        let large = "word ".repeat(12_000);
        let raw = vec![
            json!({"role":"user","content":"task","timestamp":1}),
            assistant(
                "toolUse",
                json!([{"type":"toolCall","id":"c1","name":"read","arguments":{}}]),
                2,
            ),
            tool_result("c1", json!(large), 3),
            assistant(
                "toolUse",
                json!([{"type":"toolCall","id":"c2","name":"read","arguments":{}}]),
                4,
            ),
            tool_result("c2", json!("small"), 5),
        ];
        let mut failed = false;
        for scenario in scenarios(&[400_000, 12_000]) {
            let old = run(old_build_compaction_context, &raw, None, scenario);
            failed |= old.0.is_err();
            assert_eq!(
                run(build_compaction_context, &raw, None, scenario),
                old,
                "{scenario:?}"
            );
        }
        assert!(failed);
    }

    #[test]
    fn readmitted_tool_results_match_converting_the_admitted_json() {
        let transcript = transcript();
        let raw: Vec<Value> = transcript
            .iter()
            .map(|message| serde_json::to_value(message).expect("message serializes"))
            .collect();
        let typed = typed_messages(&raw).expect("json conversion");
        let (admitted, changed) =
            crate::orchestration::admit_owned_context_tool_results_tracked(raw, 12_000, true);
        // The failed turn's rewritten tool result is dropped by the conversion; the others match.
        assert!(changed.len() >= 2);
        assert_eq!(
            readmit_typed(&typed, &admitted, &changed),
            Some(typed_messages(&admitted).expect("json conversion"))
        );
    }
}
