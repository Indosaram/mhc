use crate::provider_native_rendering::{
    format_provider_native_body, format_provider_native_summary,
};
use maho_ai::types::{AssistantMessage, ContentBlock, StopReason};
use maho_ai::utils::provider_failure_description::{
    describe_provider_failure_for_user, strip_turn_retry_suppression_prefix,
};
use maho_ai::utils::retry::ProviderStallDescriptionOptions;

#[derive(Default, Debug, PartialEq)]
pub struct PrintOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
}
pub async fn run_print_runtime(
    runtime: &maho_core::agent_session_runtime::AgentSessionRuntime,
    scope: &maho_ai::node::provider_scope::ProviderScope,
    json_mode: bool,
    initial: Option<(String, Vec<maho_ai::types::ImageContent>)>,
    messages: &[String],
    output: impl tokio::io::AsyncWrite + Unpin,
    diagnostics: impl tokio::io::AsyncWrite + Unpin,
) -> std::io::Result<i32> {
    let result = maho_ai::node::provider_scope::run_with_provider_scope_async(
        scope,
        run_print_session(
            runtime.session(),
            json_mode,
            initial,
            messages,
            output,
            diagnostics,
        ),
    )
    .await
    .map_err(std::io::Error::other);
    let disposed = crate::session_teardown::dispose_runtime(runtime, scope)
        .await
        .map_err(std::io::Error::other);
    let result = result?;
    disposed?;
    result
}
pub async fn run_print_session(
    session: &maho_core::agent_session::AgentSession,
    json_mode: bool,
    initial: Option<(String, Vec<maho_ai::types::ImageContent>)>,
    messages: &[String],
    mut output: impl tokio::io::AsyncWrite + Unpin,
    mut diagnostics: impl tokio::io::AsyncWrite + Unpin,
) -> std::io::Result<i32> {
    use tokio::io::AsyncWriteExt;
    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    let event_session = session.weak_accessor();
    let _subscription = session.subscribe(std::sync::Arc::new(move |event| {
        // Text mode never reads the wire record, so skip serializing it.
        if !json_mode {
            let _ = sender.send((fallback_diagnostic(event), Ok(serde_json::Value::Null)));
            return;
        }
        let mut record = match event {
            maho_ext_api::AgentSessionEvent::Agent(maho_ext_api::AgentEvent::MessageUpdate {
                message,
                assistant_message_event,
            }) => stripped_message_update(message, assistant_message_event)
                .unwrap_or_else(|| crate::session_binding::session_event_record(event)),
            _ => crate::session_binding::session_event_record(event),
        };
        // senpi publishes `message_update` with `resolvedToolName` (core/tool-call-display-name.ts).
        if let (
            Ok(record),
            maho_ext_api::AgentSessionEvent::Agent(
                update @ maho_ext_api::AgentEvent::MessageUpdate { .. },
            ),
        ) = (&mut record, event)
            && let Some(name) = event_session()
                .and_then(|session| session.message_update_resolved_tool_name(update))
        {
            record["resolvedToolName"] = name.into();
        }
        let _ = sender.send((fallback_diagnostic(event), record));
    }));
    if json_mode && let Some(header) = session.with_session_manager(|manager| manager.header()) {
        output
            .write_all(crate::jsonl::serialize_json_line(&header)?.as_bytes())
            .await?;
    }
    // A turn only runs when a prompt was supplied; with none (an empty/`--no-...` invocation) the
    // session never settles a turn, so no `agent_idle` is expected and the runner must not wait.
    let ran_prompt = initial.is_some() || !messages.is_empty();
    // Subscribed before any prompt runs, so every work the turns start is seen.
    let awaited = std::sync::Arc::new(AwaitedWakes::default());
    let observer = awaited.clone();
    let _awaited_subscription = session.on_extension_event(
        "wake_source_state",
        std::sync::Arc::new(move |state: &serde_json::Value| observer.observe(state)),
    );
    let prompts = async {
        if let Some((text, images)) = initial {
            session
                .prompt(
                    &text,
                    maho_core::agent_session::PromptOptions {
                        images: Some(images),
                        session_title_prompt: Some(
                            maho_core::agent_session::SessionTitlePrompt::Disabled,
                        ),
                        ..Default::default()
                    },
                )
                .await?;
        }
        for text in messages {
            session
                .prompt(
                    text,
                    maho_core::agent_session::PromptOptions {
                        session_title_prompt: Some(
                            maho_core::agent_session::SessionTitlePrompt::Disabled,
                        ),
                        ..Default::default()
                    },
                )
                .await?;
        }
        Ok::<bool, String>(wait_for_awaited_wakes(session, &awaited).await)
    };
    tokio::pin!(prompts);
    let mut agent_idle_seen = false;
    let result = loop {
        tokio::select! {
            result=&mut prompts=>break result,
            event=events.recv()=>if let Some((diagnostic,event))=event{
                if let Some(diagnostic)=diagnostic{diagnostics.write_all(diagnostic.as_bytes()).await?;}
                if json_mode{let event=event.map_err(std::io::Error::other)?;let event=crate::json_event::to_json_event(&event).map_err(std::io::Error::other)?;if event["type"]=="agent_idle"{agent_idle_seen=true;}output.write_all(crate::jsonl::serialize_json_line(&event)?.as_bytes()).await?;}
            }
        }
    };
    // senpi's print mode finishes after `waitForSettledSessionWork`, which covers the settlement-
    // deferred `agent_idle` emission. That record is published by a task spawned during settlement,
    // so it can arrive just after the prompts future settles; await that exact record (bounded)
    // before exiting so the JSON stream carries the same terminal event as the pinned runner.
    if json_mode && ran_prompt && result.is_ok() && !agent_idle_seen {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, events.recv()).await {
                Ok(Some((diagnostic, event))) => {
                    if let Some(diagnostic) = diagnostic {
                        diagnostics.write_all(diagnostic.as_bytes()).await?;
                    }
                    let event = event.map_err(std::io::Error::other)?;
                    let event =
                        crate::json_event::to_json_event(&event).map_err(std::io::Error::other)?;
                    let idle = event["type"] == "agent_idle";
                    output
                        .write_all(crate::jsonl::serialize_json_line(&event)?.as_bytes())
                        .await?;
                    if idle {
                        break;
                    }
                }
                Ok(None) | Err(_) => break,
            }
        }
    }
    while let Ok((diagnostic, event)) = events.try_recv() {
        if let Some(diagnostic) = diagnostic {
            diagnostics.write_all(diagnostic.as_bytes()).await?;
        }
        if json_mode {
            let event = event.map_err(std::io::Error::other)?;
            let event = crate::json_event::to_json_event(&event).map_err(std::io::Error::other)?;
            output
                .write_all(crate::jsonl::serialize_json_line(&event)?.as_bytes())
                .await?;
        }
    }
    let wake_wait_expired = matches!(result, Ok(false));
    let exit_code = match result {
        Err(error) => {
            diagnostics
                .write_all(format!("{error}\n").as_bytes())
                .await?;
            1
        }
        // PERF-DIVERGENCE(modes/print-mode.ts): upstream scans the live message array for the last
        // assistant; `messages()` would copy and hydrate the whole transcript, so only the newest
        // assistant is copied (and hydrated) here. It is the same message.
        Ok(_) if !json_mode => {
            let assistant = session.last_runtime_assistant();
            let rendered =
                format_print_result(assistant.as_ref()).map_err(std::io::Error::other)?;
            output.write_all(rendered.stdout.as_bytes()).await?;
            diagnostics.write_all(rendered.stderr.as_bytes()).await?;
            rendered.exit_code
        }
        // senpi v2026.10.27-2: JSON mode shares text mode's exit status, so a parent that only checks
        // the code never takes an errored or aborted run for success.
        Ok(_) => i32::from(json_run_failed(session.last_runtime_assistant().as_ref())),
    };
    // A run that gave up on its own background work did not finish it: a parent that only checks
    // the code must not take it for success.
    let exit_code = if wake_wait_expired {
        diagnostics
            .write_all(format!("{WAKE_WAIT_EXPIRED}\n").as_bytes())
            .await?;
        1
    } else if exit_code == 0 && session.agent().has_queued_messages() {
        // A notice or message no turn could take (a wake turn whose compaction failed) went unread.
        diagnostics
            .write_all(format!("{QUEUED_INPUT_UNREAD}\n").as_bytes())
            .await?;
        1
    } else {
        exit_code
    };
    output.flush().await?;
    diagnostics.flush().await?;
    Ok(exit_code)
}
const QUEUED_INPUT_UNREAD: &str =
    "The run ended with queued messages the model never read, so its result may be incomplete.";
