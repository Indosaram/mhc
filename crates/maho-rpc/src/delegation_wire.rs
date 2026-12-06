//! Port of senpi `packages/coding-agent/src/modes/rpc/delegation-wire.ts`.
//!
//! The answers the delegated-connection gate gives (`senpi#5632`, `senpi#4249` R-1b d1): an ordinary
//! response in the router's error shape, or, for a private presenter record on a delegated
//! connection, the private reply shape `handleMcpForm` writes.

pub use maho_rpc_proto::delegation_wire::*;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn refused_formats_error_and_omits_absent_fields() {
        let resp = refused(
            Some("req-1".to_owned()),
            "prompt",
            DelegationRefusal::DelegationNotGranted.as_str(),
            "prompt needs the drive grant",
            Some(json!({"class": "drive"})),
        );
        let value = resp.to_value();
        assert_eq!(value["id"], "req-1");
        assert_eq!(value["type"], "response");
        assert_eq!(value["command"], "prompt");
        assert_eq!(value["success"], false);
        assert_eq!(
            value["error"],
            "delegation_not_granted: prompt needs the drive grant"
        );
        assert_eq!(value["errorCode"], "delegation_not_granted");
        assert_eq!(value["errorData"], json!({"class": "drive"}));
        assert!(value.get("data").is_none());
    }

    #[test]
    fn request_id_requires_string_id_on_object() {
        assert_eq!(request_id(&json!({"id": "abc"})), Some("abc".to_owned()));
        assert_eq!(request_id(&json!({"id": 42})), None);
        assert_eq!(request_id(&json!(["id"])), None);
    }

    #[test]
    fn machine_op_command_recognition_and_refusal() {
        assert_eq!(
            is_machine_op_command("machine_op"),
            Some(MachineOpCommand::MachineOp)
        );
        assert_eq!(
            is_machine_op_command("machine_op_result"),
            Some(MachineOpCommand::MachineOpResult)
        );
        assert_eq!(
            is_machine_op_command("machine_op_cancel"),
            Some(MachineOpCommand::MachineOpCancel)
        );
        assert_eq!(is_machine_op_command("prompt"), None);

        let r = machine_op_refusal(None, MachineOpCommand::MachineOp);
        assert_eq!(r.error_code.as_deref(), Some("machine_op_not_authorized"));
    }
}
