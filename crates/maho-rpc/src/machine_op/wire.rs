//! Port of `packages/coding-agent/src/modes/rpc/machine-op/wire.ts`.
//!
//! The `machine_op` record family (`senpi#6752`): the local relay host hands the engine the `run`
//! step of one device operation and gets back its `OpOutcome`, the relay host's own result shape.

pub use maho_rpc_proto::machine_op::wire::*;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn recognizes_machine_op_commands_and_parses_request() {
        assert!(is_machine_op_command(Some("machine_op")));
        assert!(is_machine_op_command(Some("machine_op_health")));
        assert!(!is_machine_op_command(Some("prompt")));

        let req = json!({
            "op": "fs.read",
            "args": { "path": "a.txt" },
            "op_id": "op-1",
            "deadline_ms": 1_700_000_000_000_u64,
            "scope": { "root": "/tmp/work", "confined": true },
            "sender": "dev-1",
            "env_overlay": { "FOO": "bar" },
            "cross_owner": true,
        });
        let parsed = parse_machine_op(req.as_object().expect("obj")).expect("valid");
        assert_eq!(parsed.op, "fs.read");
        assert_eq!(parsed.op_id, "op-1");
        assert_eq!(parsed.deadline_ms, Some(1_700_000_000_000));
        assert!(parsed.scope.confined);
        assert_eq!(
            parsed.env_overlay.get("FOO").map(String::as_str),
            Some("bar")
        );
        assert!(parsed.cross_owner);
    }

    #[test]
    fn rejects_invalid_machine_op_fields() {
        let bad_deadline = json!({
            "op": "shell",
            "args": { "command": "pwd" },
            "op_id": "op-1",
            "deadline_ms": 0,
            "scope": { "root": "/tmp", "confined": false },
            "sender": "dev-1",
        });
        assert_eq!(
            parse_machine_op(bad_deadline.as_object().expect("obj")),
            Err("deadline_ms must be a positive epoch-ms integer".to_owned())
        );

        let bad_scope = json!({
            "op": "shell",
            "args": {},
            "op_id": "op-1",
            "scope": { "root": "relative/path", "confined": true },
            "sender": "dev-1",
        });
        assert_eq!(
            parse_machine_op(bad_scope.as_object().expect("obj")),
            Err("scope must be { root: <absolute path>, confined: <boolean> }".to_owned())
        );

        let bad_overlay = json!({
            "op": "shell",
            "args": {},
            "op_id": "op-1",
            "scope": { "root": "/tmp", "confined": false },
            "sender": "dev-1",
            "env_overlay": { "A": 123 },
        });
        assert_eq!(
            parse_machine_op(bad_overlay.as_object().expect("obj")),
            Err("env_overlay must be a map of strings".to_owned())
        );
    }

    #[test]
    fn parses_owned_op_lookup_and_cross_owner() {
        let ok = json!({ "op_id": "x", "sender": "s" });
        assert_eq!(
            parse_owned_op_lookup(ok.as_object().expect("obj")),
            Ok(OwnedOpLookup {
                op_id: "x".to_owned(),
                sender: "s".to_owned(),
                cross_owner: false,
            })
        );

        let bad_cross = json!({ "op_id": "x", "sender": "s", "cross_owner": "yes" });
        assert_eq!(
            parse_owned_op_lookup(bad_cross.as_object().expect("obj")),
            Err("cross_owner must be a boolean".to_owned())
        );
    }
}
