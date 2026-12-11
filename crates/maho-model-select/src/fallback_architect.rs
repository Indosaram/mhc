//! Keeps strong reasoning reachable after a refusal-driven model fallback
//! (`docs/cleanroom/specs/profile-config-onboarding.md` §5).
//!
//! When a Claude Fable 5 model refuses and the session falls back to another model, the agent is
//! told (hidden) that the `architect` task category still reaches a stronger model, the user sees
//! a notice, and every later user input carries a short reminder until the session returns.

use maho_ai::types::{Message, StopReason};
use maho_ext_api::{
    AgentMessage, CustomMessage, EventKind, EventResult, Extension, ExtensionApi, ExtensionContext,
    ExtensionEvent, FlagType, FlagValue, InputSource, MessageRenderer, ModelSelectSource,
    SendMessageOptions, ToolContent,
};
use serde_json::{Map, Value, json};
use std::sync::{Arc, Mutex};

/// Custom message types (interface facts).
pub const DIRECTIVE_TYPE: &str = "omo-fallback-architect:directive";
pub const NOTICE_TYPE: &str = "omo-fallback-architect:notice";
pub const REMINDER_TYPE: &str = "omo-fallback-architect:reminder";
/// Command-line switch that turns the feature off (interface fact).
pub const DISABLE_FLAG: &str = "omo-senpi-fallback-architect-disabled";
/// Session-log event name.
pub const LOG_EVENT: &str = "fallback_architect";

const ARCHITECT: &str = "architect";
const FAMILY_PREFIX: &str = "claude-fable-5";

/// Whether the `architect` category can run, and on which model when that is known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArchitectStatus {
    Unavailable,
    Available { model: Option<String> },
}

/// Answers whether the `architect` category is usable for the session behind `ctx`.
pub type ArchitectProbe = Arc<dyn Fn(&ExtensionContext) -> ArchitectStatus + Send + Sync>;
/// Writes one content-free record to the session log.
pub type ArchitectLog = Arc<dyn Fn(&str, &Map<String, Value>) + Send + Sync>;

/// True for a model id (with or without a `provider/` prefix) of the Claude Fable 5 family.
pub fn in_fable_family(model: &str) -> bool {
    model
        .rsplit('/')
        .next()
        .is_some_and(|id| id.starts_with(FAMILY_PREFIX))
}

fn is_usage_policy_block(text: &str) -> bool {
    let text = text.to_lowercase();
    text.contains("this request triggered restrictions on")
        && text.contains("blocked under anthropic")
        && text.contains("usage policy")
}

