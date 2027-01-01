//! Port of senpi's compaction `context-reduction-lifecycle.ts`.
use crate::{
    context_pipeline::{
        CompactionContextInput, PassthroughCheck, build_compaction_context,
        can_passthrough_unchanged_context,
    },
    context_reduction_handoff::{ReductionHandoff, create_reduction_handoff},
    context_reduction_state::{
        CONTEXT_REDUCTION_ENTRY_TYPE, ContextReductionRequest, ContextReductionState,
        clear_reduction_anchor, create_context_reduction_state, read_context_reduction_state,
        record_reduction_usage, snapshot_reduction_state,
    },
    emergency_prune::EmergencyPruneLatch,
    extension_wiring,
    openai_remote::OpenAiRemoteReplayBoundary,
    openai_remote_model, orchestration,
    overflow_retry::estimate_total_tokens,
    policy, speculative,
};
use maho_ext_api::{
    AgentMessage, ContextEventSource, EventKind, EventResult, ExtensionApi, ExtensionContext,
    ExtensionEvent, ExtensionFailure, ExtensionHandlerOptions, SessionEntry,
};
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    sync::{Arc, Mutex, PoisonError},
};

/// What the lifecycle reads from the extension's compaction state for one context event.
#[derive(Clone, Copy, Debug, Default)]
pub struct ContextReductionPolicy {
    pub last_yield: Option<policy::CompactionYield>,
    pub breaker_tripped: bool,
    pub lane_owns_compaction: bool,
    pub append_only_transcript: bool,
}

/// Emits a compaction log event (`emergency_prune`, `breaker_deterministic_fallback`).
pub type ContextReductionLog = Arc<dyn Fn(&ExtensionContext, &str, Value) + Send + Sync>;

pub type ContextReductionPolicyReader = Arc<
    dyn Fn(&ExtensionContext) -> Result<ContextReductionPolicy, ExtensionFailure> + Send + Sync,
>;

pub struct ContextReductionLifecycleOptions {
    pub emergency_prune_latch: Arc<Mutex<EmergencyPruneLatch>>,
    pub emergency_instructions: String,
    pub get_tools: Arc<dyn Fn() -> Vec<maho_ai::types::Tool> + Send + Sync>,
    /// The tool declarations the provider request carries, freeform and grammar formats included;
    /// the OpenAI remote replay boundary converts its sealed baseline with them.
    pub get_request_tools: Arc<dyn Fn() -> Vec<maho_ai::types::Tool> + Send + Sync>,
    pub get_policy: ContextReductionPolicyReader,
    pub log: ContextReductionLog,
    /// The OpenAI remote replay boundary the latest live context event sealed, read by the
    /// `before_provider_request` payload rewrite. senpi carries it on the converted input items as
    /// non-enumerable metadata; a typed `AgentMessage` cannot, so it travels beside the request.
    pub replay_boundary: Arc<Mutex<Option<OpenAiRemoteReplayBoundary>>>,
}

/// The last context-overhead estimate and the system prompt and tool JSON it was made from.
struct OverheadMemo {
    system_prompt: String,
    tools: String,
    tokens: u64,
}

/// `estimate_total_tokens` of the user message holding the system prompt and the tool JSON,
/// reused while both are unchanged.
// PERF-DIVERGENCE(senpi compaction context-reduction-lifecycle.ts): upstream estimates the overhead text on every context event; the port keeps the last estimate and reuses it while the system prompt and the serialized tools are equal, since the estimate is a function of that text.
fn overhead_tokens(
    memo: &Mutex<Option<OverheadMemo>>,
    system_prompt: String,
    tools: String,
) -> u64 {
    let mut memo = memo.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(last) = memo.as_ref()
        && last.system_prompt == system_prompt
        && last.tools == tools
    {
        return last.tokens;
    }
    let tokens = estimate_total_tokens(&[
        json!({"role":"user","content":format!("{system_prompt}\n{tools}"),"timestamp":0}),
    ]);
    *memo = Some(OverheadMemo {
        system_prompt,
        tools,
        tokens,
    });
    tokens
}

