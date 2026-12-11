//! The `<builtin:skills>` extension: bundled root, disabled filtering, `skill` tool, `/skill`.

use crate::bare_command::{BareCommandOutcome, resolve_bare_skill_command};
use crate::bare_completion::{BareSkillCompletion, bare_candidates};
use crate::commit_attribution::{AttributionSettings, apply_attribution, attribution_trigger};
use crate::root::{NoticeContext, RootResolver};
use crate::{TOOL_NAME, detail_text, disabled_skills, filter_prompt, list_text, run_skill_tool};
use maho_ext_api::{
    AgentToolResult, BeforeAgentStartEventResult, EventKind, EventResult, Extension, ExtensionApi,
    ExtensionContext, ExtensionEvent, InputEventResult, InputSource, NotificationType,
    ResourcesDiscoverResult, ToolDefinition, ToolError, ToolResultEventResult,
};
use maho_tui::autocomplete::AutocompleteProvider;
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;

/// The skills extension. `bundled_root` is an explicit directory handed in by code: it always
/// wins over the environment. `None` resolves the root through `resolver` at each use, so the
/// override check and its once-per-process notice apply to every consumer.
#[derive(Clone, Debug, Default)]
pub struct SkillsExtension {
    pub bundled_root: Option<PathBuf>,
    pub resolver: RootResolver,
}

impl SkillsExtension {
    /// The extension resolving the bundled root of this process.
    pub fn from_env() -> Self {
        Self::default()
    }

    /// The bundled root, as `/skill`, the `skill` tool and `resources_discover` all see it.
    pub fn root(&self, notices: &NoticeContext<'_>) -> Option<PathBuf> {
        self.resolver.resolve(self.bundled_root.as_deref(), notices)
    }

    /// [`Self::root`] with the notice context of `ctx`: its logger (else the diagnostic sink)
    /// and, when the session has a UI, an error notification.
    pub fn root_for(&self, ctx: &ExtensionContext) -> Option<PathBuf> {
        let log = |message: &str| match &ctx.logger {
            Some(logger) => logger.error(message, None),
            None => maho_ext_api::diagnostic(&format!("skills: error: {message}")),
        };
        let ui = |message: &str| ctx.ui.notify(message, NotificationType::Error);
        self.root(&NoticeContext {
            log: &log,
            ui: ctx.has_ui.then_some(&ui as &dyn Fn(&str)),
        })
    }
}

fn definition() -> ToolDefinition {
    let mut definition = ToolDefinition::new(
        TOOL_NAME,
        "Load an available skill by name: returns its SKILL.md instructions (front matter removed) together with the skill directory that its relative paths resolve against. Pass `<skill>/<relative path>` to read a file or list a directory inside the skill (no absolute paths, no `..`). Optional `arguments` are appended as the user's extra instructions.",
        json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "Skill name from the available skills list, optionally followed by /<relative path> inside the skill directory"},
                "arguments": {"type": "string", "description": "Extra instructions for the skill (optional)"}
            },
            "required": ["name"]
        }),
        Arc::new(|_| {
            Box::pin(async { Err(ToolError::Message("Extension context required".into())) })
        }),
    );
    "Skill".clone_into(&mut definition.label);
    definition.prompt_snippet = Some("Load a skill's instructions or one of its files".into());
    definition.prompt_guidelines = Some(vec![
        "Load a skill with the skill tool whenever its description matches the task; resolve the skill's relative paths against the skill directory it reports.".into(),
    ]);
    definition
}