/// True for an assistant message that ended because the model declined: stop reason `error` or
/// `toolUse` together with refusal/sensitive stop details or the provider's usage-policy text.
pub fn is_refusal_like(message: &AgentMessage) -> bool {
    let AgentMessage::Llm(Message::Assistant(assistant)) = message else {
        return false;
    };
    matches!(
        assistant.stop_reason,
        StopReason::Error | StopReason::ToolUse
    ) && (assistant.stop_details.is_some()
        || assistant
            .error_message
            .as_deref()
            .is_some_and(is_usage_policy_block))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Switch {
    from: String,
    to: String,
}

/// One thing the extension does in response to an event.
#[derive(Clone, Debug)]
pub enum Effect {
    Send(CustomMessage, SendMessageOptions),
    Log(Map<String, Value>),
}

/// The per-session state machine; the extension feeds it events and performs its effects.
#[derive(Debug, Default)]
pub struct ArchitectState {
    refusal_pending: bool,
    active: Option<Switch>,
}

impl ArchitectState {
    pub fn on_message_end(&mut self, message: &AgentMessage) {
        if let AgentMessage::Llm(Message::Assistant(_)) = message {
            self.refusal_pending = is_refusal_like(message);
        }
    }

    /// `previous` and `next` are `provider/id`; `architect` is asked only when a refusal-driven
    /// fallback actually happened.
    pub fn on_model_select(
        &mut self,
        source: ModelSelectSource,
        previous: Option<&str>,
        next: &str,
        architect: impl FnOnce() -> ArchitectStatus,
    ) -> Vec<Effect> {
        if in_fable_family(next) || source == ModelSelectSource::FallbackRevert {
            self.active = None;
            self.refusal_pending = false;
            return Vec::new();
        }
        let Some(from) = previous.filter(|model| in_fable_family(model)) else {
            return Vec::new();
        };
        if source != ModelSelectSource::Fallback || !self.refusal_pending {
            return Vec::new();
        }
        self.refusal_pending = false;
        let ArchitectStatus::Available { model } = architect() else {
            return vec![Effect::Log(log_record(&[
                ("action", "skipped"),
                ("reason", "category_inactive"),
            ]))];
        };
        let same_family = model.as_deref().map(in_fable_family);
        let switch = Switch {
            from: from.to_owned(),
            to: next.to_owned(),
        };
        let effects = vec![
            Effect::Send(
                CustomMessage {
                    custom_type: DIRECTIVE_TYPE.to_owned(),
                    content: vec![ToolContent::text(directive_text(&switch, same_family))],
                    display: false,
                    details: Some(json!({
                        "from": switch.from,
                        "to": switch.to,
                        "category": ARCHITECT,
                        "architectModel": model,
                        "sameFamily": same_family,
                    })),
                },
                SendMessageOptions::default(),
            ),
            Effect::Send(
                CustomMessage {
                    custom_type: NOTICE_TYPE.to_owned(),
                    content: vec![ToolContent::text(notice_text(
                        Some(&switch.from),
                        Some(&switch.to),
                    ))],
                    display: true,
                    details: Some(json!({ "from": switch.from, "to": switch.to })),
                },
                SendMessageOptions::default(),
            ),
            Effect::Log(log_record(&[("action", "injected")])),
        ];
        self.active = Some(switch);
        effects
    }

    pub fn on_input(&mut self, source: InputSource) -> Option<Effect> {
        if source == InputSource::Extension {
            return None;
        }
        let switch = self.active.as_ref()?;
        Some(Effect::Send(
            CustomMessage {
                custom_type: REMINDER_TYPE.to_owned(),
                content: vec![ToolContent::text(reminder_text(switch))],
                display: false,
                details: Some(json!({ "from": switch.from, "to": switch.to })),
            },
            SendMessageOptions::default(),
        ))
    }
}

fn log_record(pairs: &[(&str, &str)]) -> Map<String, Value> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), Value::String((*value).to_owned())))
        .collect()
}

fn directive_text(switch: &Switch, same_family: Option<bool>) -> String {
    let family = match same_family {
        Some(true) => format!(
            "The architect model is in the same model family as {}, so it can decline too.",
            switch.from
        ),
        Some(false) => format!(
            "The architect model is not in the same model family as {}, but it can still decline.",
            switch.from
        ),
        None => format!(
            "The architect model may be in the same model family as {}, and it can decline too.",
            switch.from
        ),
    };
    format!(
        "[Model fallback] {from} declined the last request, so this session now runs on {to}.\n\
         For a hard sub-problem, call the task tool with category \"{ARCHITECT}\" to reach a \
         stronger reasoning model. It does not see this conversation: put every fact, file excerpt \
         and constraint it needs into the request. {family} Requests that look sensitive may be \
         refused, so state the legitimate purpose of each one. Decide yourself how to break the \
         work up and when to send it.",
        from = switch.from,
        to = switch.to,
    )
}

fn reminder_text(switch: &Switch) -> String {
    format!(
        "[Model fallback] Still running on {to} since {from} declined; the task category \
         \"{ARCHITECT}\" remains available for hard reasoning.",
        from = switch.from,
        to = switch.to,
    )
}

/// The notice line; generic when either model is unknown.
pub fn notice_text(from: Option<&str>, to: Option<&str>) -> String {
    match (from, to) {
        (Some(from), Some(to)) => format!(
            "Fallback engaged: {from} declined, now using {to}. Top-tier reasoning stays available through the \"{ARCHITECT}\" task category."
        ),
        _ => format!(
            "Fallback engaged after a declined request. Top-tier reasoning stays available through the \"{ARCHITECT}\" task category."
        ),
    }
}

