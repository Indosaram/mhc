//! The user bash `BashOperations` under `--tool-runtime child` (senpi#3566 todo 9): `exec` runs the command as a
//! `user.bash` job on the session's tool child and feeds its streamed `{ data: <base64> }` updates to `on_data`. The
//! environment is resolved here, on the server, exactly as the in-process operations resolve it.
use super::tool_dispatcher::{ToolChildKindCall, ToolChildKindRunner};
use crate::utils::shell::get_shell_env;
use base64::Engine;
use maho_tools::{
    bash::{BashExecOptions, BashExit, BashOperations, BashStream},
    definition::{ToolError, ToolFuture},
};
use serde_json::{Map, Value};
use std::{path::Path, sync::Arc};

const USER_BASH_JOB_KIND: &str = "user.bash";

fn chunk_of(update: &Value) -> Option<Vec<u8>> {
    let data = update.get("data")?.as_str()?;
    base64::engine::general_purpose::STANDARD.decode(data).ok()
}

fn exit_code_of(value: &Value) -> Option<i32> {
    let exit_code = value.get("exitCode")?;
    exit_code
        .as_i64()
        .and_then(|code| i32::try_from(code).ok())
        .or_else(|| exit_code.as_f64().map(|code| code as i32))
}

struct ChildBashOperations {
    runner: ToolChildKindRunner,
    shell_path: Option<String>,
}

impl BashOperations for ChildBashOperations {
    fn exec<'a>(
        &'a self,
        command: &'a str,
        cwd: &'a Path,
        options: BashExecOptions,
    ) -> ToolFuture<'a, BashExit> {
        Box::pin(async move {
            let BashExecOptions {
                on_data,
                redact_secrets_in_output,
                signal,
                timeout,
                env,
                non_utf8_env,
                session_id: _,
            } = options;
            if signal.is_aborted() {
                return Err(ToolError::Message("aborted".to_owned()));
            }
            let shell_env: Map<String, Value> = env
                .filter(|env| !env.is_empty())
                .unwrap_or_else(get_shell_env)
                .into_iter()
                .map(|(name, value)| (name, Value::String(value)))
                .collect();
            let mut args = Map::new();
            args.insert("command".into(), Value::String(command.to_owned()));
            args.insert(
                "cwd".into(),
                Value::String(cwd.to_string_lossy().into_owned()),
            );
            args.insert("env".into(), Value::Object(shell_env));
            if !non_utf8_env.is_empty() {
                // JSON holds text only. The child inherited the values, so their names are enough.
                let names = non_utf8_env
                    .into_iter()
                    .map(|(name, _)| Value::String(name));
                args.insert("nonUtf8Env".into(), Value::Array(names.collect()));
            }
            args.insert(
                "redactSecretsInOutput".into(),
                Value::Bool(redact_secrets_in_output),
            );
            if let Some(shell_path) = &self.shell_path {
                args.insert("shellPath".into(), Value::String(shell_path.clone()));
            }
            if let Some(timeout) = timeout.filter(|timeout| *timeout > 0.0) {
                args.insert("timeoutSeconds".into(), serde_json::json!(timeout));
            }
            let sink = on_data.clone();
            let result = (self.runner)(
                USER_BASH_JOB_KIND.to_owned(),
                Some(Value::Object(args)),
                ToolChildKindCall {
                    tool_call_id: format!("user-bash-{}", uuid::Uuid::new_v4()),
                    signal: Some(signal),
                    on_update: Some(Arc::new(move |update: Value| {
                        if let Some(chunk) = chunk_of(&update) {
                            // A sink failure cannot reach the child's stream; the job ends by its own exit.
                            let stream = match update.get("stream").and_then(Value::as_str) {
                                Some("stderr") => BashStream::Stderr,
                                _ => BashStream::Stdout,
                            };
                            let _ = sink(&chunk, stream);
                        }
                    })),
                },
            )
            .await
            .map_err(|error| ToolError::Message(error.to_string()))?;
            Ok(BashExit {
                exit_code: exit_code_of(&result.value),
            })
        })
    }
}

pub fn child_bash_operations(
    runner: ToolChildKindRunner,
    shell_path: Option<&str>,
) -> Arc<dyn BashOperations> {
    Arc::new(ChildBashOperations {
        runner,
        shell_path: shell_path.map(str::to_owned),
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::tool_dispatcher::ToolChildRunResult;
    use super::*;
    use std::sync::Mutex;

    /// JSON cannot hold the value, so the tool child is told which of its own variables to hand on.
    #[tokio::test]
    async fn the_child_is_told_the_names_of_the_values_that_are_not_utf8() {
        if !maho_support::test_env::has_not_utf8_variables(concat!(
            module_path!(),
            "::the_child_is_told_the_names_of_the_values_that_are_not_utf8"
        )) {
            return;
        }
        let sent = Arc::new(Mutex::new(Value::Null));
        let seen = Arc::clone(&sent);
        let operations = child_bash_operations(
            Arc::new(move |_, args, _| {
                *seen.lock().expect("args") = args.unwrap_or_default();
                Box::pin(async {
                    Ok(ToolChildRunResult {
                        value: serde_json::json!({ "exitCode": 0 }),
                        pid: 1,
                        generation: 1,
                    })
                })
            }),
            None,
        );
        operations
            .exec(
                "true",
                Path::new("/"),
                BashExecOptions {
                    on_data: Arc::new(|_, _| Ok(())),
                    redact_secrets_in_output: false,
                    signal: maho_ext_api::AbortSignal::default(),
                    timeout: None,
                    env: None,
                    non_utf8_env: maho_tools::env_scrub::non_utf8_env(Some(&[])),
                    session_id: None,
                },
            )
            .await
            .expect("the runner answered");
        let sent = sent.lock().expect("args");
        let names = sent["nonUtf8Env"].as_array().expect("names");
        assert!(names.contains(&"DATA".into()), "{names:?}");
        assert!(!names.contains(&"DB_PASSWORD".into()), "{names:?}");
    }
}
