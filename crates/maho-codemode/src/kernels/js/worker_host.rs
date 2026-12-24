use crate::kernels::shared::{
    runtime_asset::require_codemode_runtime_asset,
    subprocess_process::{ProcessError, SubprocessProcess},
};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JavaScriptKernelMode {
    Worker,
    Inline,
    Process,
}

pub struct WorkerHost {
    pub mode: JavaScriptKernelMode,
    process: SubprocessProcess,
}

/// SAFETY-DIVERGENCE(senpi tools/bash.ts): drop secret-looking variables from the env the eval kernel
/// child receives, only when `env_passthrough` is `Some`.
pub fn scrub_host_env(
    env: &mut std::collections::HashMap<String, String>,
    env_passthrough: Option<&[String]>,
) {
    if let Some(passthrough) = env_passthrough {
        let mut scrubbed: std::collections::BTreeMap<_, _> = env.drain().collect();
        maho_process_env::env_scrub::scrub_secrets(&mut scrubbed, passthrough);
        env.extend(scrubbed);
    }
}

pub fn error_from_bridge(error: &Value) -> ProcessError {
    ProcessError::WorkerFailure {
        message: error["message"]
            .as_str()
            .unwrap_or("JavaScript worker failed")
            .into(),
        name: error["name"].as_str().map(str::to_owned),
        stack: error["stack"].as_str().map(str::to_owned),
    }
}

pub fn bridge_error(error: &ProcessError) -> Value {
    match error {
        ProcessError::WorkerFailure {
            message,
            name,
            stack,
        } => {
            let mut value = json!({"message":message});
            if let Some(name) = name {
                value["name"] = json!(name);
            }
            if let Some(stack) = stack {
                value["stack"] = json!(stack);
            }
            value
        }
        ProcessError::ExitedWithStatus(status) => {
            let code = status.code().unwrap_or(-1);
            #[cfg(unix)]
            let signal = {
                use std::os::unix::process::ExitStatusExt;
                status.signal()
            };
            #[cfg(not(unix))]
            let signal: Option<i32> = None;
            let message = match signal {
                Some(signal) => {
                    format!("JavaScript worker exited with signal {signal} (code {code})")
                }
                None => format!("JavaScript worker exited with code {code}"),
            };
            json!({"message":message,"name":"JavaScriptWorkerExitedError"})
        }
        ProcessError::Io(_)
        | ProcessError::Retirement
        | ProcessError::Closed
        | ProcessError::Startup(_)
        | ProcessError::Exited
        | ProcessError::Json(_) => {
            json!({"message":error.to_string(),"name":"Error"})
        }
    }
}

pub fn crashed_result(cell_id: &str, error: &ProcessError, duration_ms: f64) -> Value {
    json!({"type":"result","cellId":cell_id,"ok":false,"error":bridge_error(error),"durationMs":duration_ms})
}

impl WorkerHost {
    pub(crate) fn from_process(process: SubprocessProcess) -> Self {
        Self {
            mode: JavaScriptKernelMode::Process,
            process,
        }
    }
    pub fn spawn(
        entry: &Path,
        cwd: &Path,
        parallel_pool_width: u64,
        mode: JavaScriptKernelMode,
    ) -> Result<Self, ProcessError> {
        Self::spawn_scrubbed(entry, cwd, parallel_pool_width, mode, None)
    }
    /// Like [`Self::spawn`], dropping secret-looking host variables when `env_passthrough` is `Some`.
    pub fn spawn_scrubbed(
        entry: &Path,
        cwd: &Path,
        parallel_pool_width: u64,
        mode: JavaScriptKernelMode,
        env_passthrough: Option<&[String]>,
    ) -> Result<Self, ProcessError> {
        Self::spawn_scrubbed_with_env(entry, cwd, parallel_pool_width, mode, env_passthrough, &[])
    }

