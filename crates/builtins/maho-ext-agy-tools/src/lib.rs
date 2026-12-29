//! The tool set of the Antigravity CLI (agy 1.6.4), offered to Gemini models in place of mhc's own.
//! Names, schemas, arguments and replies are agy's; the work is done by mhc's file tools, shell,
//! task manager, web search and question dialog. `maho_core`'s active-tool policy decides when the
//! set is in force (`maho_ai::agy_tool_wire`).

mod ask;
mod child;
mod command;
mod edit;
mod files;
mod host;
mod image;
mod mcp;
mod media;
mod models;
mod output;
mod read;
mod review;
mod review_view;
mod schedule;
mod search;
mod spreadsheet;
mod steps;
mod subagents;
mod swarm;
mod tasks;
mod transcript;
mod validate;
mod workflow;

use std::{
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::{Duration, Instant},
};

pub use child::paints;
use maho_ai::agy_tool_wire::{offer_only, offered_tool_names};
use maho_ai::utils::abort::AbortSignal;
use maho_ext_api::{
    AgentToolResult, BeforeAgentStartEventResult, ContentBlock, CustomMessage, EventKind,
    EventResult, Extension, ExtensionApi, ExtensionContext, ExtensionEvent, ExtensionFailure,
    ExtensionHandlerOptions, ExtensionRuntime, FlagValue, ToolContent, ToolDefinition, ToolError,
};
use maho_gateway::Store;
use maho_task::TaskExtension;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    child::{Assignment, FINISH_DESCRIPTION, Finish},
    command::Commands,
    host::{Host, Reply},
    models::Models,
    schedule::Schedules,
    subagents::Subagents,
    swarm::Swarm,
    tasks::Tasks,
};

/// A result that took at least this long opens with the time it took.
const SHOWN_DURATION: Duration = Duration::from_secs(10);
const BOARD_TOOLS: [&str; 3] = ["post_message", "read_board", "swarm_wait"];
const SKILLS: [(&str, &str, &str); 2] = [
    (
        "run-workflow",
        "how to write a script for the run_workflow tool",
        include_str!("skills/run-workflow.md"),
    ),
    (
        "swarm",
        "how to coordinate a swarm; for when the user invokes /swarm",
        include_str!("skills/swarm.md"),
    ),
];

#[derive(Clone, Deserialize)]
struct Declaration {
    name: String,
    description: String,
    parameters: Value,
}

static DECLARATIONS: LazyLock<Vec<Declaration>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("declarations.json")).expect("bundled declarations")
});

fn declaration(name: &str) -> Declaration {
    DECLARATIONS
        .iter()
        .find(|declaration| declaration.name == name)
        .cloned()
        .expect("a bundled declaration")
}

pub struct AgyTools {
    /// Starts the subagents.
    pub tasks: TaskExtension,
    /// Carries messages between sessions.
    pub inboxes: Store,
}

/// One session's agy state.
struct Session {
    runtime: ExtensionRuntime,
    tasks: Arc<Tasks>,
    schedules: Arc<Schedules>,
    commands: Commands,
    subagents: Arc<Subagents>,
    swarm: Arc<Swarm>,
    finish: Option<Finish>,
    /// Registers the declarations that are only known, or only due, later in the session.
    late: Mutex<ExtensionApi>,
    board_offered: Mutex<bool>,
    mcp_offered: Mutex<bool>,
}

/// A tool's reply, and whether the turn ends with it.
type Outcome = Result<(Reply, bool), String>;