fn notice_renderer() -> MessageRenderer {
    Arc::new(|message, _options, _theme| {
        let details = message.details.as_ref();
        let field = |key: &str| {
            details
                .and_then(|details| details.get(key))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        let text = notice_text(field("from").as_deref(), field("to").as_deref());
        let component: Box<dyn maho_ext_api::Component> =
            Box::new(maho_tui::components::text::Text::with_padding(text, 1, 0));
        Some(component)
    })
}

/// The extension. Without a probe the `architect` category counts as unavailable.
#[derive(Clone, Default)]
pub struct FallbackArchitectExtension {
    pub architect: Option<ArchitectProbe>,
    pub log: Option<ArchitectLog>,
}

impl FallbackArchitectExtension {
    fn perform(&self, sender: &ExtensionApi, effects: Vec<Effect>) {
        for effect in effects {
            match effect {
                Effect::Send(message, options) => {
                    if let Err(error) = sender.send_message(message, options) {
                        // The failure goes to the session log, not to stderr (print and json
                        // modes stay clean); only a host without a log falls back to stderr.
                        match &self.log {
                            Some(log) => log(LOG_EVENT, &log_record(&[("action", "send_failed")])),
                            None => {
                                maho_ext_api::diagnostic(&format!("fallback-architect: {error}"));
                            }
                        }
                    }
                }
                Effect::Log(record) => {
                    if let Some(log) = &self.log {
                        log(LOG_EVENT, &record);
                    }
                }
            }
        }
    }
}

fn model_ref(model: &maho_ext_api::Model) -> String {
    format!("{}/{}", model.provider, model.id)
}

impl Extension for FallbackArchitectExtension {
    fn register(&self, api: &mut ExtensionApi) {
        // A legacy OmO switch name: accepted on the command line, never advertised.
        api.register_flag_hidden(
            DISABLE_FLAG,
            FlagType::Boolean {
                default: Some(false),
            },
            Some(
                "Do not point the agent at the architect category after a refusal fallback.".into(),
            ),
        );
        api.register_message_renderer(NOTICE_TYPE, notice_renderer());
        let sender = Arc::new(ExtensionApi::new(
            api.registered.clone(),
            api.profile.clone(),
            api.events.clone(),
            api.runtime.clone(),
        ));
        let state = Arc::new(Mutex::new(ArchitectState::default()));
        let this = Arc::new(self.clone());
        for kind in [
            EventKind::MessageEnd,
            EventKind::ModelSelect,
            EventKind::Input,
        ] {
            let sender = Arc::clone(&sender);
            let state = Arc::clone(&state);
            let this = Arc::clone(&this);
            api.on(
                kind,
                Arc::new(move |event, ctx| {
                    let sender = Arc::clone(&sender);
                    let state = Arc::clone(&state);
                    let this = Arc::clone(&this);
                    Box::pin(async move {
                        let disabled =
                            sender.runtime.get_flag(DISABLE_FLAG) == Some(FlagValue::Boolean(true));
                        let mut state = state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let effects = match event {
                            ExtensionEvent::MessageEnd { message } => {
                                state.on_message_end(message);
                                Vec::new()
                            }
                            ExtensionEvent::ModelSelect(select) if !disabled => {
                                let previous = select.previous_model.as_ref().map(model_ref);
                                state.on_model_select(
                                    select.source,
                                    previous.as_deref(),
                                    &model_ref(&select.model),
                                    || match &this.architect {
                                        Some(probe) => probe(ctx),
                                        None => ArchitectStatus::Unavailable,
                                    },
                                )
                            }
                            ExtensionEvent::Input(input) if !disabled => {
                                state.on_input(input.source).into_iter().collect()
                            }
                            _ => Vec::new(),
                        };
                        drop(state);
                        this.perform(&sender, effects);
                        Ok(EventResult::None)
                    })
                }),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_ai::types::AssistantMessage;

    fn assistant(stop_reason: &str, extra: Value) -> AgentMessage {
        let mut message = json!({
            "role": "assistant",
            "api": "anthropic-messages",
            "provider": "anthropic",
            "model": "claude-fable-5-2",
            "timestamp": 0,
            "stopReason": stop_reason,
            "usage": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0,
                      "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}},
            "content": [],
        });
        for (key, value) in extra.as_object().expect("extra fields") {
            message[key] = value.clone();
        }
        let message: AssistantMessage = serde_json::from_value(message).expect("assistant");
        AgentMessage::Llm(Message::Assistant(Arc::new(message)))
    }

    const POLICY: &str = "This request triggered restrictions on violative cyber content and was blocked under Anthropic's Usage Policy.";

    fn refused() -> AgentMessage {
        assistant("error", json!({"stopDetails": {"type": "refusal"}}))
    }

    fn available() -> ArchitectStatus {
        ArchitectStatus::Available {
            model: Some("anthropic/claude-fable-5-5".into()),
        }
    }

    fn sends(effects: &[Effect]) -> Vec<&CustomMessage> {
        effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::Send(message, _) => Some(message),
                Effect::Log(_) => None,
            })
            .collect()
    }

    fn fallback(state: &mut ArchitectState, status: ArchitectStatus) -> Vec<Effect> {
        state.on_model_select(
            ModelSelectSource::Fallback,
            Some("anthropic/claude-fable-5-2"),
            "anthropic/claude-opus-5-5",
            || status,
        )
    }

    #[test]
    fn a_failed_send_is_recorded_in_the_session_log() {
        use maho_ext_api::{EventBus, ExtensionRuntime, ExtensionSessionProfile, LoadedExtension};
        type LogRecords = Vec<(String, Map<String, Value>)>;
        // given an extension with a log and a session that cannot take messages
        let records: Arc<Mutex<LogRecords>> = Arc::default();
        let sink = Arc::clone(&records);
        let extension = FallbackArchitectExtension {
            architect: None,
            log: Some(Arc::new(move |event: &str, record: &Map<String, Value>| {
                sink.lock()
                    .expect("records")
                    .push((event.to_owned(), record.clone()));
            })),
        };
        let api = ExtensionApi::new(
            LoadedExtension::new(
                "<builtin:fallback-architect>",
                std::env::temp_dir(),
                maho_ext_api::SourceInfo::default(),
            ),
            ExtensionSessionProfile::default(),
            EventBus::default(),
            ExtensionRuntime::default(),
        );
        let message = CustomMessage {
            custom_type: DIRECTIVE_TYPE.to_owned(),
            content: vec![ToolContent::text("directive")],
            display: false,
            details: None,
        };
        // when the directive cannot be sent
        extension.perform(
            &api,
            vec![Effect::Send(message, SendMessageOptions::default())],
        );
        // then one content-free failure record reaches the log
        let records = records.lock().expect("records");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].0, LOG_EVENT);
        assert_eq!(records[0].1.get("action"), Some(&json!("send_failed")));
    }

    #[test]
    fn refusal_predicate_matches_declines_only() {
        assert!(is_refusal_like(&refused()));
        assert!(is_refusal_like(&assistant(
            "error",
            json!({"stopDetails": {"type": "sensitive"}})
        )));
        assert!(is_refusal_like(&assistant(
            "error",
            json!({"errorMessage": POLICY})
        )));
        assert!(is_refusal_like(&assistant(
            "toolUse",
            json!({"errorMessage": POLICY.to_uppercase()})
        )));
        assert!(!is_refusal_like(&assistant(
            "error",
            json!({"errorMessage": "request timed out after 600s"})
        )));
        assert!(!is_refusal_like(&assistant("stop", json!({}))));
        assert!(!is_refusal_like(&assistant(
            "aborted",
            json!({"stopDetails": {"type": "refusal"}})
        )));
        let user: Message =
            serde_json::from_value(json!({"role": "user", "content": "hi", "timestamp": 0}))
                .expect("user message");
        assert!(!is_refusal_like(&AgentMessage::Llm(user)));
    }

    #[test]
    fn given_refusal_and_fallback_when_architect_available_then_directive_and_notice() {
        let mut state = ArchitectState::default();
        state.on_message_end(&refused());
        let effects = fallback(&mut state, available());
        let messages = sends(&effects);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].custom_type, DIRECTIVE_TYPE);
        assert!(!messages[0].display);
        assert_eq!(messages[1].custom_type, NOTICE_TYPE);
        assert!(messages[1].display);
        assert_eq!(
            messages[1].details,
            Some(json!({"from": "anthropic/claude-fable-5-2", "to": "anthropic/claude-opus-5-5"}))
        );
    }

    #[test]
    fn given_architect_unavailable_when_fallback_then_nothing_and_refusal_cleared() {
        let mut state = ArchitectState::default();
        state.on_message_end(&refused());
        let effects = fallback(&mut state, ArchitectStatus::Unavailable);
        assert!(sends(&effects).is_empty());
        assert!(
            matches!(&effects[..], [Effect::Log(record)] if record["reason"] == "category_inactive")
        );
        assert!(fallback(&mut state, available()).is_empty());
    }

    #[test]
    fn given_other_selects_when_refusal_or_family_missing_then_nothing() {
        let mut state = ArchitectState::default();
        state.on_message_end(&refused());
        let set = state.on_model_select(
            ModelSelectSource::Set,
            Some("anthropic/claude-fable-5-2"),
            "anthropic/claude-opus-5-5",
            available,
        );
        assert!(set.is_empty());

        let mut state = ArchitectState::default();
        state.on_message_end(&refused());
        let outside = state.on_model_select(
            ModelSelectSource::Fallback,
            Some("anthropic/claude-opus-5-5"),
            "openai/gpt-6-luna",
            available,
        );
        assert!(outside.is_empty());

        let mut state = ArchitectState::default();
        assert!(fallback(&mut state, available()).is_empty());
    }

    #[test]
    fn given_injection_when_inputs_arrive_then_reminders_follow_until_revert() {
        let mut state = ArchitectState::default();
        state.on_message_end(&refused());
        fallback(&mut state, available());
        let reminder = state.on_input(InputSource::Interactive).expect("reminder");
        let Effect::Send(message, _) = reminder else {
            panic!("expected a message");
        };
        assert_eq!(message.custom_type, REMINDER_TYPE);
        assert!(!message.display);
        assert!(state.on_input(InputSource::Extension).is_none());
        state.on_model_select(
            ModelSelectSource::FallbackRevert,
            Some("anthropic/claude-opus-5-5"),
            "anthropic/claude-fable-5-2",
            available,
        );
        assert!(state.on_input(InputSource::Interactive).is_none());
    }

    #[test]
    fn given_directive_when_built_then_names_models_category_and_family() {
        let mut state = ArchitectState::default();
        state.on_message_end(&refused());
        let effects = fallback(&mut state, available());
        let directive = sends(&effects)[0];
        let text = match &directive.content[0] {
            ToolContent::Text { text, .. } => text.clone(),
            other => panic!("expected text, got {other:?}"),
        };
        assert!(text.contains("anthropic/claude-fable-5-2"), "{text}");
        assert!(text.contains("anthropic/claude-opus-5-5"), "{text}");
        assert!(text.contains(ARCHITECT), "{text}");
        let details = directive.details.as_ref().expect("details");
        assert_eq!(details["sameFamily"], json!(true));
        assert_eq!(details["category"], json!(ARCHITECT));
    }

    #[test]
    fn family_prefix_covers_current_fable_ids() {
        for id in [
            "claude-fable-5",
            "anthropic/claude-fable-5-1",
            "claude-fable-5-5",
        ] {
            assert!(in_fable_family(id), "{id}");
        }
        assert!(!in_fable_family("anthropic/claude-opus-5-5"));
    }

    #[test]
    fn notice_falls_back_to_a_generic_line() {
        assert!(notice_text(None, None).contains(ARCHITECT));
        assert!(notice_text(Some("a/b"), Some("c/d")).contains("a/b"));
    }
}