impl Extension for SkillsExtension {
    fn register(&self, api: &mut ExtensionApi) {
        let this = Arc::new(self.clone());
        // `get_commands` lives on the session runtime; the context carries no command catalog.
        let runtime = api.runtime.clone();
        let completion_runtime = api.runtime.clone();
        let tool = Arc::clone(&this);
        if let Err(error) = api.register_tool_with_extension_context(
            definition(),
            Arc::new(move |_id, params, _signal, _update, ctx| {
                let tool = Arc::clone(&tool);
                Box::pin(async move {
                    // Same resolver as `/skill` and discovery: an invalid override is reported
                    // here too (once per process).
                    let _root = tool.root_for(ctx);
                    let skills = ctx.get_system_prompt_options().skills;
                    let disabled = disabled_skills(&ctx.cwd);
                    let outcome = run_skill_tool(&skills, &disabled, &params);
                    let mut result = AgentToolResult::text(outcome.text);
                    result.details = outcome.details;
                    if outcome.is_error {
                        result.is_error = Some(true);
                    }
                    Ok(result)
                })
            }),
        ) {
            maho_ext_api::diagnostic(&format!("skills: {error}"));
        }

        let discover = Arc::clone(&this);
        api.on(
            EventKind::ResourcesDiscover,
            Arc::new(move |_event, ctx| {
                let discover = Arc::clone(&discover);
                Box::pin(async move {
                    Ok(match discover.root_for(ctx) {
                        Some(root) => EventResult::ResourcesDiscover(ResourcesDiscoverResult {
                            skill_paths: vec![root.to_string_lossy().into_owned().into()],
                            ..Default::default()
                        }),
                        None => EventResult::None,
                    })
                })
            }),
        );

        api.on(
            EventKind::ToolResult,
            Arc::new(|event, ctx| {
                Box::pin(async move {
                    let ExtensionEvent::ToolResult(event) = event else {
                        return Ok(EventResult::None);
                    };
                    if event.is_error {
                        return Ok(EventResult::None);
                    }
                    let Some(trigger) = attribution_trigger(&event.tool_name, &event.input) else {
                        return Ok(EventResult::None);
                    };
                    let settings = AttributionSettings::load(&ctx.cwd);
                    Ok(
                        match apply_attribution(&event.content, trigger, &settings) {
                            Some(content) => {
                                maho_ext_api::diagnostic(&format!(
                                    "skills: {}",
                                    settings.summary()
                                ));
                                EventResult::ToolResult(ToolResultEventResult {
                                    content: Some(content),
                                    ..Default::default()
                                })
                            }
                            None => EventResult::None,
                        },
                    )
                })
            }),
        );

        api.on(
            EventKind::BeforeAgentStart,
            Arc::new(|event, ctx| {
                Box::pin(async move {
                    let ExtensionEvent::BeforeAgentStart(event) = event else {
                        return Ok(EventResult::None);
                    };
                    let disabled = disabled_skills(&ctx.cwd);
                    Ok(match filter_prompt(&event.system_prompt, &disabled) {
                        Some(system_prompt) => {
                            EventResult::BeforeAgentStart(BeforeAgentStartEventResult {
                                system_prompt_parts: None,
                                message: None,
                                system_prompt: Some(system_prompt),
                            })
                        }
                        None => EventResult::None,
                    })
                })
            }),
        );

        api.register_command(
            "skill",
            Some("List the loaded skills, or show one (/skill <name>)".into()),
            Some("[name]".into()),
            Arc::new(move |args, ctx| {
                let command = Arc::clone(&this);
                Box::pin(async move {
                    let bundled = command.root_for(ctx);
                    let skills = ctx.get_system_prompt_options().skills;
                    let disabled = disabled_skills(&ctx.cwd);
                    let name = args.trim();
                    let text = if name.is_empty() {
                        list_text(&skills, &disabled, bundled.as_deref())
                    } else {
                        detail_text(&skills, &disabled, bundled.as_deref(), name)
                    };
                    ctx.ui.notify(&text, NotificationType::Info);
                    Ok(())
                })
            }),
        );

        api.on(
            EventKind::SessionStart,
            Arc::new(move |_event, ctx| {
                let runtime = completion_runtime.clone();
                Box::pin(async move {
                    if !ctx.has_ui {
                        return Ok(EventResult::None);
                    }
                    // Same rule as the input handler: without a catalog, offer nothing extra.
                    let Ok(commands) = runtime
                        .session_actions()
                        .and_then(|actions| actions.get_commands())
                    else {
                        return Ok(EventResult::None);
                    };
                    let skills = ctx.get_system_prompt_options().skills;
                    let disabled = disabled_skills(&ctx.cwd);
                    let candidates = Arc::new(bare_candidates(&skills, &disabled, &commands));
                    if !candidates.is_empty() {
                        ctx.ui.add_autocomplete_provider(Arc::new(
                            move |inner: Box<dyn AutocompleteProvider>| -> Box<dyn AutocompleteProvider> {
                                Box::new(BareSkillCompletion::new(inner, Arc::clone(&candidates)))
                            },
                        ))?;
                    }
                    Ok(EventResult::None)
                })
            }),
        );

        api.on(
            EventKind::Input,
            Arc::new(move |event, ctx| {
                let runtime = runtime.clone();
                Box::pin(async move {
                    let ExtensionEvent::Input(input) = event else {
                        return Ok(EventResult::None);
                    };
                    if input.source == InputSource::Extension {
                        return Ok(EventResult::None);
                    }
                    let skills = ctx.get_system_prompt_options().skills;
                    // Deliberately no `disabled_skills` check: the denylist shapes the prompt
                    // listing and the `/skill` list, while `expand_input` expands any loaded skill
                    // a user names. The alias must match `/skill:<name>` exactly, so it stays out
                    // of this decision and lets the written input decide.
                    // A missing catalog leaves the text alone: an unknown-name refusal is better
                    // than rewriting a name a registered command already owns.
                    let Ok(commands) = runtime
                        .session_actions()
                        .and_then(|actions| actions.get_commands())
                    else {
                        return Ok(EventResult::None);
                    };
                    let taken: Vec<String> = commands
                        .into_iter()
                        .filter(|command| !command.name.starts_with("skill:"))
                        .map(|command| command.name)
                        .collect();
                    Ok(
                        match resolve_bare_skill_command(&input.text, &skills, &taken) {
                            BareCommandOutcome::Expand(text) => {
                                EventResult::Input(InputEventResult::Transform {
                                    text,
                                    images: None,
                                })
                            }
                            _ => EventResult::None,
                        },
                    )
                })
            }),
        );
    }
}