impl Session {
    async fn run(
        &self,
        name: &str,
        call_id: &str,
        args: Value,
        signal: Option<AbortSignal>,
        ctx: &ExtensionContext,
    ) -> Outcome {
        self.tasks.bind(ctx);
        let host = Host {
            runtime: self.runtime.clone(),
            signal: signal.clone(),
        };
        let text = match name {
            "read_file" => return Ok((files::read_file(&host, ctx, args).await?, false)),
            "write_file" => {
                return Ok((
                    files::change(&host, ctx, &self.tasks.dir(), args, true).await?,
                    false,
                ));
            }
            "edit_file" => {
                return Ok((
                    files::change(&host, ctx, &self.tasks.dir(), args, false).await?,
                    false,
                ));
            }
            "call_mcp_tool" => {
                return Ok((
                    mcp::call_mcp_tool(
                        &host,
                        &self.servers().map_err(|error| error.message)?,
                        args,
                    )
                    .await?,
                    false,
                ));
            }
            "list_resources" => {
                return Ok((
                    mcp::list_resources(
                        &host,
                        &self.tasks,
                        &self.servers().map_err(|error| error.message)?,
                        args,
                    )
                    .await?,
                    false,
                ));
            }
            "read_resource" => {
                return Ok((
                    mcp::read_resource(
                        &host,
                        &self.tasks,
                        &self.servers().map_err(|error| error.message)?,
                        args,
                    )
                    .await?,
                    false,
                ));
            }
            "swarm_wait" => {
                let (text, ends) = self.swarm.wait(args)?;
                return Ok((Reply::text(text), ends));
            }
            "run_command" => self.commands.run(&self.tasks, ctx, signal, args).await,
            "manage_task" => self.tasks.manage(args),
            "update_steps" => steps::update_steps(&host, args).await,
            "send_message" => self.subagents.send(ctx, args).await,
            "schedule" => self.schedules.run(&self.tasks, args),
            "invoke_subagent" => self.subagents.invoke(&self.tasks, ctx, args),
            "define_subagent" => self.subagents.define(args),
            "manage_subagents" => self.subagents.manage(ctx, args),
            "search_web" => search::search_web(&host, args)
                .await
                .map(|text| self.tasks.bounded(&text)),
            "run_workflow" => {
                workflow::run_workflow(&self.subagents, &self.tasks, ctx, signal, args).await
            }
            "swarm" => self.swarm.run(&self.runtime, ctx, signal, args).await,
            "post_message" => self.swarm.post_message(args),
            "read_board" => self.swarm.read_board(args),
            "ask_question" => {
                if self.runtime.get_flag("no-ask-user") == Some(FlagValue::Boolean(true)) {
                    return Err(ask::TURNED_OFF.into());
                }
                ask::ask_question(call_id, ctx, signal, args).await
            }
            "generate_image" => {
                image::generate_image(call_id, &self.tasks, ctx, signal, args).await
            }
            "finish" => match &self.finish {
                // Its result is the run's last word.
                Some(finish) => return Ok((Reply::text(finish.run(&args)?), true)),
                None => Err("this agent owes no result".into()),
            },
            other => Err(format!("unknown tool {other:?}")),
        }?;
        Ok((Reply::text(text), false))
    }

    fn servers(&self) -> Result<mcp::Servers, ExtensionFailure> {
        Ok(mcp::servers(self.late().get_all_tools()?))
    }

    fn late(&self) -> std::sync::MutexGuard<'_, ExtensionApi> {
        self.late.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn started(self: &Arc<Self>, ctx: &ExtensionContext) -> Result<(), ExtensionFailure> {
        self.tasks.bind(ctx);
        let mut command = declaration("run_command");
        if let Some(shell) = command::shell_name(ctx) {
            command.description = command_description(&command.description, &shell);
        }
        let mut invoke = declaration("invoke_subagent");
        invoke.parameters["properties"]["Model"]["enum"] = json!(Models::of(ctx).choices());
        let mut late = self.late();
        for declaration in [command, invoke] {
            register(&mut late, self, declaration)?;
        }
        drop(late);
        self.tasks.tell_of_restart();
        review_view::show_waiting(ctx, &self.tasks.dir());
        if self.swarm.active_for(ctx) {
            self.swarm.attach(ctx).map_err(ExtensionFailure::new)?;
        }
        Ok(())
    }

    /// Offers the board's tools from the first turn that begins with a board.
    fn offer_board(self: &Arc<Self>) -> Result<(), ExtensionFailure> {
        let mut offered = self
            .board_offered
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if *offered || !self.swarm.active() {
            return Ok(());
        }
        for name in BOARD_TOOLS {
            register(&mut self.late(), self, declaration(name))?;
        }
        *offered = true;
        Ok(())
    }

    /// Offers the MCP tools once a server has tools, and returns the section that lists them.
    fn offer_mcp(self: &Arc<Self>, agent_dir: &Path) -> Result<Option<String>, ExtensionFailure> {
        let servers = self.servers()?;
        if servers.is_empty() {
            return Ok(None);
        }
        self.subagents.set_mcp_tools(
            servers
                .values()
                .flatten()
                .map(|(_, tool)| tool.name.clone())
                .collect(),
        );
        let mut offered = self
            .mcp_offered
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !*offered {
            for name in mcp::MCP_TOOLS {
                register(&mut self.late(), self, declaration(name))?;
            }
            *offered = true;
        }
        Ok(offered_tool_names()
            .contains(&"call_mcp_tool")
            .then(|| mcp::section(&agent_dir.join("mcp"), &servers))
            .flatten())
    }
}

fn operating_system() -> &'static str {
    match std::env::consts::OS {
        "macos" => "mac",
        other => other,
    }
}

