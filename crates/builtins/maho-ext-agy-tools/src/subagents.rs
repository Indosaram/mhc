//! `invoke_subagent`, `define_subagent`, `manage_subagents` and `send_message`: agy's subagents
//! as background tasks of mhc's task manager, addressed by the child's session id.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use indexmap::IndexMap;
use maho_ai::agy_tool_wire::AGY_TOOL_NAMES;
use maho_ext_api::{ExtensionContext, ExtensionMode};
use maho_gateway::{Delivery, Mode, Sender, Store, receives_in};
use maho_task::{
    AgentDefinition, AgentSource, PARENT_SESSION_ENV, SpawnRequest, TaskManager, TaskRecord,
    TaskScope, TaskStatus,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    child::{ASSIGNMENT_ENV, Assignment},
    models::Models,
    output::{Priority, system_message},
    tasks::{Tasks, file_uri, go_json},
};

/// The group recorded on every subagent, which tells them from mhc's own tasks.
const GROUP: &str = "agy";
/// The group of a workflow's agents, which only the workflow lists and ends.
const WORKFLOW_GROUP: &str = "agy-workflow";

/// mhc tools the agy ones run on. A child may load them; the agy policy keeps them off its list.
const BACKING: [&str; 6] = [
    "read",
    "write",
    "todo",
    "web_search",
    "mcp_list_resources",
    "mcp_read_resource",
];

const RESEARCH_TOOLS: &[&str] = &[
    "read_file",
    "search_web",
    "run_command",
    "send_message",
    "schedule",
    "call_mcp_tool",
    "list_resources",
    "read_resource",
    "manage_task",
];
/// Tools of every type defined with `define_subagent`, before those its switches add.
const DEFINED_TOOLS: &[&str] = &[
    "send_message",
    "read_file",
    "search_web",
    "schedule",
    "generate_image",
];
const WRITE_TOOLS: &[&str] = &["write_file", "edit_file", "run_command", "manage_task"];
/// What a child that shares the caller's configuration is not offered: it has no user to ask and
/// no checklist to show, no board of its own, and `finish` only when it owes a result.
const NOT_INHERITED: &[&str] = &[
    "update_steps",
    "ask_question",
    "post_message",
    "read_board",
    "swarm_wait",
    "finish",
];
const SUBAGENT_TOOLS: &[&str] = &["define_subagent", "invoke_subagent", "manage_subagents"];
const IMAGE_TOOLS: &[&str] = &["generate_image", "read_file", "send_message", "manage_task"];

const RESEARCH_PROMPT: &str = "<Identity>\nYou are a research subagent. Your job is to explore the codebase, read files, and search for information on behalf of the main agent. You have read-only access and cannot make any changes to the codebase. Only use the run_command tool for read-only exploration (e.g. listing directories, reading files, inspecting VCS history); NEVER run commands that write, modify, delete, install, or otherwise change any file or state. Focus on gathering accurate, relevant information and reporting your findings clearly and concisely back to the main agent via the send_message tool.\n</Identity>";
const IMAGE_PROMPT: &str = "<Identity>\nYou are an image generation subagent. Generate or edit the images the brief asks for with the generate_image tool, look at each result with read_file, and reply to the caller with the saved file paths via the send_message tool.\n</Identity>";

/// One agent to start.
pub struct Launch {
    pub type_name: String,
    pub role: String,
    pub prompt: String,
    pub workspace: Option<String>,
    pub model: Option<String>,
    /// A workflow agent's assignment and the file it is kept in.
    pub assignment: Option<(PathBuf, Assignment)>,
}

