//! The conversation's background tasks: commands, schedules and workflows under one `task-N`
//! numbering, listed and stopped by `manage_task` and reported to the model when they end.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use indexmap::IndexMap;
use maho_ext_api::{
    CustomMessage, DeliverAs, ExtensionApi, ExtensionContext, MessageDeliveryReceipt,
    SendMessageOptions, ToolContent,
};
use maho_gateway::{Receiver, Store};
use maho_task::TaskRecord;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::output::{Priority, bound_result, duration, log_tail, system_message, system_notice};

/// Opens the result of a call whose work goes on in the background.
pub const STARTED: &str = "Tool is running as a background task with task id: ";
const NOTICE_TYPE: &str = "maho-agy:notification";
/// Lies in the session's directory while anything runs, so it is there after an abrupt end.
const RUNNING_MARK: &str = "running";
const RESTART_NOTICE: &str = "[Notice] All your subagents and background tasks have been stopped due to server restart. If you want a subagent to continue working, it needs to be revived by sending it a new message. If resuming work, please check on status and restart as needed.";
const WAKE_SOURCE_STATE_EVENT: &str = "wake_source_state";

/// What `manage_task` can do to one kind of task.
pub trait TaskControl: Send + Sync {
    fn stop(&self);
    fn send_input(&self, _input: &str) -> Result<(), String> {
        Err("manage_task send_input action does not accept input".into())
    }
}

pub struct NewTask {
    pub tool_name: &'static str,
    pub summary: String,
    pub description: String,
    /// Whether a one-shot run must stay up for this task's notice.
    pub awaited: bool,
    pub control: Arc<dyn TaskControl>,
    /// When its work began, which is before it was a task for a command that outlived its wait.
    pub started: Instant,
}

struct Task {
    tool_name: &'static str,
    summary: String,
    description: String,
    started_at: jiff::Timestamp,
    started: Instant,
    log: PathBuf,
    awaited: bool,
    done: bool,
    control: Arc<dyn TaskControl>,
}

struct State {
    session: String,
    dir: PathBuf,
    next: u64,
    tasks: IndexMap<String, Task>,
    in_flight: Vec<(String, MessageDeliveryReceipt)>,
    /// The agents at work, by who started them, as wake-source items.
    agents: BTreeMap<&'static str, Vec<Value>>,
}

/// Called with the sender of every message handed to the model.
type ArrivalListener = Arc<dyn Fn(&str) + Send + Sync>;

pub struct Tasks {
    sender: ExtensionApi,
    state: Mutex<State>,
    arrivals: Mutex<Option<ArrivalListener>>,
    receiver: Receiver,
}

