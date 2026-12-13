use crate::{
    active_preset::resolve_active_preset_name,
    presets::{ModelMetadata, resolve_preset},
    settings::{PromptPresetName, load_prompt_preset_settings},
};
use maho_core::{
    dynamic_prompt::build::BuildDynamicSystemPromptOptions,
    settings_snapshot::load_settings_snapshot,
};
use maho_ext_api::{
    BeforeAgentStartEventResult, BuildSystemPromptOptions, Component, EventKind, EventResult,
    Extension, ExtensionApi, ExtensionContext, ExtensionEvent, Model, ModelSelectEventResult,
};
use std::sync::Arc;

#[derive(Default)]
pub struct PromptPreset;
impl Extension for PromptPreset {
    fn register(&self, api: &mut ExtensionApi) {
        api.on(
            EventKind::BeforeAgentStart,
            Arc::new(|event, ctx| {
                Box::pin(async move {
                    let ExtensionEvent::BeforeAgentStart(event) = event else {
                        return Ok(EventResult::None);
                    };
                    let Some(model) = &ctx.model else {
                        return Ok(EventResult::None);
                    };
                    if has_user_system_prompt(&event.system_prompt_options) {
                        return Ok(EventResult::None);
                    }
                    let prompt_preset = ctx.model_registry.prompt_preset(model);
                    let Some(preset) = resolve_preset(
                        metadata(model, prompt_preset.as_deref()),
                        settings(ctx),
                        builder_input(&event.system_prompt_options, ctx, Some(model)),
                    ) else {
                        return Ok(EventResult::None);
                    };
                    Ok(EventResult::BeforeAgentStart(BeforeAgentStartEventResult {
                        system_prompt_parts: Some(with_user_append_parts(
                            preset.parts,
                            &event.system_prompt_options,
                        )),
                        system_prompt: Some(with_user_appends(
                            preset.prompt,
                            &event.system_prompt_options,
                        )),
                        ..Default::default()
                    }))
                })
            }),
        );
        api.on(
            EventKind::SessionStart,
            Arc::new(|_event, ctx| {
                Box::pin(async move {
                    refresh_header(ctx, None);
                    Ok(EventResult::None)
                })
            }),
        );
        api.on(
            EventKind::ModelSelect,
            Arc::new(|event, ctx| {
                Box::pin(async move {
                    let ExtensionEvent::ModelSelect(event) = event else {
                        return Ok(EventResult::None);
                    };
                    refresh_header(ctx, Some(&event.model));
                    if has_user_system_prompt(&event.system_prompt_options) {
                        return Ok(EventResult::ModelSelect(ModelSelectEventResult {
                            system_prompt: Some(None),
                            system_prompt_name: None,
                        }));
                    }
                    let prompt_preset = ctx.model_registry.prompt_preset(&event.model);
                    let preset = resolve_preset(
                        metadata(&event.model, prompt_preset.as_deref()),
                        settings(ctx),
                        builder_input(&event.system_prompt_options, ctx, Some(&event.model)),
                    );
                    let name = preset.as_ref().map(|preset| preset.name.as_str().into());
                    Ok(EventResult::ModelSelect(ModelSelectEventResult {
                        system_prompt: Some(preset.map(|preset| {
                            with_user_appends(preset.prompt, &event.system_prompt_options)
                        })),
                        system_prompt_name: name,
                    }))
                })
            }),
        );
    }
}
pub(crate) fn metadata<'a>(
    model: &'a maho_ext_api::Model,
    prompt_preset: Option<&'a str>,
) -> ModelMetadata<'a> {
    ModelMetadata {
        id: &model.id,
        provider: model.provider.as_str(),
        name: Some(&model.name),
        prompt_preset,
    }
}
struct PresetHeader(String);
impl Component for PresetHeader {
    fn render(&mut self, _width: usize) -> Vec<String> {
        vec![self.0.clone()]
    }
}
fn refresh_header(ctx: &ExtensionContext, model: Option<&Model>) {
    let Some(name) = resolve_active_preset_name(ctx, model) else {
        ctx.ui.set_header(None);
        return;
    };
    let text = format!("Optimized system prompt applied: {}", name.as_str());
    ctx.ui
        .set_header(Some(Arc::new(move |theme: &maho_ext_api::Theme| {
            Box::new(PresetHeader(theme.fg("accent", &theme.bold(&text)))) as Box<dyn Component>
        })));
}
pub fn resolve_home_with(lookup: impl Fn(&str) -> Result<String, std::env::VarError>) -> String {
    lookup("HOME")
        .or_else(|_| lookup("USERPROFILE"))
        .unwrap_or_default()
}

pub fn resolve_home() -> String {
    resolve_home_with(|key| std::env::var(key))
}

