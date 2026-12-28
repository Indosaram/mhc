//! `run_command`: mhc's shell launch (its shell, environment scrubbing and sandbox) with agy's
//! wait-then-background behavior.

use std::{
    io::Write,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use maho_ai::utils::abort::AbortSignal;
use maho_ext_api::ExtensionContext;
use maho_ext_terminal::{
    manager::{TerminalManager, stop_shared},
    runtime_session::TerminalCompletionHandle,
    settings::load_session_settings,
    shared::FOREGROUND_ENV_OVERRIDES,
    tools::{
        bash::{SESSION_SPAWN_DELETIONS, session_env_overrides},
        spawn::command_options,
    },
};
use maho_tools::ansi::strip_ansi;
use serde::Deserialize;
use serde_json::Value;

use crate::{
    child::ASSIGNMENT_ENV,
    output::Priority,
    tasks::{NewTask, TaskControl, TaskSlot, Tasks},
};

#[derive(Deserialize)]
struct Args {
    #[serde(rename = "CommandLine")]
    command_line: String,
    #[serde(rename = "toolSummary")]
    summary: String,
    #[serde(rename = "WaitMsBeforeAsync")]
    wait_ms: u64,
    #[serde(rename = "IsDaemon", default)]
    daemon: bool,
    #[serde(rename = "NotificationTimeoutSeconds")]
    notify_after: Option<u64>,
}

type Manager = Arc<Mutex<TerminalManager>>;

/// The shell this session's commands run in, by name.
pub fn shell_name(ctx: &ExtensionContext) -> Option<String> {
    let (_, policy) = load_session_settings(ctx);
    let launch = command_options("", Some(&ctx.cwd), &policy).ok()?;
    std::path::Path::new(&launch.options.command)
        .file_stem()
        .map(|name| name.to_string_lossy().into_owned())
}

#[derive(Default)]
pub struct Commands {
    manager: Manager,
}

struct RunningCommand {
    manager: Manager,
    session: String,
}

impl TaskControl for RunningCommand {
    fn stop(&self) {
        let (manager, session) = (Arc::clone(&self.manager), self.session.clone());
        tokio::spawn(async move { stop(&manager, &session).await });
    }

    fn send_input(&self, input: &str) -> Result<(), String> {
        self.manager
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&self.session)
            .ok_or("the command has exited")?
            .write(input.as_bytes())
            .map_err(|error| error.to_string())
    }
}

async fn stop(manager: &Manager, session: &str) {
    if let Err(error) = stop_shared(manager, session).await {
        maho_ext_api::diagnostic(&format!("agy command did not stop: {error}"));
    }
}

/// Stops the command if the call is dropped before it settled or moved to the background.
struct Foreground {
    running: Option<RunningCommand>,
}

impl Drop for Foreground {
    fn drop(&mut self) {
        if let Some(running) = &self.running {
            running.stop();
        }
    }
}