fn command_description(original: &str, shell: &str) -> String {
    original.replacen(
        "Operating System: mac. Shell: zsh.",
        &format!("Operating System: {}. Shell: {shell}.", operating_system()),
        1,
    )
}

fn register(
    api: &mut ExtensionApi,
    session: &Arc<Session>,
    declaration: Declaration,
) -> Result<(), ExtensionFailure> {
    let Declaration {
        name,
        description,
        parameters,
    } = declaration;
    let schema = parameters.clone();
    let mut definition = ToolDefinition::new(
        &name,
        &description,
        parameters,
        Arc::new(|_| {
            Box::pin(async { Err(ToolError::Message("Extension context required".into())) })
        }),
    );
    definition.prepare_arguments = Some(Arc::new(move |args| {
        validate::check(&schema, &args).map_err(ToolError::Message)?;
        Ok(args)
    }));
    let session = Arc::downgrade(session);
    api.register_tool_with_extension_context(
        definition,
        Arc::new(move |call_id, args, signal, _, ctx| {
            let (session, name) = (session.upgrade(), name.clone());
            Box::pin(async move {
                let session =
                    session.ok_or_else(|| ExtensionFailure::new("the session has ended"))?;
                let started = Instant::now();
                Ok(match session.run(&name, call_id, args, signal, ctx).await {
                    Ok((mut reply, ends)) => {
                        let elapsed = started.elapsed();
                        if elapsed >= SHOWN_DURATION
 && !matches!(reply.content.first(), Some(ContentBlock::Text(first)) if first.text.starts_with(tasks::STARTED))
                            && let Some(ContentBlock::Text(first)) = reply.content.first_mut()
                        {
                            first.text =
                                format!("Duration: {}\n{}", output::duration(elapsed), first.text);
                        }
                        let mut result = AgentToolResult::text("");
                        result.content = reply.content;
                        result.terminate = ends.then_some(true);
                        result
                    }
                    Err(error) => {
                        let mut result = AgentToolResult::text(format!(
                            "Encountered error in tool execution: {error}"
                        ));
                        result.is_error = Some(true);
                        result
                    }
                })
            })
        }),
    )
}

/// Writes the guides the tool descriptions refer to where `read_file` can open them.
fn skill_paths(agent_dir: &Path) -> Option<Vec<(&'static str, &'static str, PathBuf)>> {
    let root = agent_dir
        .join("cache")
        .join(format!("agy-tools-{}", env!("CARGO_PKG_VERSION")));
    std::fs::create_dir_all(root.parent()?).ok()?;
    maho_ext_api::private_dir::create_private_dir(&root)?;
    SKILLS
        .iter()
        .map(|(name, purpose, text)| {
            let path = root.join(format!("{name}.md"));
            if std::fs::read_to_string(&path).ok().as_deref() != Some(text) {
                std::fs::write(&path, text).ok()?;
            }
            Some((*name, *purpose, path))
        })
        .collect()
}

fn skills_note(agent_dir: &Path) -> Option<String> {
    let mut note = String::from(
        "\n\nGuides for your tools; read one with read_file before you first need it:",
    );
    for (name, purpose, path) in skill_paths(agent_dir)? {
        note.push_str(&format!("\n- {name} ({}): {purpose}", path.display()));
    }
    Some(note)
}

fn turn_start(
    session: &Arc<Session>,
    event: &maho_ext_api::BeforeAgentStartEvent,
    ctx: &ExtensionContext,
) -> Result<EventResult, ExtensionFailure> {
    if !event.offers_agy_tools() {
        return Ok(EventResult::None);
    }
    session.tasks.bind(ctx);
    let artifacts = include_str!("artifacts.md").replace(
        "<appDataDir>/brain/<conversation-id>",
        &session.tasks.dir().to_string_lossy(),
    );
    let notes = [
        Some(format!("\n\n{}", artifacts.trim_end())),
        session.offer_mcp(&ctx.agent_dir)?,
        skills_note(&ctx.agent_dir),
    ];
    let notes: String = notes.into_iter().flatten().collect();
    let system_prompt = Some(format!("{}{notes}", event.system_prompt));
    let mut message = None;
    if !event.preview {
        session.offer_board()?;
        message = session
            .swarm
            .turn_started(event.trigger == "prompt")
            .map(|text| CustomMessage {
                custom_type: "agy-board".into(),
                content: vec![ToolContent::text(output::system_notice(&text))],
                display: false,
                details: None,
            });
    }
    Ok(EventResult::BeforeAgentStart(BeforeAgentStartEventResult {
        system_prompt_parts: None,
        message,
        system_prompt,
    }))
}