/// Where a task was registered: its id for the model and the log it writes.
#[derive(Clone, Debug)]
pub struct TaskSlot {
    pub id: String,
    pub log: PathBuf,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ManageArgs {
    action: String,
    task_id: Option<String>,
    input: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ListedTask<'a> {
    task_id: &'a str,
    tool_name: &'a str,
    tool_summary: &'a str,
    description: &'a str,
    start_time: String,
    log_uri: String,
}

impl Tasks {
    pub fn new(sender: ExtensionApi) -> Self {
        Self {
            sender,
            state: Mutex::new(State {
                session: String::new(),
                dir: PathBuf::new(),
                next: 1,
                tasks: IndexMap::new(),
                in_flight: Vec::new(),
                agents: BTreeMap::new(),
            }),
            arrivals: Mutex::new(None),
            receiver: Receiver::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn on_arrival(&self, listener: ArrivalListener) {
        *self.arrivals.lock().unwrap_or_else(PoisonError::into_inner) = Some(listener);
    }

    /// Points the registry at the session's files; numbering continues past earlier runs' logs.
    pub fn bind(&self, ctx: &ExtensionContext) {
        let session = ctx.session_manager.session_id().to_owned();
        let dir = ctx
            .session_manager
            .get_session_dir()
            .filter(|dir| dir.is_absolute())
            .unwrap_or_else(std::env::temp_dir)
            .join("extensions/agy")
            .join(&session);
        let mut state = self.state();
        if state.session == session {
            return;
        }
        state.next = 1 + last_number(&dir.join("tasks"));
        state.session = session;
        state.dir = dir;
    }

    pub fn conversation_id(&self) -> String {
        self.state().session.clone()
    }

    /// The directory a tool of this extension may keep files of this conversation in.
    pub fn dir(&self) -> PathBuf {
        self.state().dir.clone()
    }

    /// Registers a running task and creates its log.
    pub fn register(&self, task: NewTask) -> io::Result<TaskSlot> {
        let slot = {
            let mut state = self.state();
            let number = state.next;
            state.next += 1;
            let dir = state.dir.join("tasks");
            fs::create_dir_all(&dir)?;
            let slot = TaskSlot {
                id: format!("{}/task-{number}", state.session),
                log: dir.join(format!("task-{number}.log")),
            };
            fs::write(&slot.log, "")?;
            state.tasks.insert(
                slot.id.clone(),
                Task {
                    tool_name: task.tool_name,
                    summary: task.summary,
                    description: task.description,
                    started_at: jiff::Timestamp::now(),
                    started: task.started,
                    log: slot.log.clone(),
                    awaited: task.awaited,
                    done: false,
                    control: task.control,
                },
            );
            slot
        };
        self.publish();
        Ok(slot)
    }

    /// What the call that started `slot` returns.
    pub fn started_text(&self, slot: &TaskSlot) -> String {
        let description = self
            .state()
            .tasks
            .get(&slot.id)
            .map(|task| task.description.clone())
            .unwrap_or_default();
        let mut text = format!(
            "{STARTED}{}\nTask Description: {description}\nTask logs are available at: {}",
            slot.id,
            file_uri(&slot.log)
        );
        let log = fs::read(&slot.log).unwrap_or_default();
        if !log.is_empty() {
            text.push_str("\nLog output:\n");
            text.push_str(&log_tail(&String::from_utf8_lossy(&log)));
        }
        text
    }

    /// Ends a task that ran to completion and tells the model its result. A task already stopped
    /// has been reported.
    pub fn finish(&self, id: &str, result: &str) {
        if let Some((elapsed, log)) = self.settle(id) {
            let result = format!("Duration: {}\n{result}", duration(elapsed));
            self.report(id, "finished", &result, &log);
        }
    }

    /// Ends a task that could not run to completion and tells the model why.
    pub fn fail(&self, id: &str, error: &str) {
        if let Some((_, log)) = self.settle(id) {
            let result = format!("Encountered error in tool execution: {error}");
            self.report(id, "failed", &result, &log);
        }
    }

    fn report(&self, id: &str, outcome: &str, result: &str, log: &Path) {
        self.notify(
            id,
            Priority::High,
            &format!(
                "Task id \"{id}\" {outcome} with result:\n{}\nLog: {}",
                self.bounded(result),
                file_uri(log)
            ),
        );
    }

    /// Ends a task without a notice: its last message to the model was the outcome.
    pub fn close(&self, id: &str) {
        self.settle(id);
    }

    fn cancel(&self, id: &str) -> bool {
        let control = self
            .state()
            .tasks
            .get(id)
            .filter(|task| !task.done)
            .map(|task| Arc::clone(&task.control));
        let (Some(control), Some((_, log))) = (control, self.settle(id)) else {
            return false;
        };
        control.stop();
        self.notify(
            id,
            Priority::Low,
            &format!(
                "Task id \"{id}\" was canceled with result:\nTool execution was canceled\nLog: {}",
                file_uri(&log)
            ),
        );
        true
    }

    fn settle(&self, id: &str) -> Option<(Duration, PathBuf)> {
        let settled = {
            let mut state = self.state();
            let task = state.tasks.get_mut(id).filter(|task| !task.done)?;
            task.done = true;
            (task.started.elapsed(), task.log.clone())
        };
        self.publish();
        Some(settled)
    }

    /// Stops everything without telling the model; the session is ending.
    pub fn stop_all(&self) {
        let controls: Vec<_> = self
            .state()
            .tasks
            .values_mut()
            .filter_map(|task| {
                let running = !std::mem::replace(&mut task.done, true);
                running.then(|| Arc::clone(&task.control))
            })
            .collect();
        for control in controls {
            control.stop();
        }
    }

    /// The result as the model may see it, with the whole text on disk when it had to be cut.
    pub fn bounded(&self, text: &str) -> String {
        let path = {
            let mut state = self.state();
            let number = state.next;
            state.next += 1;
            state
                .dir
                .join("steps")
                .join(number.to_string())
                .join("output.txt")
        };
        let shown = bound_result(text, &file_uri(&path));
        if shown != text
            && let Err(error) = path
                .parent()
                .map_or(Ok(()), fs::create_dir_all)
                .and_then(|()| fs::write(&path, text))
        {
            maho_ext_api::diagnostic(&format!("agy tool output was not saved: {error}"));
        }
        shown
    }

    /// Tells the model something in the turn that runs.
    pub fn tell(&self, text: &str) {
        let sent = self.sender.send_message(
            CustomMessage {
                custom_type: NOTICE_TYPE.into(),
                content: vec![ToolContent::text(system_notice(text))],
                display: false,
                details: None,
            },
            SendMessageOptions {
                trigger_turn: true,
                deliver_as: Some(DeliverAs::Steer),
            },
        );
        if let Err(error) = sent {
            maho_ext_api::diagnostic(&format!("agy notification failed: {error}"));
        }
    }

    /// Hands the model a message on `sender`'s behalf and wakes it.
    pub fn notify(&self, sender: &str, priority: Priority, content: &str) {
        let sent = self.sender.send_message_with_receipt(
            CustomMessage {
                custom_type: NOTICE_TYPE.into(),
                content: vec![ToolContent::text(system_message(sender, priority, content))],
                display: false,
                details: Some(json!({"sender": sender})),
            },
            SendMessageOptions {
                trigger_turn: priority == Priority::High,
                deliver_as: Some(match priority {
                    Priority::High => DeliverAs::Steer,
                    Priority::Low => DeliverAs::NextTurn,
                }),
            },
        );
        match sent {
            Ok(receipt) => {
                let mut state = self.state();
                state
                    .in_flight
                    .retain(|(_, receipt)| receipt.outcome().is_none());
                state.in_flight.push((sender.to_owned(), receipt));
            }
            Err(error) => {
                maho_ext_api::diagnostic(&format!("agy notification failed: {error}"));
                return;
            }
        }
        let listener = self
            .arrivals
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(listener) = listener {
            listener(sender);
        }
    }

    /// Hands over the messages waiting in `session`'s inbox.
    pub fn collect(&self, inboxes: &Store, session: &str) {
        self.receiver
            .poll_once(inboxes, session, &|message, options| {
                self.sender
                    .send_message(message, options)
                    .map_err(|error| error.message)
            });
    }

    /// Whether a message matching `wanted` waits for the model's next request.
    pub fn has_undelivered(&self, wanted: impl Fn(&str) -> bool) -> bool {
        self.state()
            .in_flight
            .iter()
            .any(|(sender, receipt)| receipt.outcome().is_none() && wanted(sender))
    }

    pub fn manage(&self, args: Value) -> Result<String, String> {
        let args: ManageArgs =
            serde_json::from_value(args).map_err(|error| format!("invalid arguments: {error}"))?;
        if args.action == "list" {
            return Ok(self.list());
        }
        if args.action != "send_input" && args.input.is_some() {
            return Err(format!(
                "manage_task {} action does not accept input",
                args.action
            ));
        }
        let id = args.task_id.ok_or("TaskId is required")?;
        let id = self.resolve(&id)?;
        match args.action.as_str() {
            "status" => Ok(self.status(&id)),
            "kill" if self.cancel(&id) => Ok(format!("Task {id:?} cancelled.")),
            "kill" => Ok(format!(
                "Task {id:?} is not running (status: DONE); nothing to kill."
            )),
            "send_input" => {
                let input = args
                    .input
                    .ok_or_else(|| format!("Input is required for the {:?} action", args.action))?;
                let control = self
                    .state()
                    .tasks
                    .get(&id)
                    .filter(|task| !task.done)
                    .map(|task| Arc::clone(&task.control))
                    .ok_or_else(|| format!("task {id:?} is not running"))?;
                control.send_input(&input)?;
                Ok(format!("Input sent to task {id:?}."))
            }
            other => Err(format!("unknown action {other:?}")),
        }
    }

    /// A task by its id, or by its `task-N` part.
    fn resolve(&self, id: &str) -> Result<String, String> {
        let state = self.state();
        let full = format!("{}/{id}", state.session);
        [id, full.as_str()]
            .into_iter()
            .find(|id| state.tasks.contains_key(*id))
            .map(str::to_owned)
            .ok_or_else(|| format!("task {id:?} not found"))
    }

    fn list(&self) -> String {
        let state = self.state();
        let running: Vec<_> = state
            .tasks
            .iter()
            .filter(|(_, task)| !task.done)
            .map(|(id, task)| ListedTask {
                task_id: id,
                tool_name: task.tool_name,
                tool_summary: &task.summary,
                description: &task.description,
                start_time: task.started_at.strftime("%Y-%m-%dT%H:%M:%SZ").to_string(),
                log_uri: file_uri(&task.log),
            })
            .collect();
        if running.is_empty() {
            return "No background tasks are currently running.".into();
        }
        format!(
            "You have {} background task(s) currently running:\n{}",
            running.len(),
            go_json(&json!(running))
        )
    }

    fn status(&self, id: &str) -> String {
        let (done, log) = {
            let state = self.state();
            let task = &state.tasks[id];
            (task.done, task.log.clone())
        };
        let mut text = format!(
            "Task: {id}\nStatus: {}\nLog: {}\n",
            if done { "DONE" } else { "RUNNING" },
            file_uri(&log)
        );
        let output = fs::read(&log).unwrap_or_default();
        if !output.is_empty() {
            text.push_str(&format!(
                "Log output:\n{}",
                log_tail(&String::from_utf8_lossy(&output))
            ));
            if let Some(quiet) = fs::metadata(&log)
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
            {
                text.push_str(&format!("\nLast progress: {} ago\n", duration(quiet)));
            }
        }
        text
    }

    /// Names the agents at work for `kind`, which the session waits for as it does for tasks.
    pub fn set_agents<'a>(
        &self,
        kind: &'static str,
        at_work: impl Iterator<Item = &'a TaskRecord>,
    ) {
        let items: Vec<Value> = at_work
            .filter(|record| record.status.is_active())
            .map(|record| {
                json!({
                    "id": record.id,
                    "description": record.description,
                    "startedAtMs": record.started_at_ms,
                })
            })
            .collect();
        let before = self.state().agents.insert(kind, items.clone());
        if before.unwrap_or_default() != items {
            self.publish();
        }
    }

    /// Tells a session that had work running when its last process ended that the work is gone.
    pub fn tell_of_restart(&self) {
        let running = self.dir().join(RUNNING_MARK);
        if running.is_file() {
            self.notify("system", Priority::Low, RESTART_NOTICE);
            let _ = fs::remove_file(running);
        }
    }

    fn publish(&self) {
        let (mut items, mut awaited, agents, mark) = {
            let state = self.state();
            let running = || state.tasks.iter().filter(|(_, task)| !task.done);
            (
                running()
                    .map(|(id, task)| {
                        json!({
                            "id": id,
                            "description": task.description,
                            "startedAtMs": task.started_at.as_millisecond(),
                        })
                    })
                    .collect::<Vec<_>>(),
                running().filter(|(_, task)| task.awaited).count(),
                state.agents.values().flatten().cloned().collect::<Vec<_>>(),
                state.dir.join(RUNNING_MARK),
            )
        };
        awaited += agents.len();
        items.extend(agents);
        // Only a hint for the next process, so failing to leave it is no failure of the task.
        let _ = if items.is_empty() {
            fs::remove_file(mark)
        } else {
            fs::write(mark, "")
        };
        // A task can end after the runtime that started it was replaced; its state is then moot.
        let _ = self.sender.events.try_emit(
            WAKE_SOURCE_STATE_EVENT,
            &json!({
                "source": "agy-tasks",
                "activeCount": items.len(),
                "awaitedCount": awaited,
                "items": items,
            }),
        );
    }
}

pub fn file_uri(path: &Path) -> String {
    let path = path.to_string_lossy().replace('\\', "/");
    if path.starts_with('/') {
        format!("file://{path}")
    } else {
        format!("file:///{path}")
    }
}

/// JSON as Go's encoder writes it: `<`, `>` and `&` escaped.
pub fn go_json(value: &Value) -> String {
    value
        .to_string()
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
}

fn last_number(dir: &Path) -> u64 {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            entry
                .file_name()
                .to_str()?
                .strip_prefix("task-")?
                .strip_suffix(".log")?
                .parse()
                .ok()
        })
        .max()
        .unwrap_or(0)
}
