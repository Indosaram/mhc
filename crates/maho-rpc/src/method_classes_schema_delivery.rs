//! The schema of `admit_external_message`, a relayed peer-agent message admitted as a delivery (senpi#6233).

pub use maho_rpc_proto::method_classes_schema_delivery::*;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn admit_external_message_accepts_valid_senders_and_rejects_extra_sender_fields() {
        let (_, schema) = &delivery_record_schemas()[0];
        assert!(
            schema
                .validate(
                    &json!({
                        "type": "admit_external_message",
                        "deliveryId": "d1",
                        "text": "hello",
                        "deliverAs": "steer",
                        "sender": {"kind": "agent", "session_id": "s1", "name": "worker"}
                    }),
                    ""
                )
                .is_ok()
        );
        assert!(
            schema
                .validate(
                    &json!({
                        "type": "admit_external_message",
                        "deliveryId": "d1",
                        "text": "hello",
                        "deliverAs": "steer",
                        "sender": {"kind": "agent", "session_id": "s1", "extra": 1}
                    }),
                    ""
                )
                .is_err()
        );
    }
}