impl Commands {
    pub async fn run(
        &self,
        tasks: &Arc<Tasks>,
        ctx: &ExtensionContext,
        signal: Option<AbortSignal>,
        args: Value,
    ) -> Result<String, String> {
        let args: Args =
            serde_json::from_value(args).map_err(|error| format!("invalid arguments: {error}"))?;
        let (settings, policy) = load_session_settings(ctx);
        let launch = command_options(&args.command_line, Some(&ctx.cwd), &policy)
            .map_err(|error| error.to_string())?;
        let mut options = launch
            .options
            .size(settings.default_cols as u16, settings.default_rows as u16);
        for key in SESSION_SPAWN_DELETIONS.iter().chain(&[ASSIGNMENT_ENV]) {
            options = options.env_remove(*key);
        }
        for (key, value) in session_env_overrides(Some(ctx)) {
            options = options.env(key, value);
        }
        for (key, value) in FOREGROUND_ENV_OVERRIDES {
            options = options.env(*key, *value);
        }
        let started = Instant::now();
        let (session, completion, (early, chunks)) = {
            let mut manager = self.manager.lock().unwrap_or_else(PoisonError::into_inner);
            manager.configure(&settings);
            let session = manager
                .create_with_runtime_options(
                    &args.command_line,
                    &launch.shell,
                    options,
                    settings.redact_secrets_in_output,
                )
                .map_err(|error| error.to_string())?;
            let runtime = manager
                .get(&session)
                .ok_or("the command's session is missing")?;
            let output = runtime
                .subscribe_output()
                .map_err(|error| error.to_string())?;
            if let Some(stdin) = &launch.stdin {
                runtime
                    .write(stdin.as_bytes())
                    .map_err(|error| error.to_string())?;
            }
            (session, runtime.completion_handle(), output)
        };
        let mut foreground = Foreground {
            running: Some(RunningCommand {
                manager: Arc::clone(&self.manager),
                session,
            }),
        };
        let aborted = async {
            match &signal {
                Some(signal) => signal.cancelled().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = exited(&completion) => {
                foreground.running = None;
                return Ok(tasks.bounded(&result_text(&completion)));
            }
            () = aborted => return Ok("Step was canceled".into()),
            () = tokio::time::sleep(Duration::from_millis(args.wait_ms.clamp(500, 10_000))) => {}
        }
        let Some(running) = foreground.running.take() else {
            return Err("the command's session is missing".into());
        };
        let slot = tasks
            .register(NewTask {
                tool_name: "run_command",
                summary: args.summary,
                description: args.command_line.clone(),
                awaited: !args.daemon,
                control: Arc::new(running),
                started,
            })
            .map_err(|error| {
                format!("run_command: failed to get step output directory: {error}")
            })?;
        let log = Log::open(&slot, early, chunks)
            .map_err(|error| format!("run_command: failed to open the task log: {error}"))?;
        let text = tasks.started_text(&slot);
        watch(
            Arc::clone(tasks),
            slot.id,
            args.command_line,
            args.notify_after.filter(|_| !args.daemon),
            completion,
            log,
        );
        Ok(text)
    }

    pub async fn shutdown(&self) {
        if let Err(error) = maho_ext_terminal::manager::teardown_shared(&self.manager).await {
            maho_ext_api::diagnostic(&format!("agy commands did not stop: {error}"));
        }
    }
}

/// The task's log file and the output still to come.
struct Log {
    file: std::fs::File,
    chunks: tokio::sync::mpsc::UnboundedReceiver<String>,
}

impl Log {
    fn open(
        slot: &TaskSlot,
        early: String,
        mut chunks: tokio::sync::mpsc::UnboundedReceiver<String>,
    ) -> std::io::Result<Self> {
        let mut file = std::fs::OpenOptions::new().append(true).open(&slot.log)?;
        file.write_all(strip_ansi(&early).as_bytes())?;
        while let Ok(chunk) = chunks.try_recv() {
            file.write_all(strip_ansi(&chunk).as_bytes())?;
        }
        Ok(Self { file, chunks })
    }

    fn append(&mut self, chunk: &str) {
        if let Err(error) = self.file.write_all(strip_ansi(chunk).as_bytes()) {
            maho_ext_api::diagnostic(&format!("agy task log write failed: {error}"));
        }
    }
}

fn watch(
    tasks: Arc<Tasks>,
    id: String,
    command: String,
    notify_after: Option<u64>,
    completion: TerminalCompletionHandle,
    mut log: Log,
) {
    tokio::spawn(async move {
        let overdue = async {
            match notify_after {
                Some(seconds) => tokio::time::sleep(Duration::from_secs(seconds)).await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(overdue);
        let mut overdue_reported = false;
        let mut open = true;
        loop {
            tokio::select! {
                biased;
                chunk = log.chunks.recv(), if open => match chunk {
                    Some(chunk) => log.append(&chunk),
                    None => open = false,
                },
                () = exited(&completion) => break,
                () = &mut overdue, if !overdue_reported => {
                    overdue_reported = true;
                    if let Some(seconds) = notify_after {
                        tasks.notify(
                            &id,
                            Priority::High,
                            &format!("Background command is still running after {seconds}s: {command}"),
                        );
                    }
                }
            }
        }
        while let Ok(chunk) = log.chunks.try_recv() {
            log.append(&chunk);
        }
        tasks.finish(&id, &result_text(&completion));
    });
}

async fn exited(completion: &TerminalCompletionHandle) {
    let mut exit = completion.exit_receiver();
    // A closed channel means the session is gone, which is an exit too.
    let _ = exit.wait_for(Option::is_some).await;
}

fn result_text(completion: &TerminalCompletionHandle) -> String {
    let code = completion
        .exit_result()
        .and_then(|exit| exit.exit_code)
        .unwrap_or(-1);
    let output = completion.full_output().unwrap_or_default();
    let output = strip_ansi(&output);
    if output.is_empty() {
        format!("Command exited with code {code}.\n\nNo output from the command.")
    } else {
        format!("Command exited with code {code}.\n\nCommand output:\n{output}")
    }
}
