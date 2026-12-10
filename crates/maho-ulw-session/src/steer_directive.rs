//! `OMO_ULW_LOOP_STEER: {...}` directives typed into a prompt (owner decision Q2).
//!
//! Each directive is a steering proposal object. They are applied to the session's plan through
//! the `mhc ulw-loop steer --proposals-json` command, which owns validation and the store lock.

use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;

pub const DIRECTIVE_PREFIX: &str = "OMO_ULW_LOOP_STEER:";

/// One directive found in a prompt.
#[derive(Clone, Debug, PartialEq)]
pub struct SteerDirective {
    pub text: String,
    pub proposal: Value,
}

/// The JSON object text starting at `start` (string- and escape-aware brace matching).
fn object_at(text: &str, start: usize) -> Option<&str> {
    let bytes = text.as_bytes();
    if bytes.get(start) != Some(&b'{') {
        return None;
    }
    let (mut depth, mut in_string, mut escaped) = (0usize, false, false);
    for (offset, &byte) in bytes[start..].iter().enumerate() {
        if in_string {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return text.get(start..start + offset + 1);
                }
            }
            _ => {}
        }
    }
    None
}

fn signature(text: &str) -> String {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let hash = normalized
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
        });
    format!("prompt-{hash:016x}")
}

/// Every parsable directive in `text`, with `source`, `directiveText` and `promptSignature` filled in
/// when the proposal does not set them.
pub fn find_directives(text: &str) -> Vec<SteerDirective> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(position) = text[from..].find(DIRECTIVE_PREFIX) {
        let after = from + position + DIRECTIVE_PREFIX.len();
        let start = after
            + text[after..]
                .find(|character: char| !character.is_whitespace())
                .unwrap_or(text.len() - after);
        from = after;
        let Some(object) = object_at(text, start) else {
            continue;
        };
        from = start + object.len();
        let Ok(Value::Object(mut proposal)) = serde_json::from_str::<Value>(object) else {
            continue;
        };
        proposal
            .entry("source")
            .or_insert_with(|| json!("user_prompt_submit"));
        proposal
            .entry("directiveText")
            .or_insert_with(|| json!(object));
        proposal
            .entry("promptSignature")
            .or_insert_with(|| json!(signature(object)));
        found.push(SteerDirective {
            text: object.to_owned(),
            proposal: Value::Object(proposal),
        });
    }
    found
}

/// Applies a proposal batch for a session in a working directory; returns the CLI's JSON result.
pub type SteerApplier = Arc<dyn Fn(&Path, &str, &Value) -> Result<Value, String> + Send + Sync>;

/// Runs `mhc ulw-loop steer --session-id <id> --proposals-json <batch> --json` with this binary.
pub fn cli_applier() -> SteerApplier {
    Arc::new(|cwd, session_id, batch| {
        let exe = std::env::current_exe().map_err(|error| error.to_string())?;
        let output = std::process::Command::new(exe)
            .current_dir(cwd)
            .args(["ulw-loop", "steer", "--session-id", session_id, "--json"])
            .arg(format!("--proposals-json={batch}"))
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|error| error.to_string())?;
        serde_json::from_slice(&output.stdout).map_err(|_| {
            format!(
                "ulw-loop steer printed no JSON (exit {}): {}",
                output.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&output.stderr).trim()
            )
        })
    })
}

/// The note appended to the prompt after directives were applied.
pub fn outcome_note(count: usize, result: &Result<Value, String>) -> String {
    let body = match result {
        Ok(value) if value.get("accepted").and_then(Value::as_bool) == Some(true) => format!(
            "{count} steering directive(s) from this message were applied to the ulw-loop plan. Run `mhc ulw-loop status --json` to see the updated stories."
        ),
        Ok(value) => {
            let reasons: Vec<String> = value
                .get("rejectedReasons")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            let error = value
                .pointer("/error/message")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let detail = error.unwrap_or_else(|| reasons.join("; "));
            format!(
                "The steering directive(s) in this message were not applied to the ulw-loop plan: {detail}. The plan is unchanged."
            )
        }
        Err(error) => format!(
            "The steering directive(s) in this message could not be applied ({error}). The plan is unchanged."
        ),
    };
    format!("<omo-senpi-ulw-loop>\n{body}\n</omo-senpi-ulw-loop>")
}
