pub use maho_rpc_proto::host_protocol_info::*;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn old_host_keeps_identity_absent_and_protocol_zero() {
        let data = json!({"serverVersion":"old","capabilities":[]});
        let host = parse_host_protocol_info(&data).unwrap();
        assert!(host.protocol_version.abs() < f64::EPSILON);
        assert_eq!(host.generation, None);
        assert_eq!(host.engine_ordinal, None);
        assert_eq!(host.launch_profile, None);
        assert_eq!(host.agent_dir, None);
    }

    #[test]
    fn a_non_empty_agent_dir_is_kept() {
        let host = parse_host_protocol_info(
            &json!({"serverVersion":"v","capabilities":[],"agentDir":"/a"}),
        )
        .unwrap();
        assert_eq!(host.agent_dir.as_deref(), Some("/a"));
        let empty =
            parse_host_protocol_info(&json!({"serverVersion":"v","capabilities":[],"agentDir":""}))
                .unwrap();
        assert_eq!(empty.agent_dir, None);
    }

    #[test]
    fn malformed_required_fields_reject_the_reply() {
        for data in [
            Value::Null,
            json!([]),
            json!({"capabilities":[]}),
            json!({"serverVersion":1,"capabilities":[]}),
            json!({"serverVersion":"old","capabilities":[1]}),
        ] {
            assert!(parse_host_protocol_info(&data).is_none());
        }
    }

    #[test]
    fn malformed_identity_fields_are_dropped_not_defaulted() {
        let data = json!({"serverVersion":"old","capabilities":[],"instanceId":1,"generation":0.5,"engineVersion":false,"engineOrdinal":[1,2,3,4],"launch_profile":{"profile_id":"bad","core":{"extensions":[],"multi_session":true,"session_runtime":"invalid"}}});
        let host = parse_host_protocol_info(&data).unwrap();
        assert_eq!(host.instance_id, None);
        assert_eq!(host.generation, None);
        assert_eq!(host.engine_version, None);
        assert_eq!(host.engine_ordinal, None);
        assert_eq!(host.launch_profile, None);
    }

    #[test]
    fn valid_identity_and_launch_profile_are_preserved() {
        let data = json!({"serverVersion":"info","protocolVersion":1,"capabilities":["multi_session"],"instanceId":"host","generation":-1,"engineVersion":"build","engineOrdinal":[2026,9,16,3,0],"launch_profile":{"profile_id":"profile","core":{"extensions":["/plugin"],"multi_session":true,"session_runtime":"worker"}}});
        let host = parse_host_protocol_info(&data).unwrap();
        assert_eq!(host.instance_id.as_deref(), Some("host"));
        assert_eq!(host.engine_ordinal, Some([2026.0, 9.0, 16.0, 3.0, 0.0]));
        assert_eq!(
            host.launch_profile.unwrap().core.session_runtime,
            SessionRuntimeKind::Worker
        );
    }

    #[test]
    fn unsafe_generation_is_omitted() {
        let data = json!({"serverVersion":"info","capabilities":[],"generation":9_007_199_254_740_992_u64});
        assert_eq!(parse_host_protocol_info(&data).unwrap().generation, None);
    }

    #[test]
    fn ordinal_accepts_numeric_parts_without_integer_coercion() {
        let data =
            json!({"serverVersion":"info","capabilities":[],"engineOrdinal":[2026,9,16,3,0.5]});
        assert_eq!(
            parse_host_protocol_info(&data).unwrap().engine_ordinal,
            Some([2026.0, 9.0, 16.0, 3.0, 0.5])
        );
    }

    #[test]
    fn parses_additive_lifecycle_memory_and_handover_fields() {
        let data = json!({"serverVersion":"info","capabilities":[],"lifecycle":"stopping","memory_pressure":true,"handover":{"deadline":42}});
        let host = parse_host_protocol_info(&data).unwrap();
        assert_eq!(host.lifecycle, Some(HostLifecycle::Stopping));
        assert_eq!(host.memory_pressure, Some(true));
        assert_eq!(host.handover, Some(json!({"deadline":42})));
    }

    #[test]
    fn ignores_malformed_additive_fields() {
        let data = json!({"serverVersion":"info","capabilities":[],"lifecycle":"dead","memory_pressure":"true","handover":[]});
        let host = parse_host_protocol_info(&data).unwrap();
        assert_eq!(host.lifecycle, None);
        assert_eq!(host.memory_pressure, None);
        assert_eq!(host.handover, None);
    }
}
