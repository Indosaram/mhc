use crate::detectors::repetitive_turns::REPETITIVE_TURNS_RULE_NAME;
use crate::follow_up_limit::{
    TTSR_LOOP_STOPPED_ENTRY_TYPE, TTSR_LOOP_STOPPED_EVENT, rule_already_corrected,
    ttsr_loop_stopped_notice,
};
use crate::{
    builtin_rules::builtin_ttsr_rules,
    commands::{TtsrPublicState, register_ttsr_commands},
    coordinator::{claim_abort, mark_user_cancelled},
    manager::TtsrManager,
    message_update::get_ttsr_stream_delta_from_value,
    prompts::REPETITIVE_TURNS_RULE_CONTENT,
    remediation::{TtsrNudgeMessage, build_nudge_message},
    repetitive_turns_lane::{RepetitiveTurnsLane, read_persisted_assistant_texts},
    stream_remediation::{StreamRemediationInput, StreamReplacement, build_stream_remediation},
    types::*,
    watch::StreamWatcher,
};
use maho_ext_api::{
    AbortSource, AgentMessage, CustomMessage, EventKind, EventResult, Extension, ExtensionApi,
    ExtensionContext, ExtensionEvent, ExtensionFailure, FlagType, FlagValue, ToolContent,
};
use std::{
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
#[derive(Default)]
struct State {
    watcher: Option<StreamWatcher>,
    generation_state: GenerationDetectionState,
    generation: u64,
    pending_remediation: Option<StreamRemediationInput>,
    pending_rule: Option<TtsrRule>,
    pending_nudge: Option<TtsrNudgeMessage>,
    settling_user_abort: bool,
    disabled: bool,
    repetitive_turns: RepetitiveTurnsLane,
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            duration.as_millis().min(u128::from(u64::MAX)) as u64
        })
}
/// The entries a session start restores from: custom records and assistant replies. It reads only
/// `type` and `message.role`, so it gives the same answer on a host's resident form of the entry.
fn is_restored_entry(entry: &serde_json::Value) -> bool {
    entry["type"] == "custom"
        || (entry["type"] == "message" && entry["message"]["role"] == "assistant")
}
/// The entries `rule_already_corrected` and `engine_pause_since_last_turn` can decide on: a user
/// message or a TTSR nudge for the first, any entry ending the pause scan for the second. Every
/// other entry is skipped by both newest-first scans, so dropping it keeps both answers. Reads only
/// `type`, `customType` and `message.role`, which a resident token never replaces.
fn is_correction_loop_entry(entry: &serde_json::Value) -> bool {
    maho_core::engine_paused::ends_engine_pause_scan(entry)
        || (entry["type"] == "custom_message" && entry["customType"] == TTSR_INJECTION_CUSTOM_TYPE)
}
fn owner_name(owner: DetectionOwner) -> &'static str {
    match owner {
        DetectionOwner::CollapseRepetition => "collapse-repetition",
        DetectionOwner::ControlTokenLeak => "control-token-leak",
    }
}
fn record_injection(
    api: &ExtensionApi,
    owner: &str,
    rules: &[String],
    mode: &str,
) -> Result<(), ExtensionFailure> {
    api.append_entry(
        "rule-activation",
        Some(serde_json::json!({"kind":"ttsr","owner":owner,"rules":rules,"remediation":mode})),
    )
}
fn record_remediation_injection(
    api: &ExtensionApi,
    owner: &str,
    rules: &[String],
    mode: &str,
) -> Result<bool, ExtensionFailure> {
    if let Err(error) = record_injection(api, owner, rules, mode) {
        api.append_entry(
            "ttsr-remediation-error",
            Some(serde_json::json!({"message":error.message,"at":now()})),
        )?;
        return Ok(false);
    }
    Ok(true)
}
impl State {
    fn cancel(&mut self) {
        if self.pending_remediation.is_some()
            || self.pending_nudge.is_some()
            || self.pending_rule.is_some()
        {
            mark_user_cancelled(&mut self.generation_state);
            self.pending_remediation = None;
            self.pending_rule = None;
            self.pending_nudge = None;
            self.repetitive_turns.disarm();
        }
    }
    fn reset_generation(&mut self) {
        self.generation += 1;
        self.generation_state = GenerationDetectionState::default();
        self.pending_remediation = None;
        self.pending_rule = None;
        self.repetitive_turns.reset_turn();
        if let Some(watcher) = &mut self.watcher {
            watcher.reset();
        }
    }
    fn initialize(
        &mut self,
        api: &ExtensionApi,
        ctx: &ExtensionContext,
        discovered: Vec<TtsrRule>,
    ) {
        if self.watcher.is_some() {
            return;
        }
        self.disabled = matches!(
            api.get_flag("ttsr-disabled"),
            Some(FlagValue::Boolean(true))
        );
        let disabled = match api.get_flag("ttsr-rules-disabled") {
            Some(FlagValue::String(value)) => value
                .split(',')
                .map(maho_ai::utils::js::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>(),
            _ => vec![],
        };
        self.repetitive_turns
            .configure(&disabled.iter().cloned().collect());
        let mut manager = TtsrManager::new(TtsrSettings {
            enabled: !self.disabled,
            disabled_rules: disabled.clone(),
            ..Default::default()
        });
        // PERF-DIVERGENCE(senpi ttsr): upstream scans a copy of every entry; this asks the host for
        // only custom records and assistant replies, the two kinds read below, so the rest of the
        // history is never materialized.
        let mut entries = Vec::new();
        ctx.session_manager
            .for_each_entry_where(&is_restored_entry, &mut |entry| entries.push(entry));
        for entry in &entries {
            let value = &entry.data;
            if value["type"] != "custom" {
                continue;
            }
            let data = &value["data"];
            let legacy = value["customType"] == TTSR_INJECTION_CUSTOM_TYPE;
            let activation = value["customType"] == "rule-activation"
                && data["kind"] == "ttsr"
                && data["owner"]
                    .as_str()
                    .is_some_and(|owner| !owner.is_empty())
                && matches!(
                    data["remediation"].as_str(),
                    Some("nudge" | "provider-error")
                )
                && data["rules"].as_array().is_some_and(|rules| {
                    !rules.is_empty()
                        && rules
                            .iter()
                            .all(|rule| rule.as_str().is_some_and(|rule| !rule.is_empty()))
                });
            if (legacy || activation)
                && let Some(rules) = data["rules"].as_array()
            {
                manager.restore_injected(
                    &rules
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(str::to_owned)
                        .collect::<Vec<_>>(),
                );
            }
        }
        for rule in builtin_ttsr_rules() {
            manager.add_rule(rule);
        }
        for rule in discovered {
            manager.add_rule(rule);
        }
        self.repetitive_turns
            .restore_from_history(&read_persisted_assistant_texts(
                &entries
                    .into_iter()
                    .map(|entry| entry.data)
                    .collect::<Vec<_>>(),
            ));
        self.watcher = Some(StreamWatcher::new(manager, &disabled));
    }
    fn public_state(&self) -> TtsrPublicState {
        TtsrPublicState {
            rules: self
                .watcher
                .as_ref()
                .map_or_else(Vec::new, |watcher| watcher.manager.rules()),
            injected_rule_names: self
                .watcher
                .as_ref()
                .map_or_else(Vec::new, |watcher| watcher.manager.injected_rule_names()),
            disabled: self.disabled,
        }
    }
}
fn handle(
    state: &mut State,
    api: &ExtensionApi,
    event: &ExtensionEvent,
    ctx: &ExtensionContext,
) -> Result<EventResult, ExtensionFailure> {
    match event {
        ExtensionEvent::SessionAbort | ExtensionEvent::Input(_) => state.cancel(),
        ExtensionEvent::AgentEnd {
            abort_source,
            will_retry,
            ..
        } => {
            state.settling_user_abort = *abort_source == Some(AbortSource::User);
            if state.settling_user_abort {
                state.cancel();
            } else if *will_retry == Some(true) {
                state.reset_generation();
            }
        }
        ExtensionEvent::TurnStart { .. } => state.reset_generation(),
        ExtensionEvent::TurnEnd { .. } => {
            if let Some(watcher) = &mut state.watcher {
                watcher.manager.increment_message_count();
            }
        }
        ExtensionEvent::MessageUpdate {
            assistant_message_event,
            ..
        } => {
            if state.disabled {
                return Ok(EventResult::None);
            }
            let Some(delta) = get_ttsr_stream_delta_from_value(assistant_message_event) else {
                return Ok(EventResult::None);
            };
            let Some(watcher) = &mut state.watcher else {
                return Ok(EventResult::None);
            };
            let outcome = watcher.handle_delta(
                delta.source,
                &delta.stream_key,
                delta.delta,
                state.generation,
                delta.tool_name,
            );
            if let Some(resolution) = outcome.resolution
                && claim_abort(&mut state.generation_state, &resolution, now())
            {
                let nudged = resolution.remediation.corruption_scope() != "generation";
                let owner = resolution.owner;
                state.pending_remediation = Some(StreamRemediationInput {
                    resolution,
                    stream_kind: delta.source,
                });
                // Only a nudged turn continues; a corrupt generation becomes a provider error and
                // takes the provider's bounded retry.
                if nudged {
                    ctx.interrupt_for_stream_rule(owner_name(owner))?;
                } else {
                    ctx.abort(Some(AbortSource::System))?;
                }
                return Ok(EventResult::None);
            }
            if delta.source == TtsrStreamSource::Text
                && state.repetitive_turns.observe_text_delta(
                    delta.delta,
                    state.pending_rule.is_none() && !state.generation_state.abort_claimed,
                )
                && !state.generation_state.abort_claimed
            {
                state.generation_state.abort_claimed = true;
                state.generation_state.abort_owner = Some(DetectionOwner::CollapseRepetition);
                state.generation_state.self_abort_at = Some(now());
                ctx.interrupt_for_stream_rule(REPETITIVE_TURNS_RULE_NAME)?;
                return Ok(EventResult::None);
            }
            if state.pending_rule.is_none()
                && !state.generation_state.abort_claimed
                && let Some(rule) = outcome
                    .rule_matches
                    .into_iter()
                    .find(|rule| rule.interrupt_mode == TtsrInterruptMode::Always)
            {
                state.generation_state.abort_claimed = true;
                state.generation_state.abort_owner = Some(DetectionOwner::CollapseRepetition);
                state.generation_state.self_abort_at = Some(now());
                ctx.interrupt_for_stream_rule(&rule.name)?;
                state.pending_rule = Some(rule);
            }
        }
        ExtensionEvent::MessageEnd { message } => {
            if let Some(watcher) = &mut state.watcher {
                watcher.manager.reset_buffers();
            }
            if state.generation_state.user_cancelled {
                return Ok(EventResult::None);
            }
            let Some(assistant) = message.as_assistant() else {
                return Ok(EventResult::None);
            };
            let text = assistant
                .content
                .iter()
                .filter_map(|block| match block {
                    maho_ai::types::ContentBlock::Text(text) => Some(text.text.as_str()),
                    _ => None,
                })
                .collect::<String>();
            let text = (!text.is_empty()).then_some(text);
            if state.repetitive_turns.armed() {
                state.repetitive_turns.commit_armed_turn(text.as_deref());
                let names = vec![REPETITIVE_TURNS_RULE_NAME.into()];
                if let Some(watcher) = &mut state.watcher {
                    watcher.manager.mark_injected_by_names(&names);
                }
                record_injection(api, REPETITIVE_TURNS_RULE_NAME, &names, "nudge")?;
                state.pending_nudge = Some(build_nudge_message(
                    REPETITIVE_TURNS_RULE_NAME,
                    REPETITIVE_TURNS_RULE_CONTENT,
                ));
            } else if let Some(rule) = state.pending_rule.take() {
                let names = vec![rule.name.clone()];
                if let Some(watcher) = &mut state.watcher {
                    watcher.manager.mark_injected_by_names(&names);
                }
                record_injection(api, &rule.name, &names, "nudge")?;
                state.pending_nudge = Some(build_nudge_message(&rule.name, &rule.content));
            } else if let Some(pending) = state.pending_remediation.take() {
                if let Some(text) = &text {
                    state.repetitive_turns.record_completed_turn(text);
                }
                let outcome = build_stream_remediation(pending, assistant.clone());
                if !record_remediation_injection(
                    api,
                    owner_name(outcome.owner),
                    &outcome
                        .observed_rules
                        .into_iter()
                        .map(|owner| owner_name(owner).into())
                        .collect::<Vec<_>>(),
                    outcome.retry_mode,
                )? {
                    return Ok(EventResult::None);
                }
                if outcome.nudge.is_some() {
                    state.pending_nudge = outcome.nudge;
                }
                let replacement = match outcome.replacement {
                    StreamReplacement::Truncated(message) => *message,
                    StreamReplacement::ErrorShell(shell) => {
                        let mut message = assistant.clone();
                        message.content = shell.content;
                        message.stop_reason = shell.stop_reason;
                        message.error_message = Some(shell.error_message);
                        message
                    }
                };
                return Ok(EventResult::MessageEnd {
                    message: Some(AgentMessage::Llm(maho_ai::types::Message::Assistant(
                        std::sync::Arc::new(replacement),
                    ))),
                });
            } else if let Some(text) = text {
                state.repetitive_turns.record_completed_turn(&text);
            }
        }
        ExtensionEvent::AgentSettled { .. } => {
            let nudge = state.pending_nudge.take();
            if state.generation_state.user_cancelled || state.settling_user_abort {
                state.settling_user_abort = false;
                return Ok(EventResult::None);
            }
            let Some(nudge) = nudge else {
                return Ok(EventResult::None);
            };
            if let Some(rule) = nudge.details.rules.first() {
                // PERF-DIVERGENCE(senpi ttsr follow-up-limit.ts): upstream scans a copy of every
                // entry; this asks the host for only the entries the two scans below can decide on
                // (`is_correction_loop_entry`), so the rest of the history is never materialized.
                let mut entries = Vec::new();
                ctx.session_manager
                    .for_each_entry_where(&is_correction_loop_entry, &mut |entry| {
                        entries.push(entry.data);
                    });
                if rule_already_corrected(&entries, rule) {
                    stop_correction_loop(api, ctx, &entries, rule, &nudge.details.rules)?;
                    return Ok(EventResult::None);
                }
            }
            api.continue_interrupted_turn(CustomMessage {
                custom_type: nudge.custom_type,
                content: vec![ToolContent::text(nudge.content)],
                display: nudge.display,
                details: Some(serde_json::json!({"rules":nudge.details.rules})),
            })?;
        }
        _ => {}
    }
    Ok(EventResult::None)
}
/// senpi#2967/#3014: a rule that already sent its one correction since the user's last message stops
/// the loop instead of nudging again. The stop entry, event and warning come first, so a failing
/// `engine-paused` publication is logged without hiding them.
fn stop_correction_loop(
    api: &ExtensionApi,
    ctx: &ExtensionContext,
    entries: &[serde_json::Value],
    rule: &str,
    rules: &[String],
) -> Result<(), ExtensionFailure> {
    api.append_entry(
        TTSR_LOOP_STOPPED_ENTRY_TYPE,
        Some(serde_json::json!({"rules":rules,"at":now()})),
    )?;
    api.events
        .emit(TTSR_LOOP_STOPPED_EVENT, &serde_json::json!({"rules":rules}));
    ctx.ui.notify(
        &ttsr_loop_stopped_notice(rule),
        maho_ext_api::NotificationType::Warning,
    );
    if maho_core::engine_paused::engine_pause_since_last_turn(entries) {
        return Ok(());
    }
    if let Err(error)=api.append_entry(maho_core::engine_paused::ENGINE_PAUSED_ENTRY_TYPE,Some(serde_json::json!({"reason":"repetition","rule":rule,"customType":TTSR_INJECTION_CUSTOM_TYPE,"at":now()}))) {
        let data=serde_json::Map::from_iter([("kind".to_owned(),serde_json::Value::from("engine-paused")),("error".to_owned(),serde_json::Value::from(error.message))]);
        maho_core::session_log::SessionLogger::create(Some(&ctx.agent_dir.to_string_lossy()),Default::default()).warn("engine_turn_record_write_failed",Some(&data));
    }
    Ok(())
}
pub struct TtsrExtension;
fn interrupt_input(
    state: &Arc<Mutex<State>>,
    data: &str,
    keys: &maho_tui::keybindings::KeybindingsManager,
) -> Option<maho_ext_api::TerminalInputResult> {
    if keys.matches(data, "app.interrupt") {
        state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cancel();
    }
    None
}
impl Extension for TtsrExtension {
    fn register(&self, api: &mut ExtensionApi) {
        maho_ext_rule_activation::register_rule_activation_renderer(api);
        api.register_flag(
            "ttsr-disabled",
            FlagType::Boolean {
                default: Some(false),
            },
            Some("Disable TTSR stream-rule detection.".into()),
        );
        api.register_flag(
            "ttsr-rules-disabled",
            FlagType::String {
                default: Some(String::new()),
            },
            Some("Comma-separated TTSR rule names to disable.".into()),
        );
        let state = Arc::new(Mutex::new(State::default()));
        let public = Arc::clone(&state);
        register_ttsr_commands(
            api,
            Arc::new(move || {
                public
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .public_state()
            }),
        );
        let actions = Arc::new(ExtensionApi::new(
            api.registered.clone(),
            api.profile.clone(),
            api.events.clone(),
            api.runtime.clone(),
        ));
        for kind in [
            EventKind::SessionStart,
            EventKind::SessionAbort,
            EventKind::Input,
            EventKind::AgentEnd,
            EventKind::TurnStart,
            EventKind::TurnEnd,
            EventKind::MessageUpdate,
            EventKind::MessageEnd,
            EventKind::AgentSettled,
        ] {
            let state = Arc::clone(&state);
            let actions = Arc::clone(&actions);
            api.on(
                kind,
                Arc::new(move |event, ctx| {
                    let state = Arc::clone(&state);
                    let actions = Arc::clone(&actions);
                    Box::pin(async move {
                        let initializing = state
                            .lock()
                            .map_err(|error| ExtensionFailure::new(error.to_string()))?
                            .watcher
                            .is_none();
                        if initializing
                            && matches!(
                                event,
                                ExtensionEvent::SessionStart(_)
                                    | ExtensionEvent::TurnStart { .. }
                                    | ExtensionEvent::MessageUpdate { .. }
                            )
                        {
                            // PERF-DIVERGENCE(senpi ttsr index.ts): upstream reads the rule
                            // directories synchronously inside the handler; this port reads them
                            // asynchronously here, before the state lock is taken.
                            let discovered =
                                crate::discovery::discover_ttsr_rules_default(&ctx.cwd)
                                    .await
                                    .rules;
                            state
                                .lock()
                                .map_err(|error| ExtensionFailure::new(error.to_string()))?
                                .initialize(&actions, ctx, discovered);
                        }
                        let result = {
                            let mut locked = state
                                .lock()
                                .map_err(|error| ExtensionFailure::new(error.to_string()))?;
                            handle(&mut locked, &actions, event, ctx)?
                        };
                        if initializing
                            && ctx.mode == maho_ext_api::ExtensionMode::Tui
                            && state
                                .lock()
                                .map_err(|error| ExtensionFailure::new(error.to_string()))?
                                .watcher
                                .is_some()
                        {
                            let _ = ctx.ui.on_terminal_input(Arc::new(move |data| {
                                interrupt_input(
                                    &state,
                                    data,
                                    &maho_tui::keybindings::get_keybindings(),
                                )
                            }));
                        }
                        Ok(result)
                    })
                }),
            );
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_restored_entry_filter_gives_the_same_answer_on_the_resident_form() {
        let long = "x".repeat(64 * 1024);
        let token = format!("{}{}", maho_ext_api::RESIDENT_STRING_PREFIX, "0".repeat(64));
        // (materialized, resident): the host tokenizes only large strings, never `type` or `role`.
        let pairs = [
            (
                serde_json::json!({"type": "custom", "customType": "rule-activation", "data": {"note": long}}),
                serde_json::json!({"type": "custom", "customType": "rule-activation", "data": {"note": token}}),
            ),
            (
                serde_json::json!({"type": "message", "message": {"role": "assistant", "content": [{"type": "text", "text": long}]}}),
                serde_json::json!({"type": "message", "message": {"role": "assistant", "content": [{"type": "text", "text": token}]}}),
            ),
            (
                serde_json::json!({"type": "message", "message": {"role": "user", "content": long}}),
                serde_json::json!({"type": "message", "message": {"role": "user", "content": token}}),
            ),
            (
                serde_json::json!({"type": "custom_message", "customType": "x", "content": long}),
                serde_json::json!({"type": "custom_message", "customType": "x", "content": token}),
            ),
        ];
        for (materialized, resident) in &pairs {
            assert_eq!(is_restored_entry(resident), is_restored_entry(materialized));
        }
        let kept = pairs
            .iter()
            .map(|(_, resident)| is_restored_entry(resident))
            .collect::<Vec<_>>();
        assert_eq!(kept, [true, true, false, false]);
    }
    #[test]
    fn activation_failure_appends_remediation_error_and_preserves_failure_message() {
        use maho_ext_api::*;
        struct Capture(Mutex<Vec<JsonValue>>);
        impl ExtensionActions for Capture {
            fn append_entry(
                &self,
                kind: &str,
                data: Option<JsonValue>,
            ) -> Result<(), ExtensionFailure> {
                if kind == "rule-activation" {
                    return Err("fixture activation failure".into());
                }
                assert_eq!(kind, "ttsr-remediation-error");
                self.0.lock().unwrap().push(data.unwrap());
                Ok(())
            }
            fn send_message(
                &self,
                _: CustomMessage,
                _: SendMessageOptions,
            ) -> Result<(), ExtensionFailure> {
                Err("unexpected message".into())
            }
            fn send_user_message(
                &self,
                _: UserMessageContent,
                _: SendUserMessageOptions,
            ) -> Result<(), ExtensionFailure> {
                Err("unexpected user message".into())
            }
            fn get_all_tools(&self) -> Result<Vec<ToolInfo>, ExtensionFailure> {
                Ok(Vec::new())
            }
        }
        let capture = Arc::new(Capture(Mutex::new(Vec::new())));
        let runtime = ExtensionRuntime::default();
        runtime.bind(capture.clone());
        let api = ExtensionApi::new(
            LoadedExtension::new("ttsr", "/tmp".into(), SourceInfo::default()),
            ExtensionSessionProfile::default(),
            EventBus::default(),
            runtime,
        );
        assert!(
            !record_remediation_injection(
                &api,
                "collapse-repetition",
                &["collapse-repetition".into()],
                "nudge"
            )
            .unwrap()
        );
        let entries = capture.0.lock().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["message"], "fixture activation failure");
        assert!(entries[0]["at"].is_u64());
    }
    #[test]
    fn already_corrected_rule_stops_the_loop_and_survives_a_failing_pause_record() {
        use maho_ext_api::*;
        #[derive(Default)]
        struct Capture(Mutex<Vec<(String, JsonValue)>>);
        impl ExtensionActions for Capture {
            fn append_entry(
                &self,
                kind: &str,
                data: Option<JsonValue>,
            ) -> Result<(), ExtensionFailure> {
                if kind == "engine-paused" {
                    return Err("Engine pause publication refused".into());
                }
                self.0.lock().unwrap().push((kind.into(), data.unwrap()));
                Ok(())
            }
            fn send_message(
                &self,
                _: CustomMessage,
                _: SendMessageOptions,
            ) -> Result<(), ExtensionFailure> {
                Err("unexpected message".into())
            }
            fn send_user_message(
                &self,
                _: UserMessageContent,
                _: SendUserMessageOptions,
            ) -> Result<(), ExtensionFailure> {
                Err("unexpected user message".into())
            }
            fn get_all_tools(&self) -> Result<Vec<ToolInfo>, ExtensionFailure> {
                Ok(Vec::new())
            }
        }
        #[derive(Default)]
        struct Ui(Mutex<Vec<(String, NotificationType)>>);
        impl ExtensionUi for Ui {
            fn select<'a>(
                &'a self,
                _: &'a str,
                _: &'a [String],
                _: ExtensionUiDialogOptions,
            ) -> UiFuture<'a, Option<String>> {
                Box::pin(async { None })
            }
            fn confirm<'a>(
                &'a self,
                _: &'a str,
                _: &'a str,
                _: ExtensionUiDialogOptions,
            ) -> UiFuture<'a, bool> {
                Box::pin(async { false })
            }
            fn input<'a>(
                &'a self,
                _: &'a str,
                _: Option<&'a str>,
                _: ExtensionUiDialogOptions,
            ) -> UiFuture<'a, Option<String>> {
                Box::pin(async { None })
            }
            fn notify(&self, message: &str, kind: NotificationType) {
                self.0.lock().unwrap().push((message.into(), kind));
            }
            fn set_status(&self, _: &str, _: Option<&str>) {}
            fn set_widget(&self, _: &str, _: Option<WidgetContent>, _: ExtensionWidgetOptions) {}
            fn set_header(&self, _: Option<ComponentFactory>) {}
            fn set_footer(&self, _: Option<ComponentFactory>) {}
            fn set_title(&self, _: &str) {}
            fn paste_to_editor(&self, _: &str) {}
            fn set_editor_text(&self, _: &str) {}
            fn get_editor_text(&self) -> String {
                String::new()
            }
            fn custom(
                &self,
                _: ComponentFactory,
                _: CustomUiOptions,
            ) -> ExtensionFuture<'_, JsonValue> {
                Box::pin(async { Err("UI not available".into()) })
            }
            fn theme(&self) -> Theme {
                Theme::default()
            }
        }
        struct Session;
        impl ToolSessionManager for Session {
            fn session_id(&self) -> &str {
                "s"
            }
            fn session_file(&self) -> Option<&std::path::Path> {
                None
            }
        }
        impl SessionManager for Session {
            fn get_entries(&self) -> Vec<SessionEntry> {
                Vec::new()
            }
            fn get_branch(&self) -> Vec<SessionEntry> {
                Vec::new()
            }
            fn get_leaf_id(&self) -> Option<String> {
                None
            }
            fn get_session_name(&self) -> Option<String> {
                None
            }
        }
        struct Registry;
        impl ModelRegistry for Registry {
            fn get_all(&self) -> Vec<Model> {
                Vec::new()
            }
            fn get_available(&self) -> Vec<Model> {
                Vec::new()
            }
            fn find(&self, _: &str, _: &str) -> Option<Model> {
                None
            }
            fn has_configured_auth(&self, _: &Model) -> bool {
                false
            }
            fn get_api_key_for_provider<'a>(
                &'a self,
                _: &'a str,
            ) -> ExtensionFuture<'a, Option<String>> {
                Box::pin(async { Ok(None) })
            }
        }
        let agent_dir = tempfile::tempdir().unwrap();
        let ui = Arc::new(Ui::default());
        let ctx = ExtensionContext {
            ui: ui.clone(),
            mode: ExtensionMode::Rpc,
            has_ui: false,
            cwd: "/tmp".into(),
            agent_dir: agent_dir.path().into(),
            session_manager: Arc::new(Session),
            model_registry: Arc::new(Registry),
            model: None,
            thinking_level: None,
            service_tier: None,
            effective_service_tier: None,
            scoped_models: Vec::new(),
            goal_store_file: None,
            loaded_extension_paths: Vec::new(),
            signal: None,
            steering_signal: None,
            is_idle_fn: Arc::new(|| true),
            wait_for_idle_fn: Arc::new(|| Box::pin(async {})),
            is_project_trusted_fn: Arc::new(|| true),
            is_compacting_fn: Arc::new(|| false),
            get_system_prompt_fn: Arc::new(String::new),
            get_system_prompt_options_fn: Arc::new(BuildSystemPromptOptions::default),
            registered_mcp_servers: Vec::new(),
            update_tool_hook_status: None,
            idle_coordinator: None,
            logger: None,
            defer_macrotask: None,
            compaction_signal: Default::default(),
        };
        let capture = Arc::new(Capture::default());
        let runtime = ExtensionRuntime::default();
        runtime.bind(capture.clone());
        let api = ExtensionApi::new(
            LoadedExtension::new("ttsr", "/tmp".into(), SourceInfo::default()),
            ExtensionSessionProfile::default(),
            EventBus::default(),
            runtime,
        );
        let stopped = Arc::new(Mutex::new(Vec::new()));
        let sink = stopped.clone();
        let _subscription = api.events.on(
            TTSR_LOOP_STOPPED_EVENT,
            Arc::new(move |event| sink.lock().unwrap().push(event.clone())),
        );
        let entries = [
            serde_json::json!({"type":"message","message":{"role":"user","content":"work"}}),
            serde_json::json!({"type":"custom_message","customType":TTSR_INJECTION_CUSTOM_TYPE,"details":{"rules":["repetitive-turns"]}}),
        ];
        assert!(rule_already_corrected(&entries, "repetitive-turns"));
        stop_correction_loop(
            &api,
            &ctx,
            &entries,
            "repetitive-turns",
            &["repetitive-turns".into()],
        )
        .unwrap();
        let appended = capture.0.lock().unwrap();
        assert_eq!(appended.len(), 1);
        assert_eq!(appended[0].0, TTSR_LOOP_STOPPED_ENTRY_TYPE);
        assert_eq!(
            appended[0].1["rules"],
            serde_json::json!(["repetitive-turns"])
        );
        assert_eq!(
            *stopped.lock().unwrap(),
            [serde_json::json!({"rules":["repetitive-turns"]})]
        );
        assert_eq!(
            *ui.0.lock().unwrap(),
            [(
                ttsr_loop_stopped_notice("repetitive-turns"),
                NotificationType::Warning
            )]
        );
        let log = std::fs::read_to_string(agent_dir.path().join("logs/session.log")).unwrap();
        let record: serde_json::Value =
            serde_json::from_str(log.trim().lines().last().unwrap()).unwrap();
        assert_eq!(
            (
                record["level"].as_str(),
                record["event"].as_str(),
                record["kind"].as_str()
            ),
            (
                Some("warn"),
                Some("engine_turn_record_write_failed"),
                Some("engine-paused")
            )
        );
    }
    /// Both scans answer the same over the kept entries as over the whole history, for every
    /// sequence of up to four sample entries.
    #[test]
    fn correction_loop_scans_match_over_the_kept_entries() {
        use maho_core::engine_paused::{ENGINE_PAUSED_ENTRY_TYPE, engine_pause_since_last_turn};
        use maho_core::engine_turn_limit::ENGINE_TURN_START_ENTRY_TYPE;
        use serde_json::json;
        let samples = [
            json!({"type": "message", "message": {"role": "user", "content": "go"}}),
            json!({"type": "message", "message": {"role": "assistant", "content": []}}),
            json!({"type": "custom_message", "customType": TTSR_INJECTION_CUSTOM_TYPE, "details": {"rules": ["r"]}}),
            json!({"type": "custom_message", "customType": TTSR_INJECTION_CUSTOM_TYPE, "details": {"rules": ["other"]}}),
            json!({"type": "custom_message", "customType": "session-resumed", "details": {"rules": ["r"]}}),
            json!({"type": "custom_message", "customType": "foreign", "details": {"rules": ["r"]}}),
            json!({"type": "custom", "customType": TTSR_INJECTION_CUSTOM_TYPE, "data": {"rules": ["r"]}}),
            json!({"type": "custom", "customType": ENGINE_PAUSED_ENTRY_TYPE, "data": {}}),
            json!({"type": "custom", "customType": ENGINE_TURN_START_ENTRY_TYPE, "data": {}}),
            json!({"type": "custom", "customType": "foreign", "data": {}}),
            json!({"type": "compaction", "summary": "s"}),
        ];
        let mut sequences: Vec<Vec<serde_json::Value>> = vec![Vec::new()];
        let mut frontier = sequences.clone();
        for _ in 0..4 {
            frontier = frontier
                .iter()
                .flat_map(|prefix| {
                    samples.iter().map(move |sample| {
                        let mut next = prefix.clone();
                        next.push(sample.clone());
                        next
                    })
                })
                .collect();
            sequences.extend(frontier.iter().cloned());
        }
        assert_eq!(sequences.len(), 1 + 11 + 121 + 1331 + 14641);
        for entries in &sequences {
            let kept: Vec<serde_json::Value> = entries
                .iter()
                .filter(|entry| is_correction_loop_entry(entry))
                .cloned()
                .collect();
            for rule in ["r", "other"] {
                assert_eq!(
                    rule_already_corrected(&kept, rule),
                    rule_already_corrected(entries, rule),
                    "{entries:?} {rule}"
                );
            }
            assert_eq!(
                engine_pause_since_last_turn(&kept),
                engine_pause_since_last_turn(entries),
                "{entries:?}"
            );
        }
    }
    #[test]
    fn native_registration_exposes_flags_command_and_nine_hooks() {
        let mut api = ExtensionApi::new(
            maho_ext_api::LoadedExtension::new("ttsr", ".".into(), Default::default()),
            Default::default(),
            Default::default(),
            Default::default(),
        );
        TtsrExtension.register(&mut api);
        assert_eq!(api.registered.handlers.len(), 9);
        assert_eq!(api.registered.commands[0].name, "ttsr");
        assert_eq!(api.registered.flags.len(), 2);
        assert!(
            api.registered
                .entry_renderers
                .contains_key("rule-activation")
        );
    }
    #[test]
    fn cancel_drops_remediation_and_disarms_recovery() {
        let mut state = State {
            pending_nudge: Some(build_nudge_message("test", "test")),
            ..Default::default()
        };
        state.cancel();
        assert!(state.generation_state.user_cancelled);
        assert!(state.pending_nudge.is_none());
    }
    #[test]
    fn configured_interrupt_cancels_pending_remediation_without_consuming_input() {
        use maho_tui::keybindings::{
            KeybindingDefinition, KeybindingDefinitions, KeybindingsManager,
        };
        let mut definitions = KeybindingDefinitions::new();
        definitions.insert(
            "app.interrupt".into(),
            KeybindingDefinition {
                default_keys: "escape".into(),
                description: Some("interrupt".into()),
            },
        );
        let keys = KeybindingsManager::new(definitions, Default::default());
        let state = Arc::new(Mutex::new(State {
            pending_nudge: Some(build_nudge_message("test", "test")),
            ..Default::default()
        }));
        assert!(interrupt_input(&state, "x", &keys).is_none());
        assert!(state.lock().unwrap().pending_nudge.is_some());
        assert!(interrupt_input(&state, "\u{1b}", &keys).is_none());
        assert!(state.lock().unwrap().generation_state.user_cancelled);
        assert!(state.lock().unwrap().pending_nudge.is_none());
    }
    #[test]
    fn generation_reset_preserves_queued_nudge_but_releases_abort_claim() {
        let mut state = State {
            pending_nudge: Some(build_nudge_message("test", "test")),
            generation_state: GenerationDetectionState {
                abort_claimed: true,
                ..Default::default()
            },
            ..Default::default()
        };
        state.reset_generation();
        assert!(!state.generation_state.abort_claimed);
        assert!(state.pending_nudge.is_some());
        assert_eq!(state.generation, 1);
    }
}
