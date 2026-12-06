//! The engine's own classification of every inbound RPC record (senpi#4319).
//!
//! A client that speaks for someone other than the local user (a forwarder, a remote viewer, an
//! automation) needs to know which records it may accept from that someone. The table lives here
//! and is exhaustive over all known inbound RPC record types. An entry is either a fixed class
//! or a versioned rule (a pure function of the record) when the class depends on its fields.
//!
//! At runtime a record the table does not classify (unknown type, non-string type, not an object)
//! is treated as more dangerous than every class: [`rpc_method_permitted`] refuses it whatever is
//! granted.

pub use maho_rpc_proto::method_classes::*;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::collections::HashSet;

    #[test]
    fn table_has_unique_entries_and_consistent_digest() {
        let mut seen = HashSet::new();
        for (name, _) in RPC_METHOD_CLASS_ENTRIES {
            assert!(seen.insert(*name), "duplicate method class entry: {name}");
        }
        let desc = describe_rpc_method_classes();
        assert_eq!(desc.version, 1);
        assert_eq!(desc.classes.len(), RPC_METHOD_CLASS_ENTRIES.len());
        assert_eq!(desc.dynamic_versions.get("open_session"), Some(&2));
        assert_eq!(desc.digest, rpc_method_classes_digest_value());
        assert_eq!(desc.digest.len(), 64);
    }

    #[test]
    fn refuses_unclassified_records_even_with_every_class_granted() {
        let all: HashSet<RpcMethodClass> = RpcMethodClass::ALL.into_iter().collect();
        for bad in [
            json!({"type": "zz_unclassified_probe"}),
            json!({"type": "__proto__"}),
            json!({"type": "constructor"}),
            json!({"type": 7}),
            json!({}),
            json!("prompt"),
            json!(7),
            Value::Null,
            json!([{"type": "prompt"}]),
            json!({"type": "authenticate", "client_proof": "p"}),
        ] {
            assert_eq!(classify_rpc_method(&bad), None);
            assert!(!rpc_method_permitted(&bad, &all));
        }
    }

    #[test]
    fn never_permits_connection_local_and_gates_every_other_static_class() {
        let all: HashSet<RpcMethodClass> = RpcMethodClass::ALL.into_iter().collect();
        for &(method_type, entry) in RPC_METHOD_CLASS_ENTRIES {
            let RpcMethodClassEntry::Static(class) = entry else {
                continue;
            };
            let record = json!({"type": method_type});
            let others: HashSet<_> = all.iter().copied().filter(|c| *c != class).collect();
            assert!(!rpc_method_permitted(&record, &others), "{method_type}");
            let only = HashSet::from([class]);
            assert_eq!(
                rpc_method_permitted(&record, &only),
                class != RpcMethodClass::ConnectionLocal,
                "{method_type}"
            );
        }
    }

    #[test]
    fn dynamic_rules_classify_fields_accurately() {
        assert_eq!(
            classify_rpc_method(&json!({"type": "prompt", "message": "hello"})),
            Some(RpcMethodClass::Drive)
        );
        assert_eq!(
            classify_rpc_method(&json!({"type": "prompt", "message": "/mcp"})),
            Some(RpcMethodClass::DeviceAdmin)
        );
        assert_eq!(
            classify_rpc_method(
                &json!({"type": "prompt", "message": "/mcp", "expandPromptTemplates": false})
            ),
            Some(RpcMethodClass::Drive)
        );
        assert_eq!(
            classify_rpc_method(&json!({"type": "steer", "whenIdle": "start", "message": "/sh"})),
            Some(RpcMethodClass::DeviceAdmin)
        );
        assert_eq!(
            classify_rpc_method(&json!({"type": "steer", "whenIdle": "queue", "message": "/sh"})),
            Some(RpcMethodClass::Drive)
        );
        assert_eq!(
            classify_rpc_method(&json!({"type": "open_session", "sessionId": "s"})),
            Some(RpcMethodClass::Thread)
        );
        assert_eq!(
            classify_rpc_method(&json!({"type": "open_session", "env": {"OMOCAT_LANE": "a"}})),
            Some(RpcMethodClass::DeviceAdmin)
        );
        assert_eq!(
            classify_rpc_method(&json!({"type": "new_session"})),
            Some(RpcMethodClass::Thread)
        );
        assert_eq!(
            classify_rpc_method(&json!({"type": "new_session", "parentSession": null})),
            Some(RpcMethodClass::DeviceAdmin)
        );
        assert_eq!(
            classify_rpc_method(&json!({"type": "get_effect_status", "effectId": "e"})),
            Some(RpcMethodClass::Observe)
        );
        assert_eq!(
            classify_rpc_method(
                &json!({"type": "get_effect_status", "effectId": "e", "sessionPath": "/x"})
            ),
            Some(RpcMethodClass::DeviceAdmin)
        );
        assert_eq!(
            classify_rpc_method(
                &json!({"type": "set_thinking_level", "level": "high", "scope": "turn"})
            ),
            Some(RpcMethodClass::Drive)
        );
        assert_eq!(
            classify_rpc_method(&json!({"type": "set_thinking_level", "level": "high"})),
            Some(RpcMethodClass::DeviceAdmin)
        );
        assert_eq!(
            classify_rpc_method(
                &json!({"type": "set_model", "provider": "a", "modelId": "b", "scope": "session"})
            ),
            Some(RpcMethodClass::Drive)
        );
        assert_eq!(
            classify_rpc_method(&json!({"type": "set_model", "provider": "a", "modelId": "b"})),
            Some(RpcMethodClass::DeviceAdmin)
        );
        assert_eq!(
            classify_rpc_method(
                &json!({"type": "append_session_entry", "entry": {"type": "message", "message": {"role": "user"}}})
            ),
            Some(RpcMethodClass::Drive)
        );
        assert_eq!(
            classify_rpc_method(
                &json!({"type": "append_session_entry", "entry": {"type": "message", "message": {"role": "assistant"}}})
            ),
            Some(RpcMethodClass::DeviceAdmin)
        );
    }
}