#[derive(Default)]
struct Inner {
    state: ContextReductionState,
    session_id: Option<String>,
    pending: Option<(ContextReductionRequest, Option<String>)>,
}

#[derive(Clone)]
pub struct ContextReductionLifecycle {
    inner: Arc<Mutex<Inner>>,
}

impl ContextReductionLifecycle {
    pub fn reset(&self) {
        *self.inner.lock().unwrap_or_else(PoisonError::into_inner) = Inner::default();
    }
}

/// Persists the state when its saved form changed during this event.
fn persist(
    api: &ExtensionApi,
    state: &ContextReductionState,
    before: &Value,
) -> Result<(), ExtensionFailure> {
    let saved = snapshot_reduction_state(state);
    if &saved != before {
        api.append_entry(CONTEXT_REDUCTION_ENTRY_TYPE, Some(saved))?;
    }
    Ok(())
}

/// Reload the current branch's record once per session id; the frontier validates its
/// fingerprint against the live projection before reusing it.
fn restore(inner: &mut Inner, context: &ExtensionContext) {
    let session_id = context.session_manager.session_id();
    if inner.session_id.as_deref() == Some(session_id) {
        return;
    }
    // PERF-DIVERGENCE(senpi compaction context-reduction-lifecycle.ts): upstream scans the whole
    // branch; the scan stops at the newest compaction or context-reduction record, so only the
    // suffix back to it is materialized (the whole branch when there is none). Same state.
    let (_, tail) = context
        .session_manager
        .get_branch_tail(0, &mut is_restore_boundary);
    inner.state = restored_state(&tail);
    inner.session_id = Some(session_id.to_owned());
}

/// Whether the restore scan stops at this entry: a compaction or a context-reduction record.
fn is_restore_boundary(data: &Value) -> bool {
    match data.get("type").and_then(Value::as_str) {
        Some("compaction") => true,
        Some("custom") => {
            data.get("customType").and_then(Value::as_str) == Some(CONTEXT_REDUCTION_ENTRY_TYPE)
        }
        _ => false,
    }
}

/// The state the newest context-reduction record after the newest compaction holds, or a fresh
/// state when there is none.
fn restored_state(branch: &[SessionEntry]) -> ContextReductionState {
    let mut state = create_context_reduction_state();
    for entry in branch.iter().rev() {
        if entry.kind == "compaction" {
            break;
        }
        if entry.kind == "custom"
            && entry.data.get("customType").and_then(Value::as_str)
                == Some(CONTEXT_REDUCTION_ENTRY_TYPE)
        {
            state = entry
                .data
                .get("data")
                .and_then(read_context_reduction_state)
                .unwrap_or_default();
            break;
        }
    }
    state
}

fn clear_replay_boundary(options: &ContextReductionLifecycleOptions) {
    *options
        .replay_boundary
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = None;
}

