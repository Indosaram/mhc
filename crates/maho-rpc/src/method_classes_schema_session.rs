//! The schemas of the session-routed inbound records (senpi#4324).

pub use maho_rpc_proto::method_classes_schema_session::*;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn navigate_tree_requires_exactly_one_target_id_or_entry_id() {
        let schemas = session_record_schemas();
        let nav = &schemas
            .iter()
            .find(|(k, _)| *k == "navigate_tree")
            .expect("nav")
            .1;
        assert!(
            nav.validate(&json!({"type": "navigate_tree", "entryId": "e1"}), "")
                .is_ok()
        );
        assert!(
            nav.validate(&json!({"type": "navigate_tree", "targetId": "t1"}), "")
                .is_ok()
        );
        assert!(
            nav.validate(
                &json!({"type": "navigate_tree", "entryId": "e1", "targetId": "t1"}),
                ""
            )
            .is_err()
        );
        assert!(nav.validate(&json!({"type": "navigate_tree"}), "").is_err());
    }
}