pub(crate) fn settings(ctx: &ExtensionContext) -> PromptPresetName {
    let home = resolve_home();
    let settings = load_settings_snapshot(
        &ctx.cwd.to_string_lossy(),
        &ctx.agent_dir.to_string_lossy(),
        &home,
        (ctx.is_project_trusted_fn)(),
    );
    load_prompt_preset_settings(
        settings
            .get_project()
            .get("promptPreset")
            .and_then(|value| value.as_str()),
        settings
            .get_global()
            .get("promptPreset")
            .and_then(|value| value.as_str()),
    )
}
/// Whether the model can search through Anthropic-native web search on this request (senpi#2935).
fn has_native_anthropic_search(model: Option<&Model>) -> bool {
    maho_ext_anthropic_web_search::supports_native_anthropic_web_search(model)
        && maho_ext_anthropic_web_search::is_anthropic_web_search_enabled()
}
fn builder_input(
    options: &BuildSystemPromptOptions,
    ctx: &ExtensionContext,
    model: Option<&Model>,
) -> BuildDynamicSystemPromptOptions<'static> {
    BuildDynamicSystemPromptOptions {
        custom_prompt: None,
        append_system_prompt: None,
        on_parts: None,
        cwd: if options.cwd.as_os_str().is_empty() {
            ctx.cwd.to_string_lossy().into_owned()
        } else {
            options.cwd.to_string_lossy().into_owned()
        },
        selected_tools: options.tools.clone(),
        tool_snippets: options
            .tool_snippets
            .iter()
            .map(|(name, snippet)| (name.clone(), snippet.clone()))
            .collect(),
        prompt_guidelines: options.prompt_guidelines.clone(),
        full_tool_prompt: None,
        shared_sections: Default::default(),
        native_search_available: has_native_anthropic_search(model),
        context_files: options
            .context_files
            .iter()
            .map(|file| maho_core::system_prompt::ContextFile {
                path: file.path.clone(),
                content: file.content.clone(),
                scope: file.scope,
            })
            .collect(),
        skills: options
            .skills
            .iter()
            .map(|skill| maho_core::skills::Skill {
                name: skill.name.clone(),
                description: skill.description.clone(),
                file_path: skill.file_path.clone(),
                base_dir: skill.base_dir.clone(),
                disable_model_invocation: skill.disable_model_invocation,
                provenance: None,
                allowed_set: None,
                source_info: maho_core::source_info::SourceInfo {
                    path: skill.source_info.path.clone(),
                    source: skill.source_info.source.clone(),
                    base_dir: skill.source_info.base_dir.clone(),
                    scope: match skill.source_info.scope {
                        maho_ext_api::SourceScope::User => {
                            maho_core::source_info::SourceScope::User
                        }
                        maho_ext_api::SourceScope::Project => {
                            maho_core::source_info::SourceScope::Project
                        }
                        maho_ext_api::SourceScope::Temporary => {
                            maho_core::source_info::SourceScope::Temporary
                        }
                        maho_ext_api::SourceScope::System => {
                            maho_core::source_info::SourceScope::System
                        }
                    },
                    origin: match skill.source_info.origin {
                        maho_ext_api::SourceOrigin::Package => {
                            maho_core::source_info::SourceOrigin::Package
                        }
                        maho_ext_api::SourceOrigin::TopLevel => {
                            maho_core::source_info::SourceOrigin::TopLevel
                        }
                    },
                },
            })
            .collect(),
        tuning_section: None,
        core_prompt: None,
        workstation_dialect: None,
        surface: match options.surface {
            maho_ext_api::PromptSurface::Terminal => {
                maho_core::dynamic_prompt::PromptSurface::Terminal
            }
            maho_ext_api::PromptSurface::App => maho_core::dynamic_prompt::PromptSurface::App,
            maho_ext_api::PromptSurface::Chat => maho_core::dynamic_prompt::PromptSurface::Chat,
        },
    }
}
pub fn has_user_system_prompt(options: &BuildSystemPromptOptions) -> bool {
    options
        .custom_prompt
        .as_deref()
        .is_some_and(|prompt| !prompt.is_empty())
}
pub fn with_user_appends(prompt: String, options: &BuildSystemPromptOptions) -> String {
    match options
        .append_system_prompt
        .as_deref()
        .filter(|append| !append.is_empty())
    {
        Some(append) => format!("{prompt}\n\n{append}"),
        None => prompt,
    }
}

pub fn with_user_append_parts(
    mut parts: Vec<maho_ext_api::DynamicSystemPromptPart>,
    options: &BuildSystemPromptOptions,
) -> Vec<maho_ext_api::DynamicSystemPromptPart> {
    if let Some(append) = options
        .append_system_prompt
        .as_deref()
        .filter(|append| !append.is_empty())
    {
        parts.push(maho_ext_api::DynamicSystemPromptPart {
            name: "append_system_prompt".into(),
            source: Some("loader".into()),
            text: format!("\n\n{append}"),
        });
    }
    parts
}
