//! `run_workflow`: a Python script that starts agents through mhc's task manager.
//!
//! The script runs in its own `python3` under `workflow.py`, started with the shell policy of
//! `run_command`. The two talk in JSON lines over the process's stdin and stdout; what the script
//! prints arrives on stderr.

use std::{
    collections::HashMap,
    io::Write,
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use maho_ai::utils::abort::AbortSignal;
use maho_ext_api::{ExtensionContext, SessionEntry};
use maho_ext_terminal::{settings::load_session_settings, tools::spawn::command_options};
use maho_task::{TaskManager, TaskRecord, TaskScope, TaskStatus};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
    sync::{Notify, mpsc, oneshot},
    task::AbortHandle,
};

use crate::{
    child::{Assignment, Finish},
    subagents::{Launch, Subagents},
    tasks::{NewTask, TaskControl, TaskSlot, Tasks},
};

const RUNTIME: &str = include_str!("workflow.py");
/// What agy adds to every prompt of a workflow agent.
const FINISH_REQUEST: &str = "\n\nWhen you are done, call the finish tool with your result.";
const MAX_WAIT_MS: u64 = 10_000;
/// How much of an agent's result its line in the workflow's log shows.
const RESULT_PREVIEW: usize = 117;
const STEP_OUTPUT_CHARS: usize = 200_000;

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Args {
    script: Option<String>,
    script_path: Option<PathBuf>,
    args: Option<Map<String, Value>>,
    #[serde(default)]
    description: String,
    cwd: Option<PathBuf>,
    #[serde(default)]
    wait_ms_before_async: u64,
}

/// What the script asked for, one per line of its output.
#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum Request {
    Log { message: String },
    Phase { name: String },
    Start { agent: u64, spec: Spec },
    Kill { agent: u64 },
    Agent { id: u64, agent: u64, spec: Spec },
    Turn { id: u64, agent: u64, spec: TurnSpec },
    Trajectory { id: u64 },
    Cancel { id: u64 },
    Done { error: Option<String> },
}

#[derive(Clone, Deserialize)]
struct Spec {
    prompt: String,
    #[serde(default)]
    schema: String,
    role: String,
    type_name: String,
    workspace: String,
    model: Option<String>,
}

#[derive(Deserialize)]
struct TurnSpec {
    prompt: String,
    schema: String,
}

struct Stop(Notify);

impl TaskControl for Stop {
    fn stop(&self) {
        self.0.notify_one();
    }
}

/// One agent of a running workflow and the conversation its turns share.
struct Agent {
    spec: Spec,
    multi_turn: bool,
    files: PathBuf,
    /// The task id once started, and the turns run; held for the length of a turn so turns queue.
    turns: tokio::sync::Mutex<(Option<String>, u32)>,
}

struct Workflow {
    scope: TaskScope,
    manager: Arc<TaskManager>,
    subagents: Arc<Subagents>,
    tasks: Arc<Tasks>,
    slot: TaskSlot,
    logs: Mutex<Vec<String>>,
}

/// Stops the run of an agent whose turn was dropped before it ended.
struct RunGuard<'a> {
    manager: &'a Arc<TaskManager>,
    task: Option<String>,
}

impl Drop for RunGuard<'_> {
    fn drop(&mut self) {
        if let Some(task) = &self.task
            && let Err(error) = self.manager.try_cancel(task)
        {
            maho_ext_api::diagnostic(&format!("run_workflow: {error}"));
        }
    }
}