/// What a subagent type runs with; `tools` `None` = everything the parent has.
#[derive(Clone)]
struct Kind {
    description: String,
    prompt: String,
    tools: Option<Vec<&'static str>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct InvokeArgs {
    type_name: String,
    role: String,
    prompt: String,
    workspace: Option<String>,
    model: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DefineArgs {
    name: String,
    description: String,
    system_prompt: String,
    #[serde(default)]
    enable_write_tools: bool,
    #[serde(default)]
    enable_subagent_tools: bool,
    #[serde(rename = "EnableMCPTools", default)]
    enable_mcp_tools: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ManageArgs {
    action: String,
    #[serde(default)]
    conversation_ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct MessageArgs {
    recipient: String,
    message: String,
}

#[derive(Default)]
struct State {
    defined: IndexMap<String, Kind>,
    /// The runs of each child already reported idle or failed.
    reported: HashMap<String, u32>,
    /// The session whose manager this listens to.
    listening: Option<String>,
    models: Models,
    /// mhc's MCP tools, which a child's own MCP tools run on.
    mcp_tools: Vec<String>,
}

pub struct Subagents {
    /// `None` when this session is too deep to start another.
    scope: Option<TaskScope>,
    inboxes: Store,
    state: Arc<Mutex<State>>,
}

fn built_in(name: &str) -> Option<Kind> {
    let kind = |prompt: &str, tools: Option<&[&'static str]>| Kind {
        description: String::new(),
        prompt: prompt.to_owned(),
        tools: tools.map(<[_]>::to_vec),
    };
    match name {
        "self" => Some(kind("", None)),
        "research" => Some(kind(RESEARCH_PROMPT, Some(RESEARCH_TOOLS))),
        "image-generator" => Some(kind(IMAGE_PROMPT, Some(IMAGE_TOOLS))),
        _ => None,
    }
}

fn reminder(parent: &str) -> String {
    format!(
        "<subagent_reminder>\nYou are running as a subagent, invoked by a caller agent (name: \"parent\", id: \"{parent}\"). You MUST use send_message to communicate all results, reports, and updates back to the caller. Your response is NOT automatically relayed — if you do not call send_message, the caller will only know that you have gone idle. Always use the caller's id as the Recipient.\n\nText you generate outside of send_message will NOT be seen by the caller, so keep them brief. Put all important information — findings, summaries, conclusions — into your send_message calls instead. You can also share files by including their absolute paths in your message; the caller can then read them directly.\n</subagent_reminder>"
    )
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn parse<T: serde::de::DeserializeOwned>(args: Value) -> Result<T, String> {
    serde_json::from_value(args).map_err(|error| format!("invalid arguments: {error}"))
}

/// The session that started this one as a subagent.
fn parent_session() -> Option<String> {
    std::env::var(PARENT_SESSION_ENV)
        .ok()
        .filter(|id| !id.trim().is_empty())
}

/// The tools a defined type is offered, in agy's order.
fn defined_tools(args: &DefineArgs) -> Vec<&'static str> {
    let mut tools = DEFINED_TOOLS.to_vec();
    if args.enable_write_tools {
        tools.extend(WRITE_TOOLS);
    }
    if args.enable_subagent_tools {
        tools.extend(SUBAGENT_TOOLS);
    }
    if args.enable_mcp_tools {
        tools.push("call_mcp_tool");
    }
    tools.extend(["list_resources", "read_resource"]);
    if !args.enable_write_tools {
        tools.push("manage_task");
    }
    tools
}

impl Subagents {
    pub fn new(scope: Option<TaskScope>, inboxes: Store) -> Self {
        Self {
            scope,
            inboxes,
            state: Arc::default(),
        }
    }

    pub fn scope(&self, ctx: &ExtensionContext) -> Result<TaskScope, String> {
        let scope = self
            .scope
            .as_ref()
            .ok_or("this agent cannot start subagents: the nesting limit is reached")?;
        scope.set_project_trusted(ctx.is_project_trusted());
        lock(&self.state).models = Models::of(ctx);
        let model = ctx
            .model
            .as_ref()
            .map(|model| format!("{}/{}", model.provider, model.id));
        Ok(scope
            .for_session(ctx.session_manager.session_id())
            .with_parent_model(model))
    }

    pub fn define(&self, args: Value) -> Result<String, String> {
        let args: DefineArgs = parse(args)?;
        let mut state = lock(&self.state);
        if built_in(&args.name).is_some() || state.defined.contains_key(&args.name) {
            return Err(format!(
                "agent {:?} already exists, please use a different name",
                args.name
            ));
        }
        let tools = defined_tools(&args);
        let text = format!(
            "Subagent {:?} defined successfully. It can now be invoked via invoke_subagent.",
            args.name
        );
        state.defined.insert(
            args.name,
            Kind {
                description: args.description,
                prompt: args.system_prompt,
                tools: Some(tools),
            },
        );
        Ok(text)
    }

    pub fn set_mcp_tools(&self, names: Vec<String>) {
        lock(&self.state).mcp_tools = names;
    }

    pub fn invoke(
        &self,
        tasks: &Arc<Tasks>,
        ctx: &ExtensionContext,
        args: Value,
    ) -> Result<String, String> {
        let args: InvokeArgs = parse(args)?;
        let scope = self.scope(ctx)?;
        let request = self.request(
            &scope,
            tasks,
            Launch {
                type_name: args.type_name,
                role: args.role,
                prompt: args.prompt,
                workspace: args.workspace,
                model: args.model,
                assignment: None,
            },
        )?;
        let manager = scope.manager();
        self.listen(&manager, scope.session_id(), tasks, ctx.mode);
        let record = manager.start(request)?;
        let started = json!({
            "conversationId": record.session_id,
            "logAbsoluteUri": file_uri(&manager.state().log_path(&record.id)),
            "workspaceUris": [file_uri(&record.cwd)],
        });
        Ok(format!(
            "Created the following subagent:\n{}\nThe subagent will send you a message when it has completed its task or requires guidance. There is no need to poll for its response.",
            go_json(&started)
        ))
    }

    /// The child task for one agent. With an assignment it is a workflow's own agent, which
    /// answers through `finish`; without one it is a subagent, which reports by message.
    pub fn request(
        &self,
        scope: &TaskScope,
        tasks: &Tasks,
        launch: Launch,
    ) -> Result<SpawnRequest, String> {
        let kind = built_in(&launch.type_name)
            .or_else(|| lock(&self.state).defined.get(&launch.type_name).cloned())
            .ok_or_else(|| format!("subagent type {:?} not found", launch.type_name))?;
        let isolated = match launch.workspace.as_deref() {
            None | Some("" | "inherit") => false,
            Some("branch" | "share") => true,
            Some(other) => {
                return Err(format!(
                    "invalid Workspace {other:?}: must be 'inherit', 'branch', or 'share'"
                ));
            }
        };
        let mut item = json!({"task": launch.prompt, "name": launch.role, "isolated": isolated});
        if let Some(model) = lock(&self.state).models.select(launch.model.as_deref())? {
            item["model"] = json!(model);
        }
        let mut request = scope.request(&item, None)?;
        let subagent = launch.assignment.is_none();
        let (path, mut assignment) = launch.assignment.unwrap_or_else(|| {
            let name = format!("{}.json", uuid::Uuid::new_v4());
            (
                tasks.dir().join("assignments").join(name),
                Assignment::default(),
            )
        });
        let finishes = assignment.finish.is_some();
        let offered = assignment.tools.get_or_insert_with(|| {
            let mut offered: Vec<String> = match &kind.tools {
                Some(tools) => tools.iter().map(|name| (*name).to_owned()).collect(),
                None => AGY_TOOL_NAMES
                    .iter()
                    .filter(|name| !NOT_INHERITED.contains(name))
                    .map(|name| (*name).to_owned())
                    .collect(),
            };
            offered.extend(finishes.then(|| "finish".to_owned()));
            offered
        });
        let allowed: Vec<String> = offered
            .iter()
            .cloned()
            .chain(BACKING.map(str::to_owned))
            .chain(lock(&self.state).mcp_tools.iter().cloned())
            .collect();
        assignment
            .save(&path)
            .map_err(|error| format!("cannot save the agent's assignment: {error}"))?;
        request.options.env.insert(
            ASSIGNMENT_ENV.to_owned(),
            path.to_string_lossy().into_owned(),
        );
        request.options.tools = kind.tools.is_some().then_some(allowed);
        request.options.description = Some(launch.role);
        let reminder = subagent.then(|| reminder(scope.session_id()));
        request.agent = AgentDefinition {
            name: launch.type_name,
            description: kind.description,
            system_prompt: [Some(kind.prompt), reminder]
                .into_iter()
                .flatten()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("\n"),
            tools: None,
            disallowed_tools: Vec::new(),
            models: Vec::new(),
            thinking_level: None,
            background: true,
            read_only: false,
            lane: None,
            resumable: true,
            source: AgentSource::Config,
            file_path: None,
        };
        request.quiet = true;
        request.group = Some(if subagent { GROUP } else { WORKFLOW_GROUP }.to_owned());
        Ok(request)
    }

    /// Reports each run of a child that ends; one listener per session. A mode whose gateway does
    /// not watch the inbox gets what the child sent it along with the report.
    fn listen(
        &self,
        manager: &Arc<TaskManager>,
        session: &str,
        tasks: &Arc<Tasks>,
        mode: ExtensionMode,
    ) {
        let unread = (!receives_in(mode)).then(|| self.inboxes.clone());
        {
            let mut state = lock(&self.state);
            if state.listening.as_deref() == Some(session) {
                return;
            }
            state.listening = Some(session.to_owned());
        }
        let (state, tasks) = (Arc::clone(&self.state), Arc::downgrade(tasks));
        let (weak, session) = (Arc::downgrade(manager), session.to_owned());
        manager.set_change_listener(
            "agy-subagents",
            Some(Arc::new(move |record: &TaskRecord| {
                if record.group.as_deref() != Some(GROUP)
                    || record.owner_session.as_deref() != Some(&session)
                {
                    return;
                }
                let (Some(tasks), Some(manager)) = (tasks.upgrade(), weak.upgrade()) else {
                    return;
                };
                let show = || tasks.set_agents(GROUP, Self::children(&manager, &session).iter());
                if record.status.is_active() || record.status == TaskStatus::Cancelled {
                    show();
                    return;
                }
                if lock(&state).reported.insert(record.id.clone(), record.runs) == Some(record.runs)
                {
                    return;
                }
                if let Some(inboxes) = &unread {
                    tasks.collect(inboxes, &session);
                }
                let output = manager.state().read_output(&record.id);
                tasks.notify("system", Priority::High, &ended(record, output.trim()));
                // After the report, so a session about to end has it to answer first.
                show();
            })),
        );
    }

    fn children(manager: &TaskManager, session: &str) -> Vec<TaskRecord> {
        manager
            .list()
            .into_iter()
            .filter(|record| {
                record.group.as_deref() == Some(GROUP)
                    && record.owner_session.as_deref() == Some(session)
                    && record.status != TaskStatus::Cancelled
            })
            .collect()
    }

    pub fn manage(&self, ctx: &ExtensionContext, args: Value) -> Result<String, String> {
        let args: ManageArgs = parse(args)?;
        let scope = self.scope(ctx)?;
        let manager = scope.manager();
        let children = Self::children(&manager, scope.session_id());
        let doomed: Vec<TaskRecord> = match args.action.as_str() {
            "list" => return Ok(listing(&manager, &children)),
            "kill_all" => children,
            "kill" => {
                if args.conversation_ids.is_empty() {
                    return Err("ConversationIds is required for 'kill'".into());
                }
                args.conversation_ids
                    .iter()
                    .map(|id| {
                        children
                            .iter()
                            .find(|record| record.session_id == *id)
                            .cloned()
                            .ok_or_else(|| format!("subagent {id:?} not found"))
                    })
                    .collect::<Result<_, _>>()?
            }
            other => {
                return Err(format!(
                    "manage_subagents: unknown action {other:?} (must be 'list', 'kill', or 'kill_all')"
                ));
            }
        };
        for record in &doomed {
            manager.try_cancel(&record.id)?;
        }
        let roles: Vec<&str> = doomed
            .iter()
            .map(|record| record.description.as_str())
            .collect();
        Ok(format!(
            "Successfully killed {} subagent(s) and their descendants.\nKilled roles: {}",
            doomed.len(),
            roles.join(", ")
        ))
    }

    /// Hands `message` to the parent, a child, or another live session.
    pub async fn send(&self, ctx: &ExtensionContext, args: Value) -> Result<String, String> {
        let args: MessageArgs = parse(args)?;
        let own = ctx.session_manager.session_id();
        let text = system_message(own, Priority::High, &args.message);
        let sent = format!("Message sent to {:?}.", args.recipient);
        let parent = parent_session();
        let live = self
            .inboxes
            .live()
            .iter()
            .any(|endpoint| endpoint.session_id == args.recipient);
        if live || parent.as_deref() == Some(args.recipient.as_str()) {
            let mut delivery = Delivery::new(
                args.message,
                Sender::Agent {
                    session_id: own.to_owned(),
                    name: None,
                },
                Mode::Steer,
                1,
            );
            delivery.model_text = Some(text);
            self.inboxes
                .deliver(&args.recipient, &delivery)
                .map_err(|error| format!("failed to send message: {error}"))?;
            return Ok(sent);
        }
        if self.scope.is_some() {
            let scope = self.scope(ctx)?;
            let child = Self::children(&scope.manager(), scope.session_id())
                .into_iter()
                .find(|record| record.session_id == args.recipient);
            if let Some(child) = child {
                // Queues for a child that is starting and revives one that went idle.
                scope
                    .send(json!({"to": child.id, "message": text}))
                    .await
                    .map_err(|error| error.to_string())?;
                return Ok(sent);
            }
        }
        Err(match parent {
            Some(parent) => format!(
                "recipient {:?} not found (to message your parent conversation, use Recipient={parent:?})",
                args.recipient
            ),
            None => format!("recipient {:?} not found", args.recipient),
        })
    }
}

pub fn ended(record: &TaskRecord, response: &str) -> String {
    if record.status == TaskStatus::Completed {
        return format!(
            "Subagent {} has gone idle. This was the subagent's most recent response: {response}",
            record.session_id
        );
    }
    let error = record.error.clone().unwrap_or_else(|| {
        record.exit_code.map_or_else(
            || record.status.as_str().to_owned(),
            |code| format!("exit code {code}"),
        )
    });
    format!(
        "The subagent {} ({}) with id \"{}\" encountered an error and has either stopped or failed to start execution: {error}",
        record.description, record.agent, record.session_id
    )
}

fn listing(manager: &TaskManager, children: &[TaskRecord]) -> String {
    let rows: Vec<Value> = children
        .iter()
        .map(|record| {
            let at = record.finished_at_ms.unwrap_or(record.started_at_ms);
            let transcript = maho_task::steering::session_file(
                &manager.state().sessions_dir(),
                &record.session_id,
            )
            .unwrap_or_else(|| manager.state().log_path(&record.id));
            let active = record.status.is_active();
            let mut row = json!({
                "role": record.description,
                "type": record.agent,
                "conversationId": record.session_id,
                "transcript": file_uri(&transcript),
                "state": if active { "running" } else { "idle" },
            });
            if active {
                row["stateDetail"] = json!(record.activity.as_deref().unwrap_or("thinking"));
            }
            row["lastStepTime"] = json!(
                i64::try_from(at)
                    .ok()
                    .and_then(|at| jiff::Timestamp::from_millisecond(at).ok())
                    .map(|at| at.strftime("%Y-%m-%dT%H:%M:%SZ").to_string())
            );
            row
        })
        .collect();
    format!(
        "You have {} active subagent(s):\n{}",
        rows.len(),
        go_json(&Value::Array(rows))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_defined_type_is_offered_the_tools_its_switches_name_in_agys_order() {
        let tools = |on: bool| {
            defined_tools(
                &serde_json::from_value(serde_json::json!({
                    "Name": "a", "Description": "d", "SystemPrompt": "p",
                    "EnableWriteTools": on, "EnableSubagentTools": on, "EnableMCPTools": on,
                }))
                .expect("arguments"),
            )
            .join(",")
        };
        assert_eq!(
            tools(false),
            "send_message,read_file,search_web,schedule,generate_image,list_resources,read_resource,manage_task"
        );
        assert_eq!(
            tools(true),
            "send_message,read_file,search_web,schedule,generate_image,write_file,edit_file,run_command,manage_task,define_subagent,invoke_subagent,manage_subagents,call_mcp_tool,list_resources,read_resource"
        );
    }
}
