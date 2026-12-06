//! The bounded field schemas every inbound RPC record schema is built from (senpi#4324): ids, paths,
//! text and secrets by length, counts as non-negative integers, lists and free-form records by size.
//! The host's own limits are reused where it has them; the rest are named in [`RPC_INBOUND_LIMITS`].

pub use maho_rpc_proto::method_classes_schema_fields::*;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn env_names_and_string_bounds_validate_utf16_and_pattern() {
        assert!(is_env_name("OMOCAT_LANE"));
        assert!(is_env_name("_A1"));
        assert!(!is_env_name("1A"));
        assert!(!is_env_name("lower"));

        let s = id_schema();
        assert!(s.validate(&json!("abc"), "").is_ok());
        let too_long = "x".repeat(RPC_INBOUND_LIMITS.identifier_characters + 1);
        assert!(s.validate(&json!(too_long), "/id").is_err());

        // Astral scalar takes 2 UTF-16 code units.
        let one = Schema::String {
            max_len: Some(1),
            env_name: false,
        };
        assert!(one.validate(&json!("😀"), "/s").is_err());
    }

    #[test]
    fn integer_and_record_bounds_fail_with_field_path() {
        assert!(num_schema().validate(&json!(0), "/n").is_ok());
        assert!(num_schema().validate(&json!(-1), "/n").is_err());
        assert!(num_schema().validate(&json!(1.5), "/n").is_err());

        let env = session_env_schema();
        assert!(env.validate(&json!({"OMOCAT_LANE": "1"}), "/env").is_ok());
        let bad_key = env.validate(&json!({"bad": "1"}), "/env").unwrap_err();
        assert_eq!(bad_key.path, "/env/bad");
    }
}