impl Extension for AgyTools {
    fn register(&self, api: &mut ExtensionApi) {
        let assignment = Assignment::of_this_process().unwrap_or_default();
        if let Some(tools) = &assignment.tools {
            offer_only(tools.clone());
        }
        let own_api = || {
            ExtensionApi::new(
                api.registered.clone(),
                api.profile.clone(),
                api.events.clone(),
                api.runtime.clone(),
            )
        };
        let tasks = Arc::new(Tasks::new(own_api()));
        let schedules = Arc::new(Schedules::default());
        schedules.listen(&tasks);
        let subagents = Arc::new(Subagents::new(self.tasks.scope(api), self.inboxes.clone()));
        let paints = paints();
        let sender = Arc::new(own_api());
        let session = Arc::new(Session {
            runtime: api.runtime.clone(),
            swarm: Arc::new(Swarm::new(
                assignment.seat,
                Arc::clone(&tasks),
                Arc::clone(&subagents),
            )),
            tasks,
            schedules,
            commands: Commands::default(),
            subagents,
            finish: assignment.finish,
            late: Mutex::new(own_api()),
            board_offered: Mutex::new(false),
            mcp_offered: Mutex::new(false),
        });
        let mut declarations: Vec<Declaration> = DECLARATIONS
            .iter()
            .filter(|declaration| {
                let name = declaration.name.as_str();
                !BOARD_TOOLS.contains(&name)
                    && !mcp::MCP_TOOLS.contains(&name)
                    && (name != "generate_image" || paints)
            })
            .cloned()
            .collect();
        if let Some(finish) = &session.finish {
            declarations.push(Declaration {
                name: "finish".into(),
                description: FINISH_DESCRIPTION.into(),
                parameters: finish.parameters(),
            });
        }
        for declaration in declarations {
            register(api, &session, declaration)
                .unwrap_or_else(|error| std::panic::panic_any(error));
        }
        let reviewed = Arc::clone(&session);
        api.register_command(
            "artifact",
            Some("View and review artifacts".into()),
            None,
            Arc::new(move |_, ctx| {
                let sender = Arc::clone(&sender);
                reviewed.tasks.bind(ctx);
                let artifacts = reviewed.tasks.dir();
                Box::pin(async move { review_view::open(ctx, sender, artifacts).await })
            }),
        );
        let at_start = Arc::clone(&session);
        api.on(
            EventKind::SessionStart,
            Arc::new(move |_, ctx| {
                let started = at_start.started(ctx);
                Box::pin(async move { started.map(|()| EventResult::None) })
            }),
        );
        let at_turn = Arc::clone(&session);
        // After the MCP extension, whose servers have connected by then.
        api.on_with_options(
            EventKind::BeforeAgentStart,
            Arc::new(move |event, ctx| {
                let result = match event {
                    ExtensionEvent::BeforeAgentStart(event) => turn_start(&at_turn, event, ctx),
                    _ => Ok(EventResult::None),
                };
                Box::pin(async move { result })
            }),
            ExtensionHandlerOptions {
                run_last: true,
                ..Default::default()
            },
        );
        let at_rest = Arc::clone(&session);
        api.on(
            EventKind::AgentSettled,
            Arc::new(move |_, _| {
                at_rest.swarm.turn_ended();
                Box::pin(async { Ok(EventResult::None) })
            }),
        );
        api.on(
            EventKind::SessionShutdown,
            Arc::new(move |_, _| {
                let session = Arc::clone(&session);
                Box::pin(async move {
                    session.swarm.detach();
                    session.tasks.stop_all();
                    session.commands.shutdown().await;
                    Ok(EventResult::None)
                })
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_ai::agy_tool_wire::AGY_TOOL_NAMES;

    /// The digest agy's own request had: names, descriptions and schemas, in order.
    #[test]
    fn declarations_cover_the_set_in_its_order() {
        let declared: Vec<&str> = DECLARATIONS
            .iter()
            .map(|declaration| declaration.name.as_str())
            .filter(|name| *name != "generate_image")
            .collect();
        let expected: Vec<&str> = AGY_TOOL_NAMES
            .into_iter()
            .filter(|name| *name != "finish")
            .collect();
        assert_eq!(declared, expected);
    }

    #[test]
    fn the_command_tool_names_this_machine() {
        let original = declaration("run_command").description;
        let text = command_description(&original, "fish");
        assert!(text.contains(&format!(
            "Operating System: {}. Shell: fish.",
            operating_system()
        )));
        assert_eq!(
            text.len() + "maczsh".len(),
            original.len() + operating_system().len() + 4
        );
    }
}
