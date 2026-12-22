//! A stream-rule interruption resumes by itself, in a real session over the faux provider.
use std::sync::{Arc, Mutex, PoisonError};

use maho_ai::providers::faux::{
    FauxAssistantMessageOptions, FauxModelDefinition, faux_assistant_message, faux_text,
    faux_thinking,
};
use maho_ai::types::{AssistantMessage, StopReason};
use maho_core::agent_session::PromptOptions;
use maho_ext_api::{
    AbortSource, AgentSessionEvent, CustomMessage, EventKind, EventResult, Extension, ExtensionApi,
    ExtensionEvent, InputSource, SendMessageOptions, ToolContent,
};
use maho_ext_host::loader::NativeExtensionFactory;
use maho_test_support::{
    faux::FauxScript,
    faux_session::{FauxSession, NativeSession},
};
use serde_json::{Value, json};

const RULE: &str = "collapse-repetition";

fn factory(path: &str, extension: impl Extension + 'static) -> NativeExtensionFactory {
    NativeExtensionFactory {
        path: path.into(),
        source_info: Default::default(),
        extension: Box::new(extension),
    }
}

fn faux(responses: Vec<AssistantMessage>) -> FauxSession {
    FauxSession::new(FauxScript {
        name: "ttsr-auto-resume".into(),
        prompt: "answer".into(),
        responses: Vec::new(),
    })
    .with_native_extension(factory("<ttsr>", maho_ext_ttsr::index::TtsrExtension))
    .with_native_responses(responses)
}

fn repeating() -> AssistantMessage {
    let line = "src/agent.rs:120: the session hold is still active while streaming\n";
    faux_assistant_message(vec![faux_thinking(&line.repeat(60))], Default::default())
}

fn answer(text: &str) -> AssistantMessage {
    faux_assistant_message(vec![faux_text(text)], Default::default())
}

/// A booted session with its events recorded from before the first prompt.
struct Live {
    native: NativeSession,
    idle: tokio::sync::mpsc::UnboundedReceiver<()>,
    retries: Arc<Mutex<usize>>,
    _subscription: Box<dyn std::any::Any>,
}

impl Live {
    async fn boot(faux: FauxSession) -> Self {
        let native = faux.run_native_handle().await.expect("native session");
        // The shipped session converts custom messages for the provider; the bare agent drops them.
        native
            .agent_session()
            .agent()
            .set_convert_to_llm(Arc::new(|messages| {
                Box::pin(async move { maho_agent::harness::messages::convert_to_llm(messages) })
            }));
        let (sender, idle) = tokio::sync::mpsc::unbounded_channel();
        let retries = Arc::new(Mutex::new(0));
        let counted = retries.clone();
        let subscription = native
            .agent_session()
            .subscribe(Arc::new(move |event| match event {
                AgentSessionEvent::AgentIdle => {
                    let _receiver_dropped = sender.send(());
                }
                AgentSessionEvent::AutoRetryStart { .. } => {
                    *counted.lock().unwrap_or_else(PoisonError::into_inner) += 1;
                }
                _ => {}
            }));
        Self {
            native,
            idle,
            retries,
            _subscription: Box::new(subscription),
        }
    }

    /// Submits `text` and waits for the session to go idle, automatic continuations included.
    async fn run(&mut self, text: &str, source: InputSource) {
        while self.idle.try_recv().is_ok() {}
        let options = PromptOptions {
            source: Some(source),
            ..Default::default()
        };
        self.native
            .agent_session()
            .prompt(text, options)
            .await
            .expect("prompt");
        self.settled().await;
    }

    async fn settled(&mut self) {
        tokio::time::timeout(std::time::Duration::from_secs(20), self.idle.recv())
            .await
            .expect("the session goes idle")
            .expect("open event stream");
    }

    fn calls(&self) -> usize {
        self.native.provider_calls().len()
    }

