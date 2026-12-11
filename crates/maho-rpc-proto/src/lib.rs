//! Pure, OS-independent JSONL RPC wire records shared by `mhc`, `mhc-fx-wasm`, and `mhc-hand`.
use serde::{Deserialize, Serialize};

pub mod admit_external_message_wire;
pub mod delegation_wire;
pub mod host_protocol_info;
pub mod jsonl;
pub mod machine_op {
    pub mod wire;
}
pub mod method_classes;
pub mod method_classes_schema;
pub mod method_classes_schema_delivery;
pub mod method_classes_schema_fields;
pub mod method_classes_schema_host;
pub mod method_classes_schema_recovery;
pub mod method_classes_schema_session;
pub mod path_identity_status;
pub mod pause_command_validation;
pub mod rpc_input_validation;
pub mod rpc_types;
pub mod runtime_build_id {
    use serde_json::Value;

    pub fn parse_runtime_build_id(value: &Value) -> Option<&str> {
        let text = value.as_str()?;
        let hex_part = text.strip_prefix("sha256:")?;
        (hex_part.len() == 64
            && hex_part
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .then_some(text)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use serde_json::json;

        #[test]
        fn only_well_formed_ids_parse() {
            assert!(parse_runtime_build_id(&json!(format!("sha256:{}", "a".repeat(64)))).is_some());
            assert!(parse_runtime_build_id(&json!(format!("sha256:{}", "A".repeat(64)))).is_none());
            assert!(parse_runtime_build_id(&json!("sha1:abc")).is_none());
            assert!(parse_runtime_build_id(&json!(1)).is_none());
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRef {
    pub kind: String,
    pub id: String,
}
