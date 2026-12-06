//! One schema per inbound RPC record type, and the validator built from it (senpi#4324).
//!
//! Exhaustive over [`crate::method_classes::RPC_METHOD_CLASS_ENTRIES`]. Unknown fields stay accepted,
//! as they are on the local connection, so additive fields keep working against older hosts. Typed
//! fields are bounded ([`RPC_INBOUND_LIMITS`]); the whole record is bounded by [`MAX_RPC_LINE_CHARACTERS`].

pub use maho_rpc_proto::method_classes_schema::*;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jsonl::MAX_RPC_LINE_CHARACTERS;
    use crate::method_classes::RPC_METHOD_CLASS_ENTRIES;
    use serde_json::{Value, json};
    use std::collections::BTreeSet;

    fn refused(record: &Value) -> String {
        validate_rpc_inbound_record(record)
            .reason()
            .expect("expected refusal")
            .to_owned()
    }

    #[test]
    fn has_exactly_one_schema_per_method_class_table_entry() {
        let schema_keys: BTreeSet<&str> = rpc_inbound_schemas().keys().copied().collect();
        let method_keys: BTreeSet<&str> =
            RPC_METHOD_CLASS_ENTRIES.iter().map(|(k, _)| *k).collect();
        assert_eq!(schema_keys, method_keys);
    }

    #[test]
    fn set_session_settled_mirrors_thread_settled_by() {
        let settle = json!({"type": "set_session_settled", "sessionId": "s", "settled": true});
        assert_eq!(
            validate_rpc_inbound_record(&json!({
                "type": "set_session_settled",
                "sessionId": "s",
                "settled": true,
                "by": {"kind": "pr-merged", "pullRequestNumber": 3}
            })),
            RpcInboundValidation::Ok
        );
        assert_eq!(
            validate_rpc_inbound_record(&json!({
                "type": "set_session_settled",
                "sessionId": "s",
                "settled": true,
                "by": {"kind": "inactivity", "days": 0}
            })),
            RpcInboundValidation::Ok
        );
        let _ = settle;
        assert!(
            refused(&json!({
                "type": "set_session_settled",
                "sessionId": "s",
                "settled": true,
                "by": {"kind": "goal-complete"}
            }))
            .contains("/by")
        );
        assert!(
            refused(&json!({
                "type": "set_session_settled",
                "sessionId": "s",
                "settled": true,
                "by": {"kind": "inactivity"}
            }))
            .contains("/by")
        );
    }

    #[test]
    fn refuses_bound_classes_past_limits_and_accepts_at_limits() {
        let long_id = "s".repeat(RPC_INBOUND_LIMITS.identifier_characters + 1);
        assert!(
            refused(&json!({"type": "get_state", "sessionId": long_id})).contains("/sessionId")
        );
        assert!(
            refused(&json!({"type": "bash", "command": "x".repeat(RPC_INBOUND_LIMITS.text_characters + 1)}))
                .contains("/command")
        );
        assert!(
            refused(&json!({"type": "switch_session", "sessionPath": "/".repeat(RPC_INBOUND_LIMITS.path_characters + 1)}))
                .contains("/sessionPath")
        );
        assert!(
            refused(&json!({"type": "login_api_key", "provider": "p", "key": "k".repeat(RPC_INBOUND_LIMITS.secret_characters + 1)}))
                .contains("/key")
        );
        assert!(refused(&json!({"type": "get_entries", "limit": -5})).contains("/limit"));
        assert!(
            refused(&json!({"type": "get_media", "toolCallId": "t", "contentIndex": 1.5}))
                .contains("/contentIndex")
        );
        assert!(
            refused(&json!({"type": "get_entries", "tail": RPC_INBOUND_LIMITS.count + 2}))
                .contains("/tail")
        );
        assert!(refused(&json!({"type": "set_client_info", "width": -1e308})).contains("/width"));

        // Accepted at exact limits
        assert_eq!(
            validate_rpc_inbound_record(&json!({
                "type": "get_state",
                "sessionId": "s".repeat(RPC_INBOUND_LIMITS.identifier_characters),
                "note": "additive field"
            })),
            RpcInboundValidation::Ok
        );
        assert_eq!(
            validate_rpc_inbound_record(&json!({
                "type": "account_pin",
                "provider": "p",
                "name": null
            })),
            RpcInboundValidation::Ok
        );
        assert_eq!(
            validate_rpc_inbound_record(&json!({
                "type": "record_bash_result",
                "command": "x",
                "result": {"output": "", "exitCode": -9, "cancelled": false, "truncated": false}
            })),
            RpcInboundValidation::Ok
        );
    }

    #[test]
    fn bounds_question_answers_and_whole_record_line_limit() {
        let mut answers = serde_json::Map::new();
        for i in 0..RPC_QUESTION_ANSWER_LIMITS.answers {
            let selected: Vec<Value> = (0..RPC_QUESTION_ANSWER_LIMITS.selected_per_answer)
                .map(|j| Value::String(format!("label-{j}")))
                .collect();
            answers.insert(format!("q{i}"), json!({"selected": selected}));
        }
        assert_eq!(
            validate_rpc_inbound_record(&json!({
                "type": "extension_ui_progress",
                "id": "u",
                "answers": answers
            })),
            RpcInboundValidation::Ok
        );

        let mut too_many = answers;
        too_many.insert("q_extra".into(), json!({"selected": ["a"]}));
        assert!(
            refused(&json!({"type": "extension_ui_progress", "id": "u", "answers": too_many}))
                .contains("at /answers:")
        );

        let wrapper = serde_json::to_string(&json!({"type": "get_state", "pad": ""}))
            .expect("json")
            .len();
        let at_limit =
            json!({"type": "get_state", "pad": "x".repeat(MAX_RPC_LINE_CHARACTERS - wrapper)});
        assert_eq!(
            validate_rpc_inbound_record(&at_limit),
            RpcInboundValidation::Ok
        );

        let over_limit =
            json!({"type": "get_state", "pad": "x".repeat(MAX_RPC_LINE_CHARACTERS - wrapper + 1)});
        assert_eq!(
            refused(&over_limit),
            format!(
                "the record is {} characters of JSON, at most {MAX_RPC_LINE_CHARACTERS}.",
                MAX_RPC_LINE_CHARACTERS + 1
            )
        );
    }

    #[test]
    fn refuses_non_objects_missing_or_unknown_types_and_nul_env_values() {
        for bad in [Value::Null, json!([]), json!("get_state"), json!(7)] {
            assert_eq!(refused(&bad), "RPC command must be a JSON object.");
        }
        assert_eq!(refused(&json!({})), "type must be a string.");
        assert_eq!(
            refused(&json!({"type": "unknown_cmd"})),
            "unknown record type: \"unknown_cmd\"."
        );
        assert!(
            refused(&json!({"type": "open_session", "env": {"OMOCAT_LANE": "a\0b"}}))
                .contains("must not contain NUL")
        );
    }
}