pub async fn run_workflow(
    subagents: &Arc<Subagents>,
    tasks: &Arc<Tasks>,
    ctx: &ExtensionContext,
    signal: Option<AbortSignal>,
    args: Value,
) -> Result<String, String> {
    let args: Args =
        serde_json::from_value(args).map_err(|error| format!("invalid arguments: {error}"))?;
    let source = match (args.script, args.script_path) {
        (Some(_), Some(_)) => return Err("set only one of Script and ScriptPath".into()),
        (None, None) => return Err("one of Script and ScriptPath is required".into()),
        (Some(script), None) => script,
        (None, Some(path)) => std::fs::read_to_string(&path).map_err(|error| {
            format!(
                "failed to read workflow script {:?}: {error}",
                path.display().to_string()
            )
        })?,
    };
    let cwd = args.cwd.unwrap_or_else(|| ctx.cwd.clone());
    if !cwd.is_absolute() {
        return Err(format!(
            "invalid Cwd {:?}: must be an absolute path",
            cwd.display().to_string()
        ));
    }
    let scope = subagents.scope(ctx)?;
    let mut child = start(tasks, ctx, &cwd)?;
    let stop = Arc::new(Stop(Notify::new()));
    let slot = tasks
        .register(NewTask {
            tool_name: "run_workflow",
            summary: args.description.clone(),
            description: args.description.clone(),
            awaited: true,
            control: Arc::clone(&stop) as Arc<dyn TaskControl>,
            started: Instant::now(),
        })
        .map_err(|error| format!("failed to create the workflow log: {error}"))?;
    let mut steps = Vec::new();
    ctx.session_manager
        .for_each_entry(&mut |entry| push_steps(&mut steps, &entry));
    let job = json!({
        "source": source,
        "args": args.args.unwrap_or_default(),
        "conversation_id": tasks.conversation_id(),
        "step_index": steps.len(),
        "workspaces": [ctx.cwd],
    });
    let workflow = Arc::new(Workflow {
        manager: scope.manager(),
        scope,
        subagents: Arc::clone(subagents),
        tasks: Arc::clone(tasks),
        slot: slot.clone(),
        logs: Mutex::default(),
    });
    let description = args.description;
    let (result_tx, mut result_rx) = oneshot::channel();
    // Whoever takes this first reports the outcome: the call while it waits, else a notice.
    let runner = Arc::clone(&workflow);
    let stopped = Arc::clone(&stop);
    tokio::spawn(async move {
        let ended = tokio::select! {
            ended = runner.drive(&mut child, &job, &steps) => ended,
            () = stopped.0.notified() => Err("the workflow was stopped".into()),
        };
        // The process may still run when the drive ended early.
        let _ = child.start_kill();
        let _ = child.wait().await;
        let outcome = ended
            .and_then(|(error, output)| runner.outcome(&description, error.as_deref(), &output));
        if let Err(outcome) = result_tx.send(outcome) {
            match outcome {
                Ok(text) => runner.tasks.finish(&runner.slot.id, &text),
                Err(error) => runner.tasks.fail(&runner.slot.id, &error),
            }
        }
    });
    let wait = Duration::from_millis(args.wait_ms_before_async.min(MAX_WAIT_MS));
    let aborted = async {
        match &signal {
            Some(signal) => signal.cancelled().await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        biased;
        outcome = &mut result_rx => {
            tasks.close(&slot.id);
            outcome.map_err(|_| "the workflow runner ended without a result".to_owned())?
        }
        () = aborted => {
            stop.stop();
            tasks.close(&slot.id);
            Err("Tool execution was canceled".into())
        }
        () = tokio::time::sleep(wait) => {
            // Closing first makes a later result go to the notice; one already sent is taken here.
            result_rx.close();
            match result_rx.try_recv() {
                Ok(outcome) => {
                    tasks.close(&slot.id);
                    outcome
                }
                Err(_) => Ok(tasks.started_text(&slot)),
            }
        }
    }
}

/// The interpreter under the session's shell policy: its environment scrubbing and its sandbox.
fn start(tasks: &Tasks, ctx: &ExtensionContext, cwd: &std::path::Path) -> Result<Child, String> {
    let runtime = tasks.dir().join("workflow.py");
    std::fs::create_dir_all(tasks.dir())
        .and_then(|()| std::fs::write(&runtime, RUNTIME))
        .map_err(|error| format!("failed to write the workflow runtime: {error}"))?;
    let (_, policy) = load_session_settings(ctx);
    let interpreter = if cfg!(windows) { "python" } else { "python3" };
    let path = runtime.display().to_string();
    let command = format!("{interpreter} '{}'", path.replace('\'', "'\\''"));
    let launch =
        command_options(&command, Some(cwd), &policy).map_err(|error| error.to_string())?;
    if launch.stdin.is_some() {
        return Err("run_workflow needs a shell that takes its command as an argument".into());
    }
    let options = launch.options;
    let mut command = Command::new(&options.command);
    command
        .args(&options.args)
        .env_clear()
        .envs(options.env.iter().map(|(name, value)| (name, value)))
        .envs(
            options
                .non_utf8_env
                .iter()
                .map(|(name, value)| (name, value)),
        )
        .env("PYTHONIOENCODING", "utf-8")
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
        .spawn()
        .map_err(|error| format!("failed to start {interpreter}: {error}"))
}

type Ended = (Option<String>, String);

impl Workflow {
    /// Serves the script until it ends; its error, if any, and what it printed.
    async fn drive(
        self: &Arc<Self>,
        child: &mut Child,
        job: &Value,
        steps: &[Value],
    ) -> Result<Ended, String> {
        let (Some(mut stdin), Some(stdout), Some(mut stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err("the workflow interpreter has no pipes".into());
        };
        let printed = tokio::spawn(async move {
            let mut bytes = Vec::new();
            let _ = stderr.read_to_end(&mut bytes).await;
            String::from_utf8_lossy(&bytes).into_owned()
        });
        let (answers, mut outgoing) = mpsc::unbounded_channel::<Value>();
        let _ = answers.send(job.clone());
        let mut lines = BufReader::new(stdout).lines();
        let mut agents: HashMap<u64, Arc<Agent>> = HashMap::new();
        let mut running = Running::default();
        let error = loop {
            tokio::select! {
                Some(answer) = outgoing.recv() => {
                    // A failed write means the script is gone, which the next read reports.
                    let _ = stdin.write_all(format!("{answer}\n").as_bytes()).await;
                }
                line = lines.next_line() => {
                    let Ok(Some(line)) = line else {
                        break Some("workflow interpreter exited unexpectedly".to_owned());
                    };
                    let request = serde_json::from_str(&line)
                        .map_err(|error| format!("unreadable workflow request: {error}"))?;
                    match request {
                        Request::Log { message } => self.log(&message),
                        Request::Phase { name } => self.log(&format!("[phase] {name}")),
                        Request::Start { agent, spec } => {
                            agents.insert(agent, self.agent(agent, spec, true));
                        }
                        Request::Kill { agent } => {
                            running.0.retain(|_, (owner, task)| {
                                let ended = *owner == agent;
                                if ended {
                                    task.abort();
                                }
                                !ended
                            });
                            agents.remove(&agent);
                        }
                        Request::Agent { id, agent, spec } => {
                            let turn = TurnSpec {
                                prompt: spec.prompt.clone(),
                                schema: spec.schema.clone(),
                            };
                            let single = self.agent(agent, spec, false);
                            running.start(id, agent, self, single, turn, &answers);
                        }
                        Request::Turn { id, agent, spec } => {
                            let owner = agents
                                .get(&agent)
                                .ok_or("the workflow used an agent it had ended")?;
                            running.start(id, agent, self, Arc::clone(owner), spec, &answers);
                        }
                        Request::Trajectory { id } => {
                            let _ = answers.send(json!({"id": id, "result": steps}));
                        }
                        Request::Cancel { id } => {
                            if let Some((_, task)) = running.0.remove(&id) {
                                task.abort();
                            }
                        }
                        Request::Done { error } => break error,
                    }
                }
            }
        };
        drop(running);
        // A background process of the script can hold stderr open; do not wait for it.
        drop(stdin);
        let mut printed = printed;
        let output = tokio::select! {
            output = &mut printed => output.unwrap_or_default(),
            () = tokio::time::sleep(Duration::from_secs(2)) => {
                printed.abort();
                String::new()
            }
        };
        Ok((error, output))
    }

    fn agent(&self, number: u64, spec: Spec, multi_turn: bool) -> Arc<Agent> {
        let task = self.slot.id.rsplit('/').next().unwrap_or("task");
        Arc::new(Agent {
            spec,
            multi_turn,
            files: self
                .tasks
                .dir()
                .join("workflows")
                .join(task)
                .join(format!("agent-{number}")),
            turns: tokio::sync::Mutex::default(),
        })
    }

    fn log(&self, message: &str) {
        self.append(&format!("- {message}\n"));
        self.logs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("- {message}"));
    }

    fn append(&self, text: &str) {
        let written = std::fs::OpenOptions::new()
            .append(true)
            .open(&self.slot.log)
            .and_then(|mut file| file.write_all(text.as_bytes()));
        if let Err(error) = written {
            maho_ext_api::diagnostic(&format!("run_workflow log: {error}"));
        }
    }

    /// Runs one turn and returns the answer for the script, without its request id.
    async fn turn(&self, agent: &Agent, turn: TurnSpec) -> Value {
        let mut state = agent.turns.lock().await;
        state.1 += 1;
        let label = format!(
            "[agent:{}] {}",
            agent.spec.type_name,
            title(&agent.spec.role, &turn.prompt)
        );
        let (record, result) = match self.run_turn(agent, &mut state.0, turn).await {
            Ok(ran) => ran,
            Err(error) => {
                self.log(&format!("{label}: error: {error}"));
                return json!({"error": error});
            }
        };
        let conversation = &record.session_id;
        match result {
            Ok(result) => {
                let turns = if agent.multi_turn {
                    format!(", turn {}", state.1)
                } else {
                    String::new()
                };
                self.log(&format!(
                    "{label}: done{turns} ({conversation}): {}",
                    preview(&result.to_string())
                ));
                let count = |tokens: Option<u64>| tokens.unwrap_or_default();
                let (input, output, cached) = (
                    count(record.input_tokens),
                    count(record.output_tokens),
                    count(record.cache_read_tokens),
                );
                json!({
                    "result": result,
                    "conversation_id": conversation,
                    "tokens": {
                        "input_tokens": input,
                        "output_tokens": output,
                        "cache_read_tokens": cached,
                        "total_tokens": input + output + cached,
                    },
                })
            }
            Err(error) => {
                let error = format!("failed to run agent {conversation:?}: {error}");
                self.log(&format!("{label}: error ({conversation}): {error}"));
                json!({"error": error, "conversation_id": conversation})
            }
        }
    }

    async fn run_turn(
        &self,
        agent: &Agent,
        task: &mut Option<String>,
        turn: TurnSpec,
    ) -> Result<(TaskRecord, Result<Value, String>), String> {
        let schema: Value = serde_json::from_str(&turn.schema)
            .ok()
            .filter(Value::is_object)
            .ok_or_else(|| format!("agent: schema must be a JSON schema, got {:?}", turn.schema))?;
        let finish = Finish {
            schema,
            result: agent.files.join("result.json"),
        };
        let assignment = Assignment {
            finish: Some(finish.clone()),
            ..Assignment::default()
        };
        let path = agent.files.join("assignment.json");
        let record = if let Some(id) = task.as_deref() {
            // Keeps the tools the first turn settled on; only the result's schema is new.
            Assignment::load(&path)
                .and_then(|first| {
                    Assignment {
                        finish: Some(finish.clone()),
                        ..first
                    }
                    .save(&path)
                })
                .map_err(|error| format!("cannot save the agent's assignment: {error}"))?;
            let prompt = format!("{}{FINISH_REQUEST}", turn.prompt);
            self.manager.resume(id, Some(&prompt), true)?
        } else {
            let standing = agent.spec.prompt.trim();
            let prompt = if agent.multi_turn && !standing.is_empty() {
                format!("{standing}\n\n{}", turn.prompt)
            } else {
                turn.prompt.clone()
            };
            let prompt = format!("{prompt}{FINISH_REQUEST}");
            let request = self.subagents.request(
                &self.scope,
                &self.tasks,
                Launch {
                    type_name: agent.spec.type_name.clone(),
                    role: title(&agent.spec.role, &turn.prompt),
                    prompt,
                    workspace: Some(agent.spec.workspace.clone()),
                    model: agent.spec.model.clone(),
                    assignment: Some((path, assignment)),
                },
            )?;
            self.manager.start(request)?
        };
        *task = Some(record.id.clone());
        let mut guard = RunGuard {
            manager: &self.manager,
            task: Some(record.id.clone()),
        };
        let settled = self.manager.wait(&record.id, None).await.unwrap_or(record);
        guard.task = None;
        let result = if settled.status == TaskStatus::Completed {
            finish
                .take_result()
                .ok_or_else(|| "the agent ended without calling finish".to_owned())
        } else {
            Err(settled
                .error
                .clone()
                .unwrap_or_else(|| format!("the agent {}", settled.status.as_str())))
        };
        Ok((settled, result))
    }

    fn outcome(
        &self,
        description: &str,
        error: Option<&str>,
        output: &str,
    ) -> Result<String, String> {
        let output = output.trim_end();
        if !output.is_empty() {
            self.append(&format!("{output}\n"));
        }
        let mut text = match error {
            Some(error) => error.to_owned(),
            None => format!("Workflow \"{description}\" completed."),
        };
        let logs = self.logs.lock().unwrap_or_else(PoisonError::into_inner);
        if error.is_none() && !logs.is_empty() {
            text.push_str("\nLogs:\n");
            text.push_str(&logs.join("\n"));
        }
        if !output.is_empty() {
            text.push_str("\nOutput:\n");
            text.push_str(output);
        }
        if error.is_some() { Err(text) } else { Ok(text) }
    }
}

/// The requests being served, by id, with the agent each belongs to; dropped with the workflow.
#[derive(Default)]
struct Running(HashMap<u64, (u64, AbortHandle)>);

impl Running {
    fn start(
        &mut self,
        id: u64,
        number: u64,
        workflow: &Arc<Workflow>,
        agent: Arc<Agent>,
        turn: TurnSpec,
        answers: &mpsc::UnboundedSender<Value>,
    ) {
        let (workflow, answers) = (Arc::clone(workflow), answers.clone());
        let task = tokio::spawn(async move {
            let mut answer = workflow.turn(&agent, turn).await;
            answer["id"] = json!(id);
            let _ = answers.send(answer);
        });
        self.0.insert(id, (number, task.abort_handle()));
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        for (_, task) in self.0.values() {
            task.abort();
        }
    }
}

fn title(role: &str, prompt: &str) -> String {
    if role.is_empty() {
        prompt.trim().lines().next().unwrap_or_default().to_owned()
    } else {
        role.to_owned()
    }
}

fn preview(result: &str) -> String {
    match result.char_indices().nth(RESULT_PREVIEW) {
        Some((end, _)) if result.chars().count() > RESULT_PREVIEW + 3 => {
            format!("{}...", &result[..end])
        }
        _ => result.to_owned(),
    }
}

/// Adds what one session entry is to `trajectory()`: messages, and tool calls with their results.
fn push_steps(steps: &mut Vec<Value>, entry: &SessionEntry) {
    let message = &entry.data["message"];
    let text = || text_of(&message["content"]);
    let mut push = |mut step: Value| {
        step["index"] = json!(steps.len());
        steps.push(step);
    };
    match message["role"].as_str() {
        Some("user") => push(json!({"type": "USER_INPUT", "status": "DONE", "text": text()})),
        Some("custom") => push(json!({"type": "SYSTEM_MESSAGE", "status": "DONE", "text": text()})),
        Some("assistant") => {
            push(json!({"type": "PLANNER_RESPONSE", "status": "DONE", "text": text()}));
            for call in message["content"].as_array().into_iter().flatten() {
                if call["type"] == "toolCall" {
                    push(json!({
                        "type": "GENERIC",
                        "status": "RUNNING",
                        "tool": call["name"],
                        "args": call["arguments"],
                        "output": null,
                        "call": call["id"],
                    }));
                }
            }
        }
        Some("toolResult") => {
            let output: String = text().chars().take(STEP_OUTPUT_CHARS).collect();
            if let Some(step) = steps
                .iter_mut()
                .rev()
                .find(|step| step["call"] == message["toolCallId"])
            {
                let failed = message["isError"] == true;
                step["status"] = json!(if failed { "ERROR" } else { "DONE" });
                step["output"] = json!(output);
            }
        }
        _ => {}
    }
}

fn text_of(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        _ => content
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_result_is_shown_by_its_start() {
        assert_eq!(preview(&"a".repeat(120)), "a".repeat(120));
        assert_eq!(preview(&"a".repeat(121)), format!("{}...", "a".repeat(117)));
    }
}