fn context_handler(
    api: &ExtensionApi,
    handoff: &ReductionHandoff,
    inner: &Mutex<Inner>,
    overhead: &Mutex<Option<OverheadMemo>>,
    options: &ContextReductionLifecycleOptions,
    event: &ExtensionEvent,
    context: &ExtensionContext,
) -> Result<EventResult, ExtensionFailure> {
    let ExtensionEvent::Context {
        messages,
        entry_ids,
        source,
    } = event
    else {
        return Ok(EventResult::None);
    };
    let mut inner = inner.lock().unwrap_or_else(PoisonError::into_inner);
    restore(&mut inner, context);
    // The journal may not yet contain the current user/tool message. The dispatcher, not
    // transcript equality, owns request provenance.
    let live = *source != ContextEventSource::Projection;
    if live {
        // A live event that fails below must not leave the previous request's boundary behind for
        // the next provider request to replay against.
        clear_replay_boundary(options);
    }
    let mut scratch = inner.state.clone();
    let working = if live { &mut inner.state } else { &mut scratch };
    if !live {
        clear_reduction_anchor(working);
    }
    if !live || !handoff.is_pending() {
        working.compaction_required = false;
    }
    let before = snapshot_reduction_state(working);
    let usage = context.get_context_usage()?;
    let window = usage.as_ref().map_or_else(
        || {
            context
                .model
                .as_ref()
                .map_or(200_000, |model| model.context_window)
        },
        |usage| usage.context_window,
    );
    let settings = extension_wiring::live_settings(context)?;
    let policy = (options.get_policy)(context)?;
    let system_prompt = context.get_system_prompt();
    let tools = serde_json::to_string(&(options.get_tools)())
        .map_err(|error| ExtensionFailure::new(error.to_string()))?;
    let overhead_tokens = overhead_tokens(overhead, system_prompt, tools);
    let prompt_window = extension_wiring::get_prompt_context_window(
        window as f64,
        context.model.as_ref().map(|model| model.max_tokens as f64),
    );
    let geometry =
        orchestration::resolve_compaction_geometry(window as f64, &settings, policy.last_yield);
    let tokens = usage
        .as_ref()
        .and_then(|usage| usage.tokens)
        .map(|tokens| tokens as f64);
    let breaker_fallback = !policy.lane_owns_compaction
        && policy.breaker_tripped
        && tokens.is_some_and(|tokens| {
            tokens
                >= window as f64
                    * crate::policy::compute_effective_threshold(window as f64, policy.last_yield)
        });
    if breaker_fallback {
        (options.log)(
            context,
            "breaker_deterministic_fallback",
            json!({"route":"context-event","tokens":tokens.unwrap_or(0.)}),
        );
    }
    let native = openai_remote_model::is_openai_remote_compaction_model(context.model.as_ref());
    // Only the provider-native replay boundary reads the branch, and only once its newest compaction
    // is a remote checkpoint: without one it marks nothing and never reads the request tools.
    let (branch_entries, request_tools) =
        if native && speculative::has_remote_compaction_checkpoint_on_branch(context) {
            (
                speculative::branch_values(context),
                (options.get_request_tools)(),
            )
        } else {
            (Vec::new(), Vec::new())
        };
    let tool_admission_enabled = settings.ideal.tool_admission_enabled != Some(false);
    let reduction_ceiling_tokens = Some(
        prompt_window
            .min(window as f64 - geometry.reserve_tokens)
            .min(geometry.threshold_tokens)
            .max(0.) as u64,
    );
    let mut live_latch = options
        .emergency_prune_latch
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let mut scratch_latch = *live_latch;
    let latch = if live {
        &mut *live_latch
    } else {
        &mut scratch_latch
    };
    let (result, emergency_prune_tokens, replay_boundary) =
        if can_passthrough_unchanged_context(PassthroughCheck {
            messages,
            branch_entries: &branch_entries,
            context_window: window,
            prompt_context_window: prompt_window as u64,
            provider_native_path: native,
            tool_admission_enabled,
            breaker_fallback,
            lane_owns_compaction: policy.lane_owns_compaction,
            context_reduction_state: Some(working),
            context_overhead_tokens: overhead_tokens,
            reduction_ceiling_tokens,
            append_only_transcript: policy.append_only_transcript,
            emergency_prune_latch: latch,
            reminder: None,
        }) {
            (EventResult::Context { messages: None }, None, None)
        } else {
            let raw = messages
                .iter()
                .map(serde_json::to_value)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| ExtensionFailure::new(error.to_string()))?;
            // The same provider messages as converting `raw`, without the JSON round trip, where proven.
            let typed = maho_core::messages::convert_agent_messages_to_llm(messages);
            let output = build_compaction_context(CompactionContextInput {
                messages: Cow::Owned(raw),
                typed_messages: typed,
                entry_ids: &|| entry_ids.get(messages).to_vec(),
                model: context.model.as_ref(),
                branch_entries: &branch_entries,
                tools: &request_tools,
                context_window: window,
                prompt_context_window: prompt_window as u64,
                usage_tokens: tokens,
                provider_native_path: native,
                tool_admission_enabled,
                breaker_fallback,
                lane_owns_compaction: policy.lane_owns_compaction,
                context_reduction_state: Some(working),
                unreduced_messages: None,
                context_overhead_tokens: overhead_tokens,
                reduction_ceiling_tokens,
                reduction_block_budget_ratio: None,
                append_only_transcript: policy.append_only_transcript,
                emergency_prune_latch: latch,
                reminder: None,
                now: jiff::Timestamp::now().as_millisecond(),
            })
            .map_err(|error| ExtensionFailure::new(error.to_string()))?;
            (
                EventResult::Context {
                    messages: Some(
                        output
                            .messages
                            .into_iter()
                            .map(AgentMessage::from)
                            .collect(),
                    ),
                },
                output.emergency_prune_tokens,
                output.replay_boundary,
            )
        };
    drop(live_latch);
    if let Some((tokens_before, tokens)) = emergency_prune_tokens {
        (options.log)(
            context,
            "emergency_prune",
            json!({"route":"context-event","tokensBefore":tokens_before,"tokens":tokens}),
        );
    }
    if live {
        *options
            .replay_boundary
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = replay_boundary;
    }
    if !live {
        return Ok(result);
    }
    // `compaction.enabled: false` turns off every automatic summarizing compaction, this handoff
    // included; the projection above still prunes, it just never pauses the turn to compact
    // (oh-my-openagent#17047).
    let managed = settings.enabled
        && !policy.lane_owns_compaction
        && !policy.append_only_transcript
        && !native;
    if !managed {
        inner.pending = None;
        return Ok(result);
    }
    if inner.state.compaction_required {
        inner.pending = None;
        persist(api, &inner.state, &before)?;
        drop(inner);
        // Never dispatch a prompt that is legal only because pruning changed its lineage. Only an
        // accepted, current handoff can resume work.
        handoff.request(context)?;
    } else {
        persist(api, &inner.state, &before)?;
        inner.pending = Some((
            ContextReductionRequest {
                count: messages.len(),
                cut: inner.state.cut_index,
                hash: inner.state.prefix_hash.clone(),
            },
            context.session_manager.get_leaf_id(),
        ));
    }
    Ok(result)
}

