//! Thread-free, socket-free Ferryx agent-state publisher for WASM & Cloud RPC sessions.

use crate::State;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

pub type StateSink = Arc<dyn Fn(Value) + Send + Sync>;

#[derive(Clone)]
pub struct CloudStatePublisher {
    session_id: String,
    sink: StateSink,
    state: Arc<Mutex<State>>,
}

impl CloudStatePublisher {
    pub fn new(session_id: impl Into<String>, sink: StateSink) -> Self {
        Self {
            session_id: session_id.into(),
            sink,
            state: Arc::new(Mutex::new(State {
                root_session: true,
                ..Default::default()
            })),
        }
    }

    pub fn session_started(&self, provider_session_id: Option<&str>) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.root_session = true;
        self.emit(&mut guard, true, provider_session_id);
    }

    pub fn turn_started(&self, provider_session_id: Option<&str>) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.agent_active = true;
        self.emit(&mut guard, false, provider_session_id);
    }

    pub fn turn_settled(&self, provider_session_id: Option<&str>) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.agent_active = false;
        self.emit(&mut guard, false, provider_session_id);
    }

    pub fn question_asked(&self, request_id: &str, question: &str) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let event = json!({
            "request": {
                "requestId": request_id,
                "waitForAnswer": true,
                "questions": [{ "question": question }]
            }
        });
        if guard.asked(&event) {
            self.emit(&mut guard, false, None);
        }
    }

    pub fn question_resolved(&self, request_id: &str) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let event = json!({
            "active": false,
            "id": request_id,
        });
        if guard.blocked(&event) {
            self.emit(&mut guard, false, None);
        }
    }

    fn emit(&self, state: &mut State, force: bool, provider_session_id: Option<&str>) {
        let Some(next) = state.publish(force, provider_session_id) else {
            return;
        };
        let mut payload = json!({
            "type": "agentState",
            "sessionId": self.session_id,
            "state": next.as_str(),
            "agent": "maho",
        });
        if let Some(id) = provider_session_id {
            payload["providerSession"] = json!({
                "key": "session_id",
                "id": id,
                "launcher": "mhc",
            });
        }
        if let Some(detail) = state.blocked_detail() {
            payload["detail"] = json!(detail);
        }
        (self.sink)(payload);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publishes_idle_working_blocked_working_idle_transitions() {
        let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink_seen = seen.clone();
        let publisher = CloudStatePublisher::new(
            "sess-1",
            Arc::new(move |val| {
                sink_seen.lock().expect("lock").push(val);
            }),
        );

        publisher.session_started(Some("durable-1"));
        publisher.turn_started(Some("durable-1"));
        publisher.question_asked("q-1", "Approve deploy?");
        publisher.question_resolved("q-1");
        publisher.turn_settled(Some("durable-1"));

        let states: Vec<String> = seen
            .lock()
            .expect("lock")
            .iter()
            .filter_map(|v| v["state"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(
            states,
            vec!["idle", "working", "blocked", "working", "idle"]
        );
        let blocked_detail = seen.lock().expect("lock")[2]["detail"]
            .as_str()
            .map(str::to_owned);
        assert_eq!(blocked_detail.as_deref(), Some("Approve deploy?"));
        let payloads = seen.lock().expect("lock");
        assert!(payloads.iter().all(|payload| payload["agent"] == "maho"));
        assert_eq!(payloads[0]["providerSession"]["launcher"], "mhc");
    }
}
