//! Claude Code compatibility (`docs/cleanroom/specs/claude-code-compat.md`): Markdown commands from
//! `~/.claude/commands` and `<cwd>/.claude/commands`, installed plugins' commands and skills, and
//! the Claude skill roots, mounted as `<builtin:claude-compat>`. Plugin MCP servers are loaded by
//! `maho-ext-mcp`; plugin hooks by `maho-ext-hooks`.

pub mod discovery;
pub mod invoke;

use discovery::{ClaudeCommand, discover, untrusted_notice};
use invoke::{
    CommandHost, HostFuture, ModelOverrides, RESULT_MESSAGE_TYPE, TASK_TOOL, TaskOutcome,
    run_command,
};
use maho_ai::utils::abort::{AbortController, AbortSignal};
use maho_ext_api::{
    ContentBlock, CustomMessage, EventKind, EventResult, ExecuteToolOptions, Extension,
    ExtensionApi, ExtensionContext, ExtensionEvent, NotificationType, ResourcesDiscoverResult,
    SendMessageOptions, SendUserMessageOptions, StreamingBehavior, ToolContent, UserMessageContent,
};
use maho_ext_hooks::claude_plugins::ClaudeLocations;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

/// The `<builtin:claude-compat>` extension. `locations` overrides the Claude directory and home
/// (tests); `None` resolves them from the process environment at registration. `debug_log`
/// overrides the debug log that discovery and registration notes go to (tests); `None` is the
/// brand debug log.
#[derive(Clone, Debug, Default)]
pub struct ClaudeCompatExtension {
    pub locations: Option<ClaudeLocations>,
    pub debug_log: Option<PathBuf>,
}

impl ClaudeCompatExtension {
    pub fn from_env() -> Self {
        Self::default()
    }
}

/// The session effects over the extension API, for one command invocation.
struct ApiHost<'a> {
    api: &'a ExtensionApi,
    ctx: &'a ExtensionContext,
}

fn model_ref(model: &maho_ai::model::Model) -> String {
    format!("{}/{}", model.provider, model.id)
}

impl CommandHost for ApiHost<'_> {
    fn notify(&self, message: &str, kind: NotificationType) {
        self.ctx.ui.notify(message, kind);
    }

    fn available_models(&self) -> Vec<String> {
        self.ctx
            .model_registry
            .get_available()
            .iter()
            .map(model_ref)
            .collect()
    }

    fn current_model(&self) -> Option<String> {
        self.ctx
            .current_model()
            .ok()
            .flatten()
            .as_ref()
            .map(model_ref)
    }

    fn has_task_tool(&self) -> bool {
        self.api.has_tool(TASK_TOOL).unwrap_or(false)
    }

    fn send_user_message(&self, text: String) -> Result<(), String> {
        self.api
            .send_user_message(
                UserMessageContent::Text(text),
                SendUserMessageOptions {
                    deliver_as: Some(StreamingBehavior::FollowUp),
                    expand_prompt_templates: false,
                },
            )
            .map_err(|error| error.message)
    }

    fn send_result(&self, text: String, details: Value) -> Result<(), String> {
        self.api
            .send_message(
                CustomMessage {
                    custom_type: RESULT_MESSAGE_TYPE.to_owned(),
                    content: vec![ToolContent::Text {
                        text,
                        audience: None,
                    }],
                    display: true,
                    details: Some(details),
                },
                SendMessageOptions {
                    trigger_turn: false,
                    deliver_as: None,
                },
            )
            .map_err(|error| error.message)
    }

    fn run_task(
        &self,
        params: Value,
        signal: AbortSignal,
    ) -> HostFuture<'_, Result<TaskOutcome, String>> {
        Box::pin(async move {
            let options = ExecuteToolOptions {
                signal: Some(signal),
                ..ExecuteToolOptions::default()
            };
            let result = self
                .api
                .execute_tool(TASK_TOOL, params, options)
                .await
                .map_err(|error| error.message)?;
            let text = result
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text(text) => Some(text.text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            Ok(TaskOutcome {
                text,
                is_error: result.is_error == Some(true),
            })
        })
    }

    fn switch_model<'a>(&'a self, model: &'a str) -> HostFuture<'a, Result<bool, String>> {
        Box::pin(async move {
            let (provider, id) = model
                .split_once('/')
                .ok_or_else(|| format!("{model} is not a provider/id reference"))?;
            let found = self
                .ctx
                .model_registry
                .find(provider, id)
                .ok_or_else(|| format!("{model} is not in the model registry"))?;
            // A session-only switch: the override and its revert never touch the saved default.
            self.api
                .set_session_model(found)
                .await
                .map_err(|error| error.message)
        })
    }

    fn wait_for_idle(&self) -> HostFuture<'_, ()> {
        Box::pin(self.ctx.wait_for_idle())
    }
}