fn message_end_handler(
    api: &ExtensionApi,
    inner: &Mutex<Inner>,
    event: &ExtensionEvent,
    context: &ExtensionContext,
) -> Result<(), ExtensionFailure> {
    let ExtensionEvent::MessageEnd { message } = event else {
        return Ok(());
    };
    let Some(assistant) = message.as_assistant() else {
        return Ok(());
    };
    let mut inner = inner.lock().unwrap_or_else(PoisonError::into_inner);
    let Some((request, leaf)) = inner.pending.clone() else {
        return Ok(());
    };
    if inner.session_id.as_deref() != Some(context.session_manager.session_id())
        || matches!(
            assistant.stop_reason,
            maho_ai::types::StopReason::Aborted | maho_ai::types::StopReason::Error
        )
        || leaf
            .as_ref()
            .is_some_and(|leaf| !context.session_manager.has_entry(leaf))
    {
        return Ok(());
    }
    let before = snapshot_reduction_state(&inner.state);
    let usage = &assistant.usage;
    let tokens = match usage.context_usage {
        None => usage.input + usage.cache_read + usage.cache_write,
        Some(measured) => measured.map_or(0, |measured| measured.input),
    };
    record_reduction_usage(&mut inner.state, &request, tokens as f64);
    inner.pending = None;
    persist(api, &inner.state, &before)
}

