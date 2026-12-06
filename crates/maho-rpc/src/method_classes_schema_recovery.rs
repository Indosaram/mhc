//! The schemas of the socket host's recovery and admission records (senpi#4272): pages under a checkpoint
//! token or an event lease, the lease receipt, and the attempt cancel and stream reset.

pub use maho_rpc_proto::method_classes_schema_recovery::*;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn recovery_records_require_admission_id() {
        let schemas = recovery_record_schemas();
        let get_page = &schemas
            .iter()
            .find(|(k, _)| *k == "get_recovery_page")
            .expect("get_recovery_page")
            .1;
        assert!(
            get_page
                .validate(
                    &json!({
                        "type": "get_recovery_page",
                        "lease": {"kind": "event", "id": "l1"},
                        "admissionId": "a1",
                        "componentRef": "c1",
                        "requestId": "r1"
                    }),
                    ""
                )
                .is_ok()
        );
        assert!(
            get_page
                .validate(
                    &json!({
                        "type": "get_recovery_page",
                        "token": "t1",
                        "componentRef": "c1",
                        "requestId": "r1"
                    }),
                    ""
                )
                .is_err()
        );
    }
}
