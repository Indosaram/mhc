pub use maho_rpc_proto::rpc_types::*;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    #[test]
    fn prompt_roundtrip_preserves_correlation_and_routing() {
        let value = json!({"id":"r1","sessionId":"route","type":"prompt","message":"hi","streamingBehavior":"followUp","sessionTitlePrompt":false});
        let command: RpcCommand = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(command).unwrap(), value);
    }
    #[test]
    fn open_preserves_mixed_case_wire_names() {
        let value = json!({"id":"r1","type":"open_session","retain_on_disconnect":true,"auto_title":false,"durableSessionId":"durable","kind":"worker","context":{"label":"test"}});
        let command: RpcCommand = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(command).unwrap(), value);
    }
    /// senpi rpc-session-command-types.ts: the queued-input, effect-status and pending-input commands keep their
    /// camelCase wire fields through a parse and back.
    #[test]
    fn queued_input_and_effect_reads_roundtrip_their_wire_shapes() {
        for value in [
            json!({"id":"d","sessionId":"s","type":"dequeue_message","queuedId":"q_1","expectedRevision":2,"effectId":"e1"}),
            json!({"type":"dequeue_message","queuedId":"q_1"}),
            json!({"id":"e","type":"edit_queued_message","queuedId":"q_2","text":"fixed","expectedRevision":1,"effectId":"e2"}),
            json!({"type":"get_effect_status","effectId":"e1","sessionPath":"/s.jsonl"}),
            json!({"type":"get_effect_status","effectId":"e1"}),
            json!({"type":"get_pending_inputs","knownClientMessageIds":["c-1","c-2"]}),
            json!({"type":"get_pending_inputs"}),
        ] {
            let command: RpcCommand = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(serde_json::to_value(command).unwrap(), value);
        }
        let command: RpcCommand = serde_json::from_value(
            json!({"type":"edit_queued_message","queuedId":"q_2","text":"t","expectedRevision":3}),
        )
        .unwrap();
        assert_eq!(
            command.body,
            RpcCommandBody::EditQueuedMessage {
                queued_id: "q_2".into(),
                text: "t".into(),
                expected_revision: Some(3),
                effect_id: None,
            }
        );
    }
    #[test]
    fn queue_mode_uses_hyphenated_wire_value() {
        let command: RpcCommand =
            serde_json::from_value(json!({"type":"set_steering_mode","mode":"one-at-a-time"}))
                .unwrap();
        assert!(matches!(
            command.body,
            RpcCommandBody::SetSteeringMode {
                mode: QueueMode::OneAtATime
            }
        ));
    }
    #[test]
    fn close_uses_envelope_routing_handle() {
        let command: RpcCommand =
            serde_json::from_value(json!({"type":"close_session","sessionId":"route"})).unwrap();
        assert_eq!(command.session_id.as_deref(), Some("route"));
        assert!(matches!(command.body, RpcCommandBody::CloseSession));
    }
    #[test]
    fn list_workers_remains_snake_case() {
        let value = json!({"type":"list_sessions","include_workers":true});
        let command: RpcCommand = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(command).unwrap(), value);
    }
    #[test]
    fn response_success_is_boolean_and_absent_data_is_omitted() {
        let response = RpcResponse {
            id: Some("r1".into()),
            record_type: ResponseRecordType::Response,
            command: "abort".into(),
            session_id: None,
            result: RpcResponseResult::Success { data: None },
        };
        assert_eq!(
            serde_json::to_value(response).unwrap(),
            json!({"id":"r1","type":"response","command":"abort","success":true})
        );
    }
    #[test]
    fn response_failure_preserves_error_code_and_data() {
        let response = RpcResponse {
            id: None,
            record_type: ResponseRecordType::Response,
            command: "prompt".into(),
            session_id: Some("route".into()),
            result: RpcResponseResult::Error {
                error: "streaming".into(),
                error_code: Some("streaming".into()),
                error_data: Some(json!({"retry":false})),
            },
        };
        assert_eq!(
            serde_json::to_value(response).unwrap(),
            json!({"type":"response","command":"prompt","sessionId":"route","success":false,"error":"streaming","errorCode":"streaming","errorData":{"retry":false}})
        );
    }
    #[test]
    fn question_response_and_progress_are_inbound_records() {
        for value in [
            json!({"type":"extension_ui_response","id":"q","answers":{"one":{"selected":["yes"],"text":"extra"}},"comment":"ok"}),
            json!({"type":"extension_ui_progress","id":"q","sessionId":"route","comment":"draft"}),
        ] {
            let record: RpcInboundRecord = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(serde_json::to_value(record).unwrap(), value);
        }
    }
    #[test]
    fn widget_wire_names_preserve_mixed_conventions() {
        let value = json!({"type":"extension_ui_request","id":"w","method":"setWidget","widgetKey":"status","widgetLines":["ready"],"widgetPlacement":"belowEditor"});
        let request: RpcExtensionUiRequest = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(request).unwrap(), value);
    }
    #[test]
    fn widget_actions_roundtrip_and_are_omitted_when_absent() {
        let value = json!({"type":"extension_ui_request","id":"w","method":"setWidget","widgetKey":"k","widgetActions":[{"label":"Go","command":"/go"}]});
        let request: RpcExtensionUiRequest = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(request).unwrap(), value);
    }
    #[test]
    fn resume_and_user_activity_commands_roundtrip_and_only_draft_is_accepted() {
        for value in [
            json!({"id":"r","type":"resume_session"}),
            json!({"type":"record_user_activity","kind":"draft"}),
        ] {
            let command: RpcCommand = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(serde_json::to_value(command).unwrap(), value);
        }
        assert!(
            serde_json::from_value::<RpcCommand>(
                json!({"type":"record_user_activity","kind":"typing"})
            )
            .is_err()
        );
    }
    #[test]
    fn open_session_carries_unattended_flag() {
        let value = json!({"type":"open_session","attended":false});
        let command: RpcCommand = serde_json::from_value(value.clone()).unwrap();
        assert!(matches!(
            command.body,
            RpcCommandBody::OpenSession {
                attended: Some(Value::Bool(false)),
                ..
            }
        ));
        assert_eq!(serde_json::to_value(command).unwrap(), value);
    }
    #[test]
    fn open_session_deserializes_expected_host_instance() {
        let value = json!({"type":"open_session","expectedHostInstance":"host-xyz"});
        let command: RpcCommand = serde_json::from_value(value.clone()).unwrap();
        assert!(matches!(
            &command.body,
            RpcCommandBody::OpenSession {
                expected_host_instance: Some(Value::String(s)),
                ..
            } if s == "host-xyz"
        ));
        assert_eq!(serde_json::to_value(command).unwrap(), value);
    }
    #[test]
    fn open_session_preserves_malformed_kind_and_context_for_router_validation() {
        let value = json!({
            "type": "open_session",
            "kind": 123,
            "context": "not-a-map",
            "auto_title": "yes"
        });
        let command: RpcCommand = serde_json::from_value(value.clone()).unwrap();
        assert!(matches!(
            &command.body,
            RpcCommandBody::OpenSession {
                kind: Some(Value::Number(_)),
                context: Some(Value::String(_)),
                auto_title: Some(Value::String(_)),
                ..
            }
        ));
        assert_eq!(serde_json::to_value(command).unwrap(), value);
    }
    #[test]
    fn open_session_keeps_explicit_null_distinct_from_absent_fields() {
        let value = json!({
            "type": "open_session",
            "expectedHostInstance": null,
            "kind": null,
            "context": null,
            "auto_title": null,
            "attended": null
        });
        let command: RpcCommand = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(command).unwrap(), value);
    }
    #[test]
    fn subscription_limits_serialize_plan_and_error_only_when_present() {
        let event = |plan: Option<&str>, error: Option<&str>| {
            RpcHostLifecycleEvent::SubscriptionLimits(RpcSubscriptionLimitsEvent {
                provider: "p".into(),
                account: "a".into(),
                windows: vec![],
                reported_at: "t".into(),
                plan: plan.map(str::to_owned),
                error: error.map(str::to_owned),
            })
        };
        assert_eq!(
            serde_json::to_value(event(None, None)).unwrap(),
            json!({"type":"subscription_limits","provider":"p","account":"a","windows":[],"reportedAt":"t"})
        );
        assert_eq!(
            serde_json::to_value(event(Some("pro"), Some("down"))).unwrap()["plan"],
            "pro"
        );
    }
    #[test]
    fn cleared_widget_omits_undefined_lines() {
        let request = RpcExtensionUiRequest {
            record_type: ExtensionUiRequestType::ExtensionUiRequest,
            id: "w".into(),
            body: RpcExtensionUiRequestBody::SetWidget {
                widget_key: "status".into(),
                widget_lines: None,
                widget_placement: None,
                widget_actions: None,
            },
        };
        assert_eq!(
            serde_json::to_value(request).unwrap(),
            json!({"type":"extension_ui_request","id":"w","method":"setWidget","widgetKey":"status"})
        );
    }
}