    fn retries(&self) -> usize {
        *self.retries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn entries(&self, custom_type: &str) -> Vec<Value> {
        self.native
            .entries()
            .into_iter()
            .filter(|entry| entry["customType"] == custom_type)
            .collect()
    }

    fn assistants(&self) -> Vec<Value> {
        self.native
            .entries()
            .into_iter()
            .filter(|entry| entry["type"] == "message" && entry["message"]["role"] == "assistant")
            .map(|entry| entry["message"].clone())
            .collect()
    }

    /// The last request carried the corrective message.
    fn last_request_has_nudge(&self) -> bool {
        let calls = self.native.provider_calls();
        let context = &calls.last().expect("a request").context;
        let opening = maho_ext_ttsr::prompts::COLLAPSE_RULE_CONTENT
            .lines()
            .next()
            .expect("rule text");
        format!("{:?}", context.messages).contains(opening)
    }
}

#[test]
fn a_repeating_stream_is_interrupted_nudged_and_resumed() {
    on_large_stack(|| async {
        let mut live = Live::boot(faux(vec![repeating(), answer("recovered")])).await;
        live.run("answer", InputSource::Interactive).await;

        assert_eq!(live.calls(), 2, "the next request starts without input");
        assert!(live.last_request_has_nudge());
        assert_eq!(live.entries("ttsr-injection").len(), 1);
        let assistants = live.assistants();
        assert_eq!(assistants[0]["stopReason"], "aborted");
        assert_eq!(
            assistants[0]["abortSource"], "stream_rule",
            "the interruption keeps its typed owner: {}",
            assistants[0]
        );
        assert_eq!(assistants[1]["stopReason"], "stop");
        live.native.close().await;
    });
}

/// The reported session: a stop hold is in force while the interrupted turn runs.
#[test]
fn a_rule_that_fires_under_a_leftover_session_hold_still_resumes() {
    on_large_stack(|| async {
        let mut live = Live::boot(faux(vec![
            answer("first"),
            repeating(),
            answer("recovered"),
        ]))
        .await;
        live.run("answer", InputSource::Interactive).await;
        live.native.agent_session().stop().await;
        // An extension's prompt runs without releasing what the person stopped.
        live.run("go on", InputSource::Extension).await;

        assert_eq!(live.calls(), 3, "the correction is not held");
        assert!(live.last_request_has_nudge());
        assert!(live.entries("session-notice").is_empty());
        assert_eq!(live.native.agent_session().holds().len(), 1);

        // The hold keeps doing its own job: an outside update still waits.
        live.native
            .agent_session()
            .send_custom_message(
                CustomMessage {
                    custom_type: "outside-update".into(),
                    content: vec![ToolContent::text("news")],
                    display: false,
                    details: None,
                },
                SendMessageOptions {
                    trigger_turn: true,
                    deliver_as: None,
                },
            )
            .await
            .expect("sent");
        assert_eq!(live.entries("session-notice").len(), 1);
        assert_eq!(live.calls(), 3);
        live.native.close().await;
    });
}

/// Aborts as the person would, at one point of the armed run.
struct UserStops {
    at: EventKind,
    armed: Arc<Mutex<bool>>,
}

impl Extension for UserStops {
    fn register(&self, api: &mut ExtensionApi) {
        let armed = self.armed.clone();
        api.on(
            self.at,
            Arc::new(move |event, ctx| {
                let interrupted = match event {
                    ExtensionEvent::MessageEnd { message } => message
                        .as_assistant()
                        .is_some_and(|message| message.stop_reason == StopReason::Aborted),
                    _ => true,
                };
                let stops = interrupted
                    && std::mem::take(&mut *armed.lock().unwrap_or_else(PoisonError::into_inner));
                let stopped = if stops {
                    ctx.abort(Some(AbortSource::User))
                } else {
                    Ok(())
                };
                Box::pin(async move { stopped.map(|()| EventResult::None) })
            }),
        );
    }
}

/// Before the rule fires, while its interruption ends the message, and after the correction was
/// already handed over: the person's stop wins, with or without an older hold.
#[test]
fn a_user_abort_never_resumes_even_when_it_overlaps_the_rule() {
    on_large_stack(|| async {
        for at in [
            EventKind::MessageUpdate,
            EventKind::MessageEnd,
            EventKind::AgentSettled,
        ] {
            for held in [false, true] {
                let armed = Arc::new(Mutex::new(false));
                let stops = UserStops {
                    at,
                    armed: armed.clone(),
                };
                let mut live = Live::boot(
                    faux(vec![answer("first"), repeating(), answer("unwanted")])
                        .with_native_extension(factory("<user-stops>", stops)),
                )
                .await;
                live.run("answer", InputSource::Interactive).await;
                if held {
                    live.native.agent_session().stop().await;
                }
                *armed.lock().unwrap_or_else(PoisonError::into_inner) = true;
                live.run("go on", InputSource::Extension).await;

                let case = format!("{at:?}, held: {held}");
                assert_eq!(live.calls(), 2, "{case}");
                assert!(live.entries("ttsr-injection").is_empty(), "{case}");
                let stopped = live.assistants().pop().expect("the stopped reply");
                assert_eq!(stopped["stopReason"], "aborted", "{case}");
                // A settled message is already written when the last stop arrives.
                if at != EventKind::AgentSettled {
                    assert!(stopped["abortSource"].is_null(), "{case}: {stopped}");
                }
                live.native.close().await;
            }
        }
    });
}

/// Retry and fallback are both available, so an interruption counted as a provider failure would
/// use one of them.
fn with_retry_and_fallback(faux: FauxSession) -> FauxSession {
    let model = |id: &str| FauxModelDefinition {
        id: id.into(),
        ..Default::default()
    };
    faux.with_faux_models(vec![model("faux-1"), model("faux-2")])
        .with_settings(
            json!({"retry": {"enabled": true, "maxRetries": 2, "baseDelayMs": 0,
            "modelFallback": true, "fallbackChains": {"faux/faux-1": ["faux/faux-2"]}}}),
        )
}

#[test]
fn a_rule_that_fires_again_after_its_correction_stops_without_a_provider_failure() {
    on_large_stack(|| async {
        let mut live = Live::boot(with_retry_and_fallback(faux(vec![
            repeating(),
            repeating(),
            answer("unwanted"),
        ])))
        .await;
        live.run("answer", InputSource::Interactive).await;

        assert_eq!(live.calls(), 2, "one correction, then the loop stops");
        assert_eq!(live.entries("ttsr-injection").len(), 1);
        let stopped = live.entries("ttsr-loop-stopped");
        assert_eq!(stopped.len(), 1);
        assert_eq!(stopped[0]["data"]["rules"], json!([RULE]));
        assert_eq!(live.entries("engine-paused")[0]["data"]["rule"], RULE);

        for interrupted in live.assistants() {
            assert_eq!(interrupted["stopReason"], "aborted");
            assert_eq!(interrupted["abortSource"], "stream_rule");
            assert_eq!(interrupted["model"], "faux-1");
        }
        assert_eq!(live.retries(), 0);
        assert!(
            live.native
                .agent_session()
                .last_provider_failure()
                .is_none()
        );
        live.native.close().await;
    });
}

#[test]
fn an_upstream_error_still_takes_the_provider_retry() {
    on_large_stack(|| async {
        let failed = faux_assistant_message(
            Vec::new(),
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::Error),
                error_message: Some("overloaded".into()),
                ..Default::default()
            },
        );
        let mut live = Live::boot(with_retry_and_fallback(faux(vec![
            failed,
            answer("recovered"),
        ])))
        .await;
        live.run("answer", InputSource::Interactive).await;

        assert_eq!(live.calls(), 2);
        assert_eq!(live.retries(), 1);
        assert!(live.entries("rule-activation").is_empty());
        assert_eq!(
            live.assistants().last().expect("a reply")["stopReason"],
            "stop"
        );
        live.native.close().await;
    });
}

/// One native session run inside the test future overflows the 2 MiB default test-thread stack in
/// unoptimized builds (the shipped binary runs on 16 MiB).
fn on_large_stack<F: std::future::Future<Output = ()> + 'static>(body: fn() -> F) {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(body())
        })
        .expect("spawn test thread")
        .join()
        .expect("test thread panicked");
}
