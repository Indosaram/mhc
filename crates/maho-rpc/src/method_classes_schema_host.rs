//! The schemas of the host-level inbound records and of the answers a client sends back (senpi#4324).

pub use maho_rpc_proto::method_classes_schema_host::*;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn move_session_validates_op_variants_and_open_session_validates_env() {
        let schemas = host_record_schemas();
        let move_schema = &schemas
            .iter()
            .find(|(k, _)| *k == "move_session")
            .expect("move")
            .1;
        assert!(
            move_schema
                .validate(
                    &json!({"type": "move_session", "op": "cancel", "moveId": "m1"}),
                    ""
                )
                .is_ok()
        );
        assert!(
            move_schema
                .validate(&json!({"type": "move_session", "op": "prepare"}), "")
                .is_err()
        );
        let open_schema = &schemas
            .iter()
            .find(|(k, _)| *k == "open_session")
            .expect("open")
            .1;
        assert!(
            open_schema
                .validate(
                    &json!({"type": "open_session", "env": {"OMOCAT_LANE": "l1"}}),
                    ""
                )
                .is_ok()
        );
        assert!(
            open_schema
                .validate(&json!({"type": "open_session", "env": {"bad": "l1"}}), "")
                .is_err()
        );
    }
}