/// Registers the context-reduction lifecycle on the extension; the handlers keep the order upstream
/// registers them in (session resets, message_end anchor, context).
pub fn register_context_reduction_lifecycle(
    api: &mut ExtensionApi,
    live_api: Arc<ExtensionApi>,
    options: ContextReductionLifecycleOptions,
) -> ContextReductionLifecycle {
    let lifecycle = ContextReductionLifecycle {
        inner: Arc::default(),
    };
    let handoff = create_reduction_handoff(Arc::clone(&live_api), &options.emergency_instructions);
    // Navigation reloads the destination branch's own record.
    for kind in [
        EventKind::SessionStart,
        EventKind::SessionTree,
        EventKind::SessionShutdown,
    ] {
        let (lifecycle, handoff) = (lifecycle.clone(), handoff.clone());
        api.on(
            kind,
            Arc::new(move |_, _| {
                handoff.reset();
                lifecycle.reset();
                Box::pin(async { Ok(EventResult::None) })
            }),
        );
    }
    {
        let (live_api, inner) = (Arc::clone(&live_api), Arc::clone(&lifecycle.inner));
        api.on(
            EventKind::MessageEnd,
            Arc::new(move |event, context| {
                let result = message_end_handler(&live_api, &inner, event, context)
                    .map(|()| EventResult::None);
                Box::pin(async move { result })
            }),
        );
    }
    let options = Arc::new(options);
    let inner = Arc::clone(&lifecycle.inner);
    let overhead = Arc::new(Mutex::new(None));
    api.on_with_options(
        EventKind::Context,
        Arc::new(move |event, context| {
            let result = context_handler(
                &live_api, &handoff, &inner, &overhead, &options, event, context,
            );
            Box::pin(async move { result })
        }),
        ExtensionHandlerOptions {
            mutates_messages: Some(false),
            ..Default::default()
        },
    );
    lifecycle
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engaged_state() -> ContextReductionState {
        ContextReductionState {
            engaged: true,
            cut_index: 2,
            prefix_hash: "h".into(),
            compaction_required: true,
            ..Default::default()
        }
    }

    #[test]
    fn projection_works_on_a_scratch_copy_without_anchor_or_request_latch() {
        // Mirrors the context handler's prologue: a projection never touches the live state.
        let live = ContextReductionState {
            anchor_count: Some(3),
            anchor_cut: Some(2),
            anchor_hash: Some("h".into()),
            anchor_tokens: Some(9),
            ..engaged_state()
        };
        let mut scratch = live.clone();
        clear_reduction_anchor(&mut scratch);
        scratch.compaction_required = false;
        assert_eq!(scratch.anchor_tokens, None);
        assert!(live.compaction_required && live.anchor_tokens == Some(9));
    }

    #[test]
    fn clearing_drops_a_stored_replay_boundary() {
        let options = ContextReductionLifecycleOptions {
            emergency_prune_latch: Arc::default(),
            emergency_instructions: String::new(),
            get_tools: Arc::new(Vec::<maho_ai::types::Tool>::new),
            get_request_tools: Arc::new(Vec::<maho_ai::types::Tool>::new),
            get_policy: Arc::new(|_: &ExtensionContext| Ok(ContextReductionPolicy::default())),
            log: Arc::new(|_: &ExtensionContext, _: &str, _: Value| {}),
            replay_boundary: Arc::new(Mutex::new(Some(OpenAiRemoteReplayBoundary {
                compaction_entry_id: "c".into(),
                expected_ordinals: vec![0],
                expected_items: vec![json!({"role":"user","content":"kept"})],
                pinned_brief_items: vec![],
            }))),
        };
        clear_replay_boundary(&options);
        assert_eq!(
            *options
                .replay_boundary
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
            None
        );
    }

    #[test]
    fn restore_from_the_boundary_tail_matches_the_whole_branch_scan() {
        use maho_core::session_manager::SessionManager;
        fn entries(values: Vec<Value>) -> Vec<SessionEntry> {
            values
                .into_iter()
                .map(|value| SessionEntry {
                    id: value["id"].as_str().unwrap_or_default().to_owned(),
                    parent_id: value["parentId"].as_str().map(str::to_owned),
                    timestamp: value["timestamp"].as_str().unwrap_or_default().to_owned(),
                    kind: value["type"].as_str().unwrap_or_default().to_owned(),
                    data: value,
                })
                .collect()
        }
        // The old path scanned `get_branch()`; the new one scans the tail back to the boundary.
        fn restore_both(manager: &SessionManager) -> ContextReductionState {
            let branch = manager.current_branch();
            let whole = restored_state(&entries(branch.clone()));
            let (len, tail) = manager.current_branch_tail(0, &mut is_restore_boundary);
            assert_eq!(len, branch.len());
            assert_eq!(branch[branch.len() - tail.len()..], tail[..]);
            assert_eq!(restored_state(&entries(tail)), whole);
            whole
        }
        fn message(manager: &mut SessionManager, text: &str) -> String {
            let entry =
                manager.append_message(json!({"role": "user", "content": text, "timestamp": 1}));
            entry["id"].as_str().unwrap_or_default().to_owned()
        }
        fn compact(manager: &mut SessionManager, kept: &str) {
            manager.append_compaction("summary", kept, 10, None, None, None);
        }
        fn record(manager: &mut SessionManager, cut_index: usize) {
            let state = ContextReductionState {
                cut_index,
                ..engaged_state()
            };
            manager.append_custom(
                CONTEXT_REDUCTION_ENTRY_TYPE,
                Some(snapshot_reduction_state(&state)),
            );
        }
        let fresh = create_context_reduction_state();

        // No boundary: the tail is the whole branch and nothing is restored.
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        message(&mut manager, "a");
        manager.append_custom("other", Some(json!({"engaged": true})));
        message(&mut manager, "b");
        assert_eq!(
            manager.current_branch_tail(0, &mut is_restore_boundary).1,
            manager.current_branch()
        );
        assert_eq!(restore_both(&manager), fresh);

        // A compaction hides the older record.
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        let kept = message(&mut manager, "a");
        record(&mut manager, 2);
        compact(&mut manager, &kept);
        message(&mut manager, "b");
        assert_eq!(restore_both(&manager), fresh);

        // The newest record wins, with any later entries kept in the tail.
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        message(&mut manager, "a");
        record(&mut manager, 2);
        record(&mut manager, 3);
        message(&mut manager, "b");
        assert_eq!(restore_both(&manager).cut_index, 3);

        // Both: a record after the compaction is restored; an unreadable one restores the default.
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        let kept = message(&mut manager, "a");
        compact(&mut manager, &kept);
        record(&mut manager, 4);
        message(&mut manager, "b");
        assert_eq!(restore_both(&manager).cut_index, 4);
        manager.append_custom(CONTEXT_REDUCTION_ENTRY_TYPE, Some(json!({"engaged": "no"})));
        assert_eq!(restore_both(&manager), ContextReductionState::default());
    }

    #[test]
    fn reset_clears_state_session_and_pending_request() {
        let lifecycle = ContextReductionLifecycle {
            inner: Arc::default(),
        };
        {
            let mut inner = lifecycle
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            inner.state = engaged_state();
            inner.session_id = Some("s".into());
            inner.pending = Some((
                ContextReductionRequest {
                    count: 1,
                    cut: 2,
                    hash: "h".into(),
                },
                None,
            ));
        }
        lifecycle.reset();
        let inner = lifecycle
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert_eq!(inner.state, ContextReductionState::default());
        assert!(inner.session_id.is_none() && inner.pending.is_none());
    }
}