struct State {
    locations: ClaudeLocations,
    /// `None` writes notes to the brand debug log.
    debug_log: Option<PathBuf>,
    /// Registration handle: commands are (re)registered after every discovery pass.
    registrar: Mutex<ExtensionApi>,
    /// Action handle for messages, tools and model switches while a command runs.
    actions: ExtensionApi,
    /// The commands of the last discovery pass, by registered name.
    current: Mutex<BTreeMap<String, ClaudeCommand>>,
    untrusted_notified: AtomicBool,
    overrides: ModelOverrides,
    running: Mutex<Vec<AbortController>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn retained(api: &ExtensionApi) -> ExtensionApi {
    ExtensionApi::new(
        api.registered.clone(),
        api.profile.clone(),
        api.events.clone(),
        api.runtime.clone(),
    )
}

impl State {
    /// Records a discovery or registration note in the debug log; these never reach stderr,
    /// which print and RPC runs hand to the caller.
    fn log(&self, line: &str) {
        let text = format!("claude-compat: {line}");
        match &self.debug_log {
            Some(path) => {
                maho_core::hidden_stdout_log::append_debug_log_entry_to(path, "debug", &text)
            }
            None => maho_core::hidden_stdout_log::append_debug_note(&text),
        }
    }

    /// Names Claude commands must not take: built-in interactive commands and every command the
    /// session already lists that is not one of ours (other extensions, prompt templates).
    fn taken_names(&self) -> BTreeSet<String> {
        let ours: BTreeSet<String> = lock(&self.current).keys().cloned().collect();
        let mut taken: BTreeSet<String> = maho_core::slash_commands::builtin_slash_commands()
            .into_iter()
            .map(|command| command.name.to_owned())
            .collect();
        if let Ok(commands) = self.actions.get_commands() {
            taken.extend(
                commands
                    .into_iter()
                    .map(|command| command.name)
                    .filter(|name| !ours.contains(name)),
            );
        }
        taken
    }

    fn register_commands(self: &Arc<Self>, commands: Vec<ClaudeCommand>) {
        let taken = self.taken_names();
        let mut api = lock(&self.registrar);
        if api.runtime.assert_active().is_err() {
            return;
        }
        // Rebuilt from scratch so a removed file drops out of the published list. When nothing is
        // left to publish the previous list stays, and its handlers report the removal on use.
        api.registered.commands.clear();
        api.registered.command_context_handlers.clear();
        api.registered.command_argument_completions.clear();
        let mut current = BTreeMap::new();
        for command in commands {
            if taken.contains(&command.name) {
                self.log(&format!(
                    "/{} from {} not registered: the name belongs to another command",
                    command.name,
                    command.file.display()
                ));
                continue;
            }
            let name = command.name.clone();
            let state = Arc::clone(self);
            let handler_name = name.clone();
            api.register_command(
                &name,
                Some(command.listing_description()),
                command.argument_hint.clone(),
                Arc::new(move |args, ctx| {
                    let state = Arc::clone(&state);
                    let name = handler_name.clone();
                    Box::pin(async move {
                        state.invoke(&name, args, ctx).await;
                        Ok(())
                    })
                }),
            );
            current.insert(name, command);
        }
        *lock(&self.current) = current;
    }

