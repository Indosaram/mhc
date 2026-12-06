//! Inbound bounds and session-entry shape validation.

pub use maho_rpc_proto::rpc_input_validation::*;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    #[test]
    fn context_limits_struct_matches_the_constants() {
        assert_eq!(
            SESSION_CONTEXT_LIMITS,
            SessionContextLimits {
                keys: 32,
                value_bytes: 16 * 1024,
                total_bytes: 32 * 1024
            }
        );
        assert_eq!(SESSION_CONTEXT_LIMITS.keys, SESSION_CONTEXT_KEYS);
    }
    // senpi rpc-input-validation.ts `unload_session`.
    #[test]
    fn unload_session_flags_are_validated() {
        let check = |command: Value| rpc_command_payload_error(&command);
        assert_eq!(
            check(json!({"type":"unload_session","children":"detach","force":true})),
            None
        );
        assert_eq!(
            check(json!({"type":"unload_session","children":"later"})),
            Some("children must be \"refuse\" or \"detach\".")
        );
        assert_eq!(
            check(json!({"type":"unload_session","clearQueue":"yes"})),
            Some("clearQueue must be a boolean.")
        );
    }
    // senpi rpc-input-validation.ts: queuedId, text, expectedRevision, effectId, sessionPath and
    // knownClientMessageIds are refused before anything is read (rpc-queued-input-edit, rpc-pending-inputs tests).
    #[test]
    fn queued_input_effect_and_pending_input_fields_are_validated() {
        let check = |command: Value| rpc_command_payload_error(&command);
        assert_eq!(
            check(
                json!({"type":"dequeue_message","queuedId":"q_1","expectedRevision":1,"effectId":"d1"})
            ),
            None
        );
        assert!(
            check(json!({"type":"dequeue_message","queuedId":""}))
                .is_some_and(|error| error.starts_with("queuedId must be"))
        );
        assert!(check(json!({"type":"dequeue_message"})).is_some());
        assert!(
            check(json!({"type":"dequeue_message","queuedId":"q_1","expectedRevision":0}))
                .is_some_and(|error| error.starts_with("expectedRevision must be"))
        );
        assert!(
            check(json!({"type":"dequeue_message","queuedId":"q_1","expectedRevision":1.5}))
                .is_some()
        );
        assert_eq!(
            check(json!({"type":"edit_queued_message","queuedId":"q_1","text":"fixed"})),
            None
        );
        assert!(
            check(json!({"type":"edit_queued_message","queuedId":"q_1","text":""}))
                .is_some_and(|error| error.starts_with("text must be"))
        );
        assert_eq!(
            check(json!({"type":"get_effect_status","effectId":"e1"})),
            None
        );
        assert!(check(json!({"type":"get_effect_status"})).is_some());
        assert_eq!(
            check(json!({"type":"get_effect_status","effectId":"e1","sessionPath":7})),
            Some("sessionPath must be a string.")
        );
        let ids = |count: usize| {
            (0..count)
                .map(|index| format!("c-{index}"))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            check(json!({"type":"get_pending_inputs","knownClientMessageIds":ids(64)})),
            None
        );
        assert_eq!(check(json!({"type":"get_pending_inputs"})), None);
        assert!(
            check(json!({"type":"get_pending_inputs","knownClientMessageIds":ids(65)}))
                .is_some_and(|error| error.contains("at most 64"))
        );
        assert!(check(json!({"type":"get_pending_inputs","knownClientMessageIds":[""]})).is_some());
    }
    #[test]
    fn rejects_nonobject_input() {
        for input in [Value::Null, json!([]), json!(42), json!("str"), json!(true)] {
            assert!(rpc_command_shape_error(&input).is_some());
        }
    }
    #[test]
    fn accepts_object_input() {
        assert_eq!(
            rpc_command_shape_error(&json!({"type":"get_commands"})),
            None
        );
    }
    #[test]
    fn rejects_oversized_prompt_text() {
        for kind in ["prompt", "steer", "follow_up"] {
            assert_eq!(
                rpc_message_length_error(
                    &json!({"type":kind,"message":"x".repeat(MAX_RPC_MESSAGE_CHARACTERS+1)})
                ),
                Some(format!(
                    "RPC {kind} message exceeds {MAX_RPC_MESSAGE_CHARACTERS} characters."
                ))
            );
        }
    }
    #[test]
    fn accepts_refused_model_entry_only_with_detail() {
        let mut entry = json!({"id":"entry-1","parentId":null,"timestamp":"fixed","type":"model_change_rejected","provider":"faux","modelId":"too-small","detail":"budget"});
        assert_eq!(
            rpc_command_payload_error(&json!({"type":"append_session_entry","entry":entry})),
            None
        );
        entry.as_object_mut().unwrap().remove("detail");
        assert!(
            rpc_command_payload_error(&json!({"type":"append_session_entry","entry":entry}))
                .is_some()
        );
    }
    #[test]
    fn accepts_maximum_and_ignores_nonmessage_command() {
        assert_eq!(
            rpc_message_length_error(
                &json!({"type":"prompt","message":"x".repeat(MAX_RPC_MESSAGE_CHARACTERS)})
            ),
            None
        );
        assert_eq!(
            rpc_message_length_error(&json!({"type":"get_commands"})),
            None
        );
    }
    #[test]
    fn context_counts_utf8_bytes() {
        assert!(
            session_context_error(Some(&json!({"label":"한".repeat(6000)})))
                .unwrap()
                .contains("18000 bytes")
        );
    }
    #[test]
    fn context_preserves_absent_versus_null() {
        assert_eq!(session_context_error(None), None);
        assert!(session_context_error(Some(&Value::Null)).is_some());
    }
    #[test]
    fn context_rejects_invalid_keys() {
        assert!(session_context_error(Some(&json!({"Bad":"ok"}))).is_some());
        assert_eq!(session_context_error(Some(&json!({"good_2":"ok"}))), None);
    }
    #[test]
    fn kind_rejects_unknown_and_null() {
        assert!(session_kind_error(Some(&json!("typo"))).is_some());
        assert!(session_kind_error(Some(&Value::Null)).is_some());
        assert_eq!(session_kind_error(None), None);
    }
    #[test]
    fn title_preserves_false_and_omitted() {
        assert_eq!(session_auto_title_error(Some(&json!(false))), None);
        assert_eq!(session_auto_title_error(None), None);
        assert!(session_auto_title_error(Some(&json!(0))).is_some());
    }
    #[test]
    fn expected_host_instance_validation_matches_upstream() {
        assert_eq!(expected_host_instance_error(None), None);
        assert_eq!(
            expected_host_instance_error(Some(&json!("host-inst-1"))),
            None
        );
        assert_eq!(
            expected_host_instance_error(Some(&json!(""))),
            Some("expectedHostInstance must be a non-empty string")
        );
        assert_eq!(
            expected_host_instance_error(Some(&json!("   "))),
            Some("expectedHostInstance must be a non-empty string")
        );
        assert_eq!(
            expected_host_instance_error(Some(&json!(123))),
            Some("expectedHostInstance must be a non-empty string")
        );
        assert_eq!(
            expected_host_instance_error(Some(&json!(true))),
            Some("expectedHostInstance must be a non-empty string")
        );
        assert_eq!(
            expected_host_instance_error(Some(&Value::Null)),
            Some("expectedHostInstance must be a non-empty string")
        );
    }
    fn policy(pairs: &[(&str, &str)]) -> Option<String> {
        let context: std::collections::BTreeMap<String, String> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        session_policy_error(Some(&context))
    }
    #[test]
    fn policy_accepts_only_the_documented_values() {
        assert_eq!(
            policy(&[
                ("memory_write", "deny"),
                ("supervisor_tools", "work"),
                ("tools_exclude", "bash, mcp_omo-memory_memory,edit")
            ]),
            None
        );
        for (key, value) in [
            ("memory_write", "allow"),
            ("memory_write", "Deny"),
            ("memory_write", ""),
            ("supervisor_tools", "admin"),
            ("tools_exclude", ""),
            ("tools_exclude", "bash,,edit"),
            ("tools_exclude", "rm -rf"),
            ("tools_exclude", "a/b"),
        ] {
            assert!(policy(&[(key, value)]).is_some(), "{key}={value}");
        }
        assert_eq!(session_policy_error(None), None);
        assert!(session_context_error(Some(&json!({"memory_write":"maybe"}))).is_some());
    }
    #[test]
    fn tools_exclude_trims_and_deduplicates() {
        assert_eq!(
            parse_tools_exclude(" bash ,edit,bash").unwrap(),
            vec!["bash", "edit"]
        );
        assert!(
            parse_tools_exclude(
                &(0..=TOOLS_EXCLUDE_MAX_NAMES)
                    .map(|index| format!("t{index}"))
                    .collect::<Vec<_>>()
                    .join(",")
            )
            .is_err()
        );
    }
    #[test]
    fn effect_tools_accepts_only_deny() {
        assert_eq!(
            policy(&[
                ("effect_tools", "deny"),
                ("tools_exclude", "bash,edit,write")
            ]),
            None
        );
        for value in ["allow", "Deny", "", " deny", "true"] {
            let error = policy(&[("effect_tools", value)])
                .unwrap_or_else(|| panic!("effect_tools={value:?} must be rejected"));
            assert!(error.contains("effect_tools"), "{error}");
        }
        assert!(session_context_error(Some(&json!({"effect_tools":"allow"}))).is_some());
    }
    #[test]
    fn open_failures_carry_the_typed_policy_code() {
        assert_eq!(
            open_session_error_code(
                "invalid_session_context: context memory_write must be \"deny\""
            ),
            Some("invalid_session_context")
        );
        assert_eq!(
            open_session_error_code(
                "open_failed: invalid_session_context: tools_exclude names no registered tool: x"
            ),
            Some("invalid_session_context")
        );
        assert_eq!(open_session_error_code("open_failed: spawn failed"), None);
        assert_eq!(
            open_session_error_code("open_failed: model said invalid_session_context: no"),
            None,
            "only the leading reason code types the failure"
        );
    }
}
