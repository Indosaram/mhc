//! `omo_browser_bridge`: the eval-only tool the shipped browser skill's guard calls to publish its
//! engine state to the hosting app and to learn whether the user asked browser use to stop.
//!
//! Clean-room (method C) implementation of `docs/cleanroom/specs/tool-integrations.md` section 5.
//! Interface names (`omo_browser_bridge`, `omo.browser.state`, `omo.browser.stop`) are kept
//! verbatim because the skill and desktop apps use them.
use maho_ext_api::{
    EventBus, EventKind, EventResult, ExtensionApi, ExtensionEvent, InputSource, ToolCall,
    ToolContent, ToolDefinition, ToolError, ToolExecutionMode, ToolExposure, ToolResult,
};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub const TOOL_NAME: &str = "omo_browser_bridge";
pub const STATE_EVENT: &str = "omo.browser.state";
pub const STOP_RPC: &str = "omo.browser.stop";
const RPC_EVENT_CHANNEL: &str = "senpi:extension-rpc-event";

const DESCRIPTION: &str = "Browser skill bridge (eval cells only). op \"state\" publishes `data` ({engine, status, ...}) to the hosting app; op \"status\" reports whether the user stopped browser use; op \"stopped\" records that browsing stopped.";

/// Whether the user asked browser use to stop, for one session.
#[derive(Clone, Default)]
pub struct BridgeState {
    stopped: Arc<AtomicBool>,
}

impl BridgeState {
    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
    }

    /// Input the user typed (not extension-injected) lets browser use continue.
    pub fn on_input(&self, source: InputSource) {
        if source != InputSource::Extension {
            self.stopped.store(false, Ordering::SeqCst);
        }
    }

    /// Runs one tool call; `publish` receives the `omo.browser.state` data.
    pub fn handle(&self, params: &Value, publish: &dyn Fn(&Value)) -> Value {
        match params.get("op").and_then(Value::as_str) {
            Some("state") => {
                let data = params.get("data");
                let valid = data.is_some_and(|data| {
                    data.get("engine").is_some_and(Value::is_string)
                        && data.get("status").is_some_and(Value::is_string)
                });
                match data {
                    Some(data) if valid => {
                        publish(data);
                        json!({"ok": true, "stopped": self.stopped()})
                    }
                    _ => json!({"ok": false, "stopped": self.stopped(), "reason": "invalid_state"}),
                }
            }
            Some("stopped") => {
                self.stop();
                json!({"ok": true, "stopped": true})
            }
            _ => json!({"ok": true, "stopped": self.stopped()}),
        }
    }
}

fn reply(value: Value) -> ToolResult {
    ToolResult {
        content: vec![ToolContent::text(value.to_string())],
        details: Some(value),
        structured_content: None,
        is_error: None,
    }
}

fn publish_state(events: &EventBus, data: &Value) {
    let event = json!({"name": STATE_EVENT, "data": data});
    if let Err(error) = events.try_emit(RPC_EVENT_CHANNEL, &event) {
        maho_ext_api::diagnostic(&format!("{TOOL_NAME}: {}", error.message));
    }
}

/// The bridge tool over `state`, publishing on `events`.
pub fn tool_definition(state: &BridgeState, events: &EventBus) -> ToolDefinition {
    let state = state.clone();
    let events = events.clone();
    let mut definition = ToolDefinition::new(
        TOOL_NAME,
        DESCRIPTION,
        json!({
            "type": "object",
            "properties": {
                "op": {"type": "string", "enum": ["state", "status", "stopped"]},
                "data": {"type": "object"}
            },
            "required": ["op"]
        }),
        Arc::new(move |call: ToolCall<'_>| {
            let value = state.handle(&call.params, &|data| publish_state(&events, data));
            Box::pin(async move { Ok::<ToolResult, ToolError>(reply(value)) })
        }),
    );
    definition.exposure = Some(ToolExposure::Eval);
    definition.execution_mode = Some(ToolExecutionMode::Parallel);
    definition.permission_parser = Some(Arc::new(|_params: &Value, _cwd: &Path| Vec::new()));
    definition
}