    async fn invoke(&self, name: &str, args: &str, ctx: &ExtensionContext) {
        let host = ApiHost {
            api: &self.actions,
            ctx,
        };
        let command = lock(&self.current).get(name).cloned();
        let Some(command) = command else {
            host.notify(
                &format!("/{name} no longer exists; run /reload to refresh the command list"),
                NotificationType::Warning,
            );
            return;
        };
        let controller = AbortController::new();
        lock(&self.running).push(controller.clone());
        // The command context's signal fires on a user abort while the command runs; it cancels a
        // routed task too.
        let watch = async {
            if let Some(signal) = ctx.signal.as_ref() {
                signal.cancelled().await;
                controller.abort(None);
            }
            std::future::pending::<()>().await;
        };
        let run = run_command(&host, &self.overrides, &command, args, controller.signal());
        let mut watch = std::pin::pin!(watch);
        let mut run = std::pin::pin!(run);
        std::future::poll_fn(|cx| {
            let _ = watch.as_mut().poll(cx);
            run.as_mut().poll(cx)
        })
        .await;
        lock(&self.running).retain(|running| !running.signal().same_signal(&controller.signal()));
    }

    fn rediscover(self: &Arc<Self>, cwd: &std::path::Path, ctx: &ExtensionContext) -> EventResult {
        let discovery = discover(&self.locations, cwd, ctx.is_project_trusted());
        for line in &discovery.log {
            self.log(line);
        }
        if !discovery.skipped_project_dirs.is_empty()
            && !self.untrusted_notified.swap(true, Ordering::SeqCst)
        {
            ctx.ui.notify(
                &untrusted_notice(&discovery.skipped_project_dirs),
                NotificationType::Info,
            );
        }
        self.register_commands(discovery.commands);
        if discovery.skill_roots.is_empty() {
            return EventResult::None;
        }
        EventResult::ResourcesDiscover(ResourcesDiscoverResult {
            skill_paths: discovery
                .skill_roots
                .iter()
                .map(|root| root.to_string_lossy().into_owned().into())
                .collect(),
            ..Default::default()
        })
    }
}

impl Extension for ClaudeCompatExtension {
    fn register(&self, api: &mut ExtensionApi) {
        let state = Arc::new(State {
            locations: self
                .locations
                .clone()
                .unwrap_or_else(ClaudeLocations::from_process_env),
            debug_log: self.debug_log.clone(),
            registrar: Mutex::new(retained(api)),
            actions: retained(api),
            current: Mutex::new(BTreeMap::new()),
            untrusted_notified: AtomicBool::new(false),
            overrides: ModelOverrides::default(),
            running: Mutex::new(Vec::new()),
        });

        let discover_state = Arc::clone(&state);
        api.on(
            EventKind::ResourcesDiscover,
            Arc::new(move |event, ctx| {
                let state = Arc::clone(&discover_state);
                Box::pin(async move {
                    let ExtensionEvent::ResourcesDiscover(event) = event else {
                        return Ok(EventResult::None);
                    };
                    let cwd = event.cwd.clone();
                    Ok(state.rediscover(&cwd, ctx))
                })
            }),
        );

        let settle_state = Arc::clone(&state);
        api.on(
            EventKind::AgentSettled,
            Arc::new(move |_event, ctx| {
                let state = Arc::clone(&settle_state);
                Box::pin(async move {
                    let host = ApiHost {
                        api: &state.actions,
                        ctx,
                    };
                    state.overrides.settle(&host).await;
                    Ok(EventResult::None)
                })
            }),
        );

        api.on(
            EventKind::SessionAbort,
            Arc::new(move |_event, _ctx| {
                let state = Arc::clone(&state);
                Box::pin(async move {
                    let running = lock(&state.running).clone();
                    for controller in running {
                        controller.abort(None);
                    }
                    Ok(EventResult::None)
                })
            }),
        );
    }
}