const WAKE_WAIT_EXPIRED: &str = "Stopped waiting for background work: no progress within the turn inactivity limit (turn_inactivity_ms), so its result was not collected.";
/// What the session's wake sources say a print run must wait for: each source's `awaitedCount`
/// from its `wake_source_state`. The terminal counts live monitors and auto-detached commands while
/// their notices wake the session (not an explicit `run_in_background` session or one with notify
/// off); `omo-dag` counts workflow runs whose settle notice will, `senpi-task` background tasks
/// whose result will, and `mhc-team` teams with updates to come. Every other source counts zero.
#[derive(Default)]
struct AwaitedWakes {
    counts: std::sync::Mutex<std::collections::BTreeMap<String, u64>>,
    changed: tokio::sync::Notify,
}
impl AwaitedWakes {
    fn observe(&self, state: &serde_json::Value) {
        let Some(source) = state.get("source").and_then(serde_json::Value::as_str) else {
            return;
        };
        let awaited = state
            .get("awaitedCount")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        {
            let mut counts = self
                .counts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if awaited == 0 {
                counts.remove(source);
            } else {
                counts.insert(source.to_owned(), awaited);
            }
        }
        self.changed.notify_one();
    }
    fn live(&self) -> bool {
        !self
            .counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }
}
/// DIVERGENCE(modes/print-mode.ts): upstream ends a print run at the first idle, so a `-p` child
/// (a task subagent) that ended its turn on a live monitor or an auto-detached command ("end your
/// turn: completion will be reported") exited, killed that work, and reported done without the
/// result. The run instead stays up while [`AwaitedWakes`] is live, and each wake runs a turn; it
/// stops waiting after `turn_inactivity_ms` with no wake (never, when that limit is 0). Explicit
/// background sessions (a server left running on purpose) never hold it.
///
/// Returns `false` when it stopped waiting with awaited work still live.
async fn wait_for_awaited_wakes(
    session: &maho_core::agent_session::AgentSession,
    awaited: &std::sync::Arc<AwaitedWakes>,
) -> bool {
    // A woken turn shows up as session events: settle it before waiting again.
    let on_event = awaited.clone();
    let _events = session.subscribe(std::sync::Arc::new(
        move |_: &maho_ext_api::AgentSessionEvent| on_event.changed.notify_one(),
    ));
    let limit = session.with_settings_manager(|settings| {
        maho_core::turn_deadline::resolve_turn_deadline_settings(
            settings.get_value("turn_inactivity_ms"),
            settings.get_value("turn_max_runtime_ms"),
        )
        .inactivity_ms
    });
    wait_while_woken(
        || awaited.live(),
        || session.wait_for_idle(),
        &awaited.changed,
        (limit > 0).then_some(std::time::Duration::from_millis(limit)),
    )
    .await
}
/// Settle the session, then, while `live`, wait for the next change and settle again. `limit`
/// bounds each wait with no change; `false` when it ran out with `live` still set.
async fn wait_while_woken<F: std::future::Future<Output = ()>>(
    live: impl Fn() -> bool,
    mut settle: impl FnMut() -> F,
    changed: &tokio::sync::Notify,
    limit: Option<std::time::Duration>,
) -> bool {
    loop {
        settle().await;
        if !live() {
            return true;
        }
        let next = changed.notified();
        match limit {
            Some(limit) => {
                if tokio::time::timeout(limit, next).await.is_err() {
                    return !live();
                }
            }
            None => next.await,
        }
    }
}
/// The `message_update` record `to_json_event` reads, without the cumulative `message` and
/// `partial` snapshots it discards (`partial` stays a trailing null so key order is unchanged).
/// `None` when the full record is needed: a non-assistant message, `toolcall_start` (reads
/// `partial`), or the terminal `done`/`error` events.
pub(crate) fn stripped_message_update(
    message: &maho_ext_api::AgentMessage,
    event: &maho_ai::types::AssistantMessageEvent,
) -> Option<Result<serde_json::Value, serde_json::Error>> {
    use maho_ai::types::AssistantMessageEvent as A;
    use serde_json::json;
    let assistant = message.as_assistant()?;
    let event = match event {
        A::Start { .. } => json!({"type":"start","partial":null}),
        A::TextStart { content_index, .. } => {
            json!({"type":"text_start","contentIndex":content_index,"partial":null})
        }
        A::TextDelta {
            content_index,
            delta,
            ..
        } => json!({"type":"text_delta","contentIndex":content_index,"delta":delta,"partial":null}),
        A::TextEnd {
            content_index,
            content,
            ..
        } => {
            json!({"type":"text_end","contentIndex":content_index,"content":content,"partial":null})
        }
        A::ThinkingStart { content_index, .. } => {
            json!({"type":"thinking_start","contentIndex":content_index,"partial":null})
        }
        A::ThinkingDelta {
            content_index,
            delta,
            ..
        } => {
            json!({"type":"thinking_delta","contentIndex":content_index,"delta":delta,"partial":null})
        }
        A::ThinkingEnd {
            content_index,
            content,
            ..
        } => {
            json!({"type":"thinking_end","contentIndex":content_index,"content":content,"partial":null})
        }
        A::ToolcallDelta {
            content_index,
            delta,
            ..
        } => {
            json!({"type":"toolcall_delta","contentIndex":content_index,"delta":delta,"partial":null})
        }
        A::ToolcallEnd {
            content_index,
            tool_call,
            ..
        } => {
            match serde_json::to_value(maho_ai::types::ContentBlock::ToolCall(tool_call.clone())) {
                Ok(tool_call) => {
                    json!({"type":"toolcall_end","contentIndex":content_index,"toolCall":tool_call,"partial":null})
                }
                Err(error) => return Some(Err(error)),
            }
        }
        A::ToolcallStart { .. } | A::Done { .. } | A::Error { .. } => return None,
    };
    Some(serde_json::to_value(assistant.usage).map(|usage|json!({"type":"message_update","message":{"role":"assistant","usage":usage},"assistantMessageEvent":event})))
}
pub fn fallback_diagnostic(event: &maho_ext_api::AgentSessionEvent) -> Option<String> {
    use maho_ext_api::AgentSessionEvent;
    match event {
        // senpi print-mode.ts: a usage limit names what hit it instead of the bare reason.
        AgentSessionEvent::RetryFallbackApplied {
            from,
            to,
            reason,
            limit,
            ..
        } => Some(format!(
            "Model fallback: {from} -> {to} ({})\n",
            maho_core::retry_fallback::usage_limit::usage_limit_cause(from, *limit)
                .unwrap_or_else(|| reason.clone())
        )),
        AgentSessionEvent::RetryFallbackExhausted {
            chain_key,
            last_error,
        } => {
            let summary = maho_core::retry_fallback::exhaustion::describe_fallback_exhaustion(
                last_error,
                &[],
            )
            .replace('\n', "; ");
            Some(format!(
                "Model fallback exhausted: {chain_key} ({summary})\n"
            ))
        }
        // senpi print-mode.ts (senpi#8758): a usage limit on a model no fallback chain governs.
        AgentSessionEvent::RetryFallbackUnavailable { model, .. } => Some(format!(
            "Model fallback unavailable: {model} hit a usage limit and no fallback chain governs it\n"
        )),
        AgentSessionEvent::RetryFallbackReverted { from, to, cause } => {
            let cause = if cause.as_deref() == Some("fallback-unusable") {
                format!(" ({from} cannot serve right now)")
            } else {
                String::new()
            };
            Some(format!("Model fallback reverted: {from} -> {to}{cause}\n"))
        }
        _ => None,
    }
}
/// Whether the last assistant message ended the run in failure (senpi print-mode `failed`).
pub fn json_run_failed(message: Option<&AssistantMessage>) -> bool {
    message.is_some_and(|message| {
        matches!(message.stop_reason, StopReason::Error | StopReason::Aborted)
    })
}
pub fn format_print_result(
    message: Option<&AssistantMessage>,
) -> Result<PrintOutput, serde_json::Error> {
    let Some(message) = message else {
        return Ok(PrintOutput::default());
    };
    if matches!(message.stop_reason, StopReason::Error | StopReason::Aborted) {
        let error = describe_provider_failure_for_user(
            message.error_message.as_deref(),
            &ProviderStallDescriptionOptions::default(),
        )
        .unwrap_or_else(|| {
            let stripped =
                strip_turn_retry_suppression_prefix(message.error_message.as_deref().unwrap_or(""));
            if stripped.is_empty() {
                format!("Request {}", message.stop_reason.as_str())
            } else {
                stripped
            }
        });
        return Ok(PrintOutput {
            stdout: String::new(),
            stderr: format!("{error}\n"),
            exit_code: 1,
        });
    }
    let mut output = PrintOutput::default();
    for content in &message.content {
        match content {
            ContentBlock::Text(text) => {
                output.stdout.push_str(&text.text);
                output.stdout.push('\n');
            }
            ContentBlock::ProviderNative(content) => {
                output.stdout.push_str(&format_provider_native_summary(
                    message.provider.as_str(),
                    &content.subtype,
                    &content.raw,
                    false,
                ));
                output.stdout.push('\n');
                output.stdout.push_str(&format_provider_native_body(
                    &content.subtype,
                    &content.raw,
                    false,
                )?);
                output.stdout.push('\n');
            }
            ContentBlock::Thinking(_) | ContentBlock::ToolCall(_) | ContentBlock::Image(_) => {}
        }
    }
    Ok(output)
}
/// Options for print mode (senpi `PrintModeOptions`).
#[derive(Debug, Clone, Default)]
pub struct PrintModeOptions {
    pub json_mode: bool,
    pub messages: Vec<String>,
    pub initial_message: Option<String>,
    pub initial_images: Vec<maho_ai::types::ImageContent>,
}
/// Run print (single-shot) mode: send the prompts, output the result, return the exit code
/// (senpi `runPrintMode`).
pub async fn run_print_mode(
    runtime: &maho_core::agent_session_runtime::AgentSessionRuntime,
    scope: &maho_ai::node::provider_scope::ProviderScope,
    options: PrintModeOptions,
    output: impl tokio::io::AsyncWrite + Unpin,
    diagnostics: impl tokio::io::AsyncWrite + Unpin,
) -> std::io::Result<i32> {
    let initial = options
        .initial_message
        .map(|text| (text, options.initial_images.clone()));
    run_print_runtime(
        runtime,
        scope,
        options.json_mode,
        initial,
        &options.messages,
        output,
        diagnostics,
    )
    .await
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn message(content: serde_json::Value, stop: &str, error: Option<&str>) -> AssistantMessage {
        serde_json::from_value(json!({"role":"assistant","content":content,"api":"openai-completions","provider":"faux","model":"faux-1","usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},"stopReason":stop,"errorMessage":error,"timestamp":0})).unwrap()
    }
    #[test]
    fn prints_text_blocks_with_newlines() {
        let message = message(
            json!([{"type":"text","text":"one"},{"type":"text","text":"two"}]),
            "stop",
            None,
        );
        assert_eq!(
            format_print_result(Some(&message)).unwrap().stdout,
            "one\ntwo\n"
        );
    }
    #[test]
    fn provider_native_uses_summary_and_body() {
        let message = message(
            json!([{"type":"providerNative","subtype":"image_generation_call","raw":{"result":"YWJj"}}]),
            "stop",
            None,
        );
        let output = format_print_result(Some(&message)).unwrap();
        assert!(output.stdout.ends_with("\n3 bytes\n"));
        assert!(!output.stdout.contains("YWJj"));
    }
    #[test]
    fn failed_turn_strips_internal_marker_and_exits_one() {
        let message = message(json!([]), "error", Some("senpi:no-turn-retry:failed"));
        assert_eq!(
            format_print_result(Some(&message)).unwrap(),
            PrintOutput {
                stdout: String::new(),
                stderr: "failed\n".into(),
                exit_code: 1
            }
        );
    }
    #[test]
    fn json_exit_status_fails_on_error_and_aborted_stops() {
        assert!(json_run_failed(Some(&message(
            json!([]),
            "error",
            Some("boom")
        ))));
        assert!(json_run_failed(Some(&message(json!([]), "aborted", None))));
        assert!(!json_run_failed(Some(&message(
            json!([{"type":"text","text":"ok"}]),
            "stop",
            None
        ))));
        assert!(!json_run_failed(None));
    }
    #[test]
    fn missing_error_uses_terminal_status() {
        let message = message(json!([]), "aborted", None);
        assert_eq!(
            format_print_result(Some(&message)).unwrap().stderr,
            "Request aborted\n"
        );
    }
    #[test]
    fn stripped_message_update_matches_full_record_json_event() {
        let partial = message(
            json!([{"type":"text","text":"ab"},{"type":"toolCall","id":"c1","name":"bash","arguments":{"x":1}}]),
            "stop",
            None,
        );
        let agent_message = maho_ext_api::AgentMessage::Llm(maho_ai::types::Message::Assistant(
            std::sync::Arc::new(partial.clone()),
        ));
        let tool_call: maho_ai::types::ToolCall =
            serde_json::from_value(json!({"id":"c1","name":"bash","arguments":{"x":1}})).unwrap();
        use maho_ai::types::AssistantMessageEvent as A;
        let events = vec![
            A::Start {
                partial: partial.clone(),
            },
            A::TextStart {
                content_index: 0,
                partial: partial.clone(),
            },
            A::TextDelta {
                content_index: 0,
                delta: "b".into(),
                partial: partial.clone(),
            },
            A::TextEnd {
                content_index: 0,
                content: "ab".into(),
                partial: partial.clone(),
            },
            A::ThinkingStart {
                content_index: 0,
                partial: partial.clone(),
            },
            A::ThinkingDelta {
                content_index: 0,
                delta: "t".into(),
                partial: partial.clone(),
            },
            A::ThinkingEnd {
                content_index: 0,
                content: "t".into(),
                partial: partial.clone(),
            },
            A::ToolcallDelta {
                content_index: 1,
                delta: "{".into(),
                partial: partial.clone(),
            },
            A::ToolcallEnd {
                content_index: 1,
                tool_call,
                partial: partial.clone(),
            },
        ];
        for assistant_message_event in events {
            let event =
                maho_ext_api::AgentSessionEvent::Agent(maho_ext_api::AgentEvent::MessageUpdate {
                    message: agent_message.clone(),
                    assistant_message_event: assistant_message_event.clone(),
                });
            let full = crate::session_binding::session_event_record(&event).unwrap();
            let stripped = stripped_message_update(&agent_message, &assistant_message_event)
                .unwrap()
                .unwrap();
            let expected = crate::jsonl::serialize_json_line(
                &crate::json_event::to_json_event(&full).unwrap(),
            )
            .unwrap();
            assert_eq!(
                crate::jsonl::serialize_json_line(
                    &crate::json_event::to_json_event(&stripped).unwrap()
                )
                .unwrap(),
                expected
            );
        }
        assert!(
            stripped_message_update(
                &agent_message,
                &A::ToolcallStart {
                    content_index: 1,
                    partial
                }
            )
            .is_none()
        );
    }
    // senpi test/print-mode-fallback-notice.test.ts: the fallback notices go to stderr in both modes.
    #[test]
    fn fallback_notices_are_stderr_diagnostics() {
        use maho_ext_api::AgentSessionEvent;
        let applied = AgentSessionEvent::RetryFallbackApplied {
            from: "anthropic/claude-opus-4-6".into(),
            to: "openai/gpt-4o".into(),
            chain_key: "anthropic/claude-opus-4-6".into(),
            reason: "billing".into(),
            limit: None,
        };
        assert_eq!(
            fallback_diagnostic(&applied).as_deref(),
            Some("Model fallback: anthropic/claude-opus-4-6 -> openai/gpt-4o (billing)\n")
        );
        let exhausted = AgentSessionEvent::RetryFallbackExhausted {
            chain_key: "anthropic/claude-opus-4-6".into(),
            last_error: "all models unavailable".into(),
        };
        assert_eq!(
            fallback_diagnostic(&exhausted).as_deref(),
            Some("Model fallback exhausted: anthropic/claude-opus-4-6 (all models unavailable)\n")
        );
        let reverted = AgentSessionEvent::RetryFallbackReverted {
            from: "openai/gpt-4o".into(),
            to: "anthropic/claude-opus-4-6".into(),
            cause: None,
        };
        assert_eq!(
            fallback_diagnostic(&reverted).as_deref(),
            Some("Model fallback reverted: openai/gpt-4o -> anthropic/claude-opus-4-6\n")
        );
        // senpi#8758: a usage limit no chain covers is named, with or without a known reset.
        let unavailable = |reset_at| AgentSessionEvent::RetryFallbackUnavailable {
            model: "openai/gpt-6.3-astra".into(),
            error: "429 usage limit reached".into(),
            reset_at,
        };
        for reset_at in [None, Some(1_797_892_076_000)] {
            assert_eq!(
                fallback_diagnostic(&unavailable(reset_at)).as_deref(),
                Some(
                    "Model fallback unavailable: openai/gpt-6.3-astra hit a usage limit and no fallback chain governs it\n"
                )
            );
        }
    }
    // senpi print-mode.ts `usageLimitCause(from, limit) ?? reason` and the `fallback-unusable` revert suffix.
    #[test]
    fn a_usage_limit_names_what_hit_it_and_a_stranded_revert_says_why() {
        use maho_ext_api::AgentSessionEvent;
        let applied = |limit| AgentSessionEvent::RetryFallbackApplied {
            from: "anthropic/claude-opus-4-6".into(),
            to: "openai/gpt-4o".into(),
            chain_key: "anthropic/claude-opus-4-6".into(),
            reason: "billing".into(),
            limit,
        };
        assert_eq!(
            fallback_diagnostic(&applied(Some(maho_ai::types::UsageLimitScope::Model))).as_deref(),
            Some(
                "Model fallback: anthropic/claude-opus-4-6 -> openai/gpt-4o (anthropic/claude-opus-4-6 hit its usage limit)\n"
            )
        );
        assert_eq!(
            fallback_diagnostic(&applied(Some(maho_ai::types::UsageLimitScope::Account)))
                .as_deref(),
            Some(
                "Model fallback: anthropic/claude-opus-4-6 -> openai/gpt-4o (the anthropic account hit its usage limit, so its other models were skipped)\n"
            )
        );
        let stranded = AgentSessionEvent::RetryFallbackReverted {
            from: "openai/gpt-4o".into(),
            to: "anthropic/claude-opus-4-6".into(),
            cause: Some("fallback-unusable".into()),
        };
        assert_eq!(
            fallback_diagnostic(&stranded).as_deref(),
            Some(
                "Model fallback reverted: openai/gpt-4o -> anthropic/claude-opus-4-6 (openai/gpt-4o cannot serve right now)\n"
            )
        );
    }
    // senpi test/print-mode.test.ts: an aborted or errored last assistant fails the run in both modes, and a
    // terminating tool result trailing the final answer leaves the text result intact.
    #[test]
    fn last_assistant_decides_the_exit_status_in_text_and_json() {
        let aborted = message(json!([]), "aborted", Some("user aborted"));
        assert_eq!(
            format_print_result(Some(&aborted)).unwrap(),
            PrintOutput {
                stdout: String::new(),
                stderr: "user aborted\n".into(),
                exit_code: 1
            }
        );
        assert!(json_run_failed(Some(&aborted)));
        let recovered = message(json!([{"type":"text","text":"recovered"}]), "stop", None);
        assert_eq!(format_print_result(Some(&recovered)).unwrap().exit_code, 0);
        assert!(!json_run_failed(Some(&recovered)));
        let final_answer = message(json!([{"type":"text","text":"final answer"}]), "stop", None);
        let messages = [maho_ext_api::AgentMessage::Llm(
            maho_ai::types::Message::Assistant(std::sync::Arc::new(final_answer)),
        )];
        let last = messages
            .iter()
            .rev()
            .find_map(|message| message.as_assistant());
        assert_eq!(format_print_result(last).unwrap().stdout, "final answer\n");
    }
    #[test]
    fn absent_assistant_outputs_nothing() {
        assert_eq!(format_print_result(None).unwrap(), PrintOutput::default());
    }
    fn terminal_state(source: &str, active: u64, awaited: u64) -> serde_json::Value {
        json!({"source":source,"activeCount":active,"awaitedCount":awaited})
    }
    // A `-p` child that ends its turn on an auto-detached wait stays up for its completion and the
    // turn it wakes, instead of exiting (and reporting done) at the first idle.
    #[tokio::test]
    async fn an_auto_detached_wait_holds_the_print_run_until_its_woken_turn_settles() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let awaited = AwaitedWakes::default();
        // Publishing the wait is a change, so the run re-checks after its first settle.
        awaited.observe(&terminal_state("terminal-background-sessions", 1, 1));
        let settles = AtomicUsize::new(0);
        let settled = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            wait_while_woken(
                || awaited.live(),
                || {
                    // The second settle is the woken turn; the wait's exit leaves the set.
                    if settles.fetch_add(1, Ordering::SeqCst) == 1 {
                        awaited.observe(&terminal_state("terminal-background-sessions", 0, 0));
                    }
                    std::future::ready(())
                },
                &awaited.changed,
                None,
            ),
        )
        .await
        .expect("the run ends once the awaited work is gone");
        assert!(settled);
        assert_eq!(settles.load(Ordering::SeqCst), 2);
    }
    // A server left running on purpose (`run_in_background`) must not keep a scripted `-p` run up.
    #[tokio::test]
    async fn an_explicit_background_server_does_not_hold_the_print_run() {
        let awaited = AwaitedWakes::default();
        awaited.observe(&terminal_state("terminal-background-sessions", 1, 0));
        // Another source without an `awaitedCount` does not hold it either.
        awaited.observe(&json!({"source":"other-source","activeCount":2}));
        let settled = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            wait_while_woken(
                || awaited.live(),
                || std::future::ready(()),
                &awaited.changed,
                None,
            ),
        )
        .await
        .expect("an explicit background session does not hold the run");
        assert!(settled);
    }
    #[test]
    fn awaited_wakes_track_each_source_until_it_reports_zero() {
        let awaited = AwaitedWakes::default();
        assert!(!awaited.live());
        awaited.observe(&terminal_state("terminal-monitors", 1, 1));
        awaited.observe(&terminal_state("terminal-background-sessions", 1, 1));
        awaited.observe(&terminal_state("terminal-monitors", 0, 0));
        assert!(awaited.live());
        // Notify turned off: the session is still live but no longer awaited.
        awaited.observe(&terminal_state("terminal-background-sessions", 1, 0));
        assert!(!awaited.live());
    }
    #[tokio::test]
    async fn a_print_run_without_wake_sources_ends_at_the_first_idle() {
        let changed = tokio::sync::Notify::new();
        let settles = std::sync::atomic::AtomicUsize::new(0);
        let settled = wait_while_woken(
            || false,
            || {
                settles.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::future::ready(())
            },
            &changed,
            None,
        )
        .await;
        assert!(settled);
        assert_eq!(settles.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
    #[tokio::test]
    async fn a_print_run_stops_waiting_at_the_inactivity_limit() {
        let changed = tokio::sync::Notify::new();
        let settled = wait_while_woken(
            || true,
            || std::future::ready(()),
            &changed,
            Some(std::time::Duration::ZERO),
        )
        .await;
        assert!(!settled);
    }
}