/// Registers the tool, the `omo.browser.stop` RPC and the input hook.
pub fn register(api: &mut ExtensionApi) {
    let state = BridgeState::default();
    if let Err(error) = api.try_register_tool(tool_definition(&state, &api.events)) {
        maho_ext_api::diagnostic(&format!("{TOOL_NAME}: {}", error.message));
    }
    let rpc_state = state.clone();
    if let Err(error) = api.rpc_handle(
        STOP_RPC,
        Arc::new(move |_params| {
            rpc_state.stop();
            Box::pin(async { Ok(json!({"stopped": true})) })
        }),
    ) {
        maho_ext_api::diagnostic(&format!("{STOP_RPC}: {}", error.message));
    }
    api.on(
        EventKind::Input,
        Arc::new(move |event, _ctx| {
            if let ExtensionEvent::Input(input) = event {
                state.on_input(input.source);
            }
            Box::pin(async { Ok(EventResult::None) })
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_ext_api::{ExtensionRuntime, ExtensionSessionProfile, LoadedExtension, SourceInfo};
    use std::path::PathBuf;
    use std::sync::Mutex;

    fn published() -> (Arc<Mutex<Vec<Value>>>, impl Fn(&Value)) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        (events, move |data: &Value| {
            sink.lock().expect("events").push(data.clone());
        })
    }

    #[test]
    fn a_valid_state_is_published_unchanged() {
        // Given a fresh session
        let state = BridgeState::default();
        let (events, publish) = published();
        // When the guard reports its state
        let data = json!({"engine": "builtin", "status": "acting"});
        let reply = state.handle(&json!({"op": "state", "data": data}), &publish);
        // Then exactly that data is published and the reply is ok and not stopped
        assert_eq!(*events.lock().expect("events"), [data]);
        assert_eq!(reply, json!({"ok": true, "stopped": false}));
    }

    #[test]
    fn an_invalid_state_is_refused_without_an_event() {
        let state = BridgeState::default();
        let (events, publish) = published();
        let reply = state.handle(&json!({"op": "state", "data": {"engine": 1}}), &publish);
        assert_eq!(reply["reason"], json!("invalid_state"));
        assert_eq!(reply["ok"], json!(false));
        assert!(events.lock().expect("events").is_empty());
    }

    #[test]
    fn user_input_clears_a_stop_but_extension_input_does_not() {
        // Given the app stopped browser use
        let state = BridgeState::default();
        let (_events, publish) = published();
        state.stop();
        assert_eq!(
            state.handle(&json!({"op": "status"}), &publish),
            json!({"ok": true, "stopped": true})
        );
        // When an extension injects input
        state.on_input(InputSource::Extension);
        // Then the stop remains
        assert!(state.stopped());
        // When the user types
        state.on_input(InputSource::Interactive);
        // Then browser use may continue
        assert_eq!(
            state.handle(&json!({"op": "status"}), &publish),
            json!({"ok": true, "stopped": false})
        );
        assert_eq!(
            state.handle(&json!({"op": "stopped"}), &publish),
            json!({"ok": true, "stopped": true})
        );
    }

    #[tokio::test]
    async fn registration_exposes_an_eval_tool_and_the_stop_rpc() {
        // Given the bridge registered on an extension API with a bus listener
        let events = EventBus::default();
        let (sender, received) = std::sync::mpsc::channel();
        let _subscription = events.on(
            RPC_EVENT_CHANNEL,
            Arc::new(move |data| {
                let _ = sender.send(data.clone());
            }),
        );
        let mut api = ExtensionApi::new(
            LoadedExtension::new("<bridge-test>", PathBuf::new(), SourceInfo::default()),
            ExtensionSessionProfile::default(),
            events,
            ExtensionRuntime::default(),
        );
        register(&mut api);
        let tool = api
            .registered
            .tools
            .iter()
            .find(|tool| tool.definition.name == TOOL_NAME)
            .map(|tool| tool.definition.clone())
            .expect("bridge tool");
        // Then it is eval-only and never asks for permission
        assert_eq!(tool.exposure, Some(ToolExposure::Eval));
        let parser = tool.permission_parser.clone().expect("parser");
        assert!(parser(&json!({"op": "state"}), Path::new("/")).is_empty());
        // When the app calls omo.browser.stop
        let stop = api
            .registered
            .rpc_handlers
            .get(STOP_RPC)
            .cloned()
            .expect("rpc");
        assert_eq!(stop(json!({})).await.ok(), Some(json!({"stopped": true})));
        // Then status reports the stop
        let signal = maho_ai::utils::abort::AbortController::new().signal();
        let call = |params: Value| ToolCall {
            id: "call",
            params,
            signal: signal.clone(),
            on_update: None,
            context: None,
        };
        let status = (tool.execute)(call(json!({"op": "status"})))
            .await
            .expect("status");
        assert_eq!(status.details, Some(json!({"ok": true, "stopped": true})));
        // When the guard reports state through the tool
        let data = json!({"engine": "builtin", "status": "acting"});
        (tool.execute)(call(json!({"op": "state", "data": data})))
            .await
            .expect("state");
        // Then the app receives one omo.browser.state event with that data
        assert_eq!(
            received
                .recv_timeout(std::time::Duration::from_secs(5))
                .ok(),
            Some(json!({"name": STATE_EVENT, "data": data}))
        );
    }
}
