//! Pause command wire validation, mirrored from pause-command-validation.ts.

pub use maho_rpc_proto::pause_command_validation::*;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn validates_run_and_input_sequences() {
        assert!(validate_pause_command(&json!({"type":"pause_for_run","parentSessionId":"p","parentPauseSeq":0,"runRef":{"kind":"task","id":"t"}})).is_none());
        for revision in [json!(-1), json!(0.5), json!(null)] {
            assert!(
                validate_pause_command(
                    &json!({"type":"hold_input","inputId":"i","revision":revision,"text":"hi"})
                )
                .is_some()
            );
        }
    }
}
