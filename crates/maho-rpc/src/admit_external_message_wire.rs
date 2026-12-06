//! Port of senpi `packages/coding-agent/src/modes/rpc/admit-external-message-wire.ts`.
//!
//! The wire format and field validation for `admit_external_message` (senpi#6233).

pub use maho_rpc_proto::admit_external_message_wire::*;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rejects_remote_origin_and_accepts_valid_record() {
        let good = json!({
            "type": "admit_external_message",
            "deliveryId": "d1",
            "text": "hello",
            "deliverAs": "steer",
            "sender": { "kind": "agent", "sessionId": "s1" }
        });
        assert_eq!(
            admit_external_message_field_error(good.as_object().expect("obj"), 1024),
            None
        );

        let spoofed = json!({
            "type": "admit_external_message",
            "deliveryId": "d1",
            "text": "hello",
            "deliverAs": "steer",
            "remote_origin": { "deviceId": "dev" }
        });
        assert!(
            admit_external_message_field_error(spoofed.as_object().expect("obj"), 1024)
                .is_some_and(|e| e.contains("remote_origin"))
        );
    }
}