    /// Like [`Self::spawn_scrubbed`], additionally injecting host-side internal env pairs.
    pub fn spawn_scrubbed_with_env(
        entry: &Path,
        cwd: &Path,
        parallel_pool_width: u64,
        mode: JavaScriptKernelMode,
        env_passthrough: Option<&[String]>,
        extra_env: &[(&str, &str)],
    ) -> Result<Self, ProcessError> {
        // senpi worker-slot.ts runs the kernel worker on the host main thread, which also serves Chrome-backed
        // Bun.WebViews (webview-host.ts). Here that main thread is the bun relay process: worker-relay.js forwards the
        // worker's frames and answers its `webview-connect` requests itself.
        let relay = require_codemode_runtime_asset(None, Path::new("kernels/js/worker-relay.js"))
            .map_err(|error| ProcessError::Startup(error.to_string()))?;
        let args = [
            relay.to_string_lossy().into_owned(),
            entry.to_string_lossy().into_owned(),
            cwd.to_string_lossy().into_owned(),
            parallel_pool_width.to_string(),
        ];
        // A senpi worker thread inherits the host `process.env`, extension writes included.
        let mut env = maho_ext_api::process_env::vars()
            .into_iter()
            .collect::<std::collections::HashMap<_, _>>();
        for (key, value) in extra_env {
            env.insert((*key).to_owned(), (*value).to_owned());
        }
        scrub_host_env(&mut env, env_passthrough);
        let process = SubprocessProcess::spawn(
            crate::interpreters::resolve_command::runtime_program("bun", &env, cwd, cfg!(windows)),
            &args,
            cwd,
            &env,
            &maho_process_env::env_scrub::non_utf8_env(env_passthrough),
        )
        .map_err(|error| crate::interpreters::resolve_command::bun_start_error(error, &env, cwd))?;
        Ok(Self { mode, process })
    }

    pub fn pid(&self) -> Option<u32> {
        self.process.pid()
    }
    /// Process-group leader id, retained after the child is reaped so descendants can be killed.
    pub fn group_pid(&self) -> Option<u32> {
        self.process.group_pid()
    }
    pub async fn post_message(&mut self, message: &Value) -> Result<(), ProcessError> {
        self.process.send(message).await.map(|_| ())
    }
    pub async fn next_message(&mut self) -> Result<Value, ProcessError> {
        let message = self.process.next_message().await?;
        if message["type"] == "init-failed" {
            return Err(error_from_bridge(&message["error"]));
        }
        Ok(message)
    }
    pub async fn terminate(&mut self) -> Result<(), ProcessError> {
        self.process
            .terminate("TERM", Duration::from_millis(1500))
            .await
    }

    pub async fn initialize(
        &mut self,
        options: &super::worker_startup::WorkerStartupOptions<'_>,
        signal: &maho_ai::utils::abort::AbortSignal,
    ) -> Result<(), ProcessError> {
        let mut frame = json!({"type":"init","sessionId":options.session_id,"connection":options.connection,"kernelGeneration":options.generation,"hostToolNames":options.host_tool_names,"foreignLanguageNames":options.foreign_language_names});
        if let Some(environment) = options.session_env {
            frame["sessionEnv"] = serde_json::to_value(environment)?;
        }
        if self.mode != JavaScriptKernelMode::Process
            && let Some(inherited) = options.inherited_env
        {
            let mut base: std::collections::HashMap<String, String> =
                maho_ext_api::process_env::vars().into_iter().collect();
            // The worker started with these too; the given environment is complete without them.
            for (name, value) in maho_support::non_utf8_env(|_| true) {
                base.entry(name)
                    .or_insert_with(|| value.to_string_lossy().into_owned());
            }
            let (removed_env, inherited_set) =
                crate::kernels::session_env::inherited_environment_delta(&base, &inherited());
            if !removed_env.is_empty() {
                frame["removedEnv"] = serde_json::to_value(removed_env)?;
            }
            if !inherited_set.is_empty() {
                frame["inheritedSet"] = serde_json::to_value(inherited_set)?;
            }
        }
        if let Some(memory) = options.memory {
            frame["memory"] = serde_json::to_value(memory)?;
        }
        if let Some((module_url, agent_pid)) = options.kill_guard {
            frame["killGuard"] = json!({"moduleUrl": module_url, "agentPid": agent_pid});
        }
        self.post_message(&frame).await?;
        loop {
            let message = tokio::select! {
                biased;
                () = signal.cancelled() => return Err(ProcessError::Startup("JavaScript worker startup was cancelled".into())),
                message = self.next_message() => message?,
            };
            match message["type"].as_str() {
                Some("ready") => return Ok(()),
                Some("init-failed") => {
                    return Err(ProcessError::Startup(
                        message["error"]["message"]
                            .as_str()
                            .unwrap_or("JavaScript worker initialization failed")
                            .into(),
                    ));
                }
                _ => {}
            }
        }
    }
}
