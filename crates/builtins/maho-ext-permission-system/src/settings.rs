use crate::{
    cli::parse_permission_preset_name,
    config::{DEFAULT_PERMISSION_PRESET, expand, from_config, preset_within, rules_for_preset},
    evaluate::evaluate,
    storage::load_approved,
    types::{Action, PermissionPresetName, PermissionValue, Rule, Ruleset},
};
use maho_core::settings_manager::SettingsManager;
use serde_json::{Map, Value};
use std::{ops::Range, path::Path};

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("{0}")]
    InvalidPreset(String),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
fn settings_preset(
    settings: &Map<String, Value>,
    scope: &str,
) -> Result<Option<PermissionPresetName>, SettingsError> {
    let Some(value) = settings.get("permissionPreset") else {
        return Ok(None);
    };
    let Some(name) = value.as_str() else {
        return Err(SettingsError::InvalidPreset(format!(
            "Invalid {scope} permissionPreset {value}. Expected a string."
        )));
    };
    parse_permission_preset_name(name).map(Some).ok_or_else(||SettingsError::InvalidPreset(format!("Invalid {scope} permissionPreset \"{name}\". Expected one of: guarded, full-access, workspace, accept-edits, auto, read-only, ask.")))
}
fn permission_rules(settings: &Map<String, Value>, home: &str) -> Result<Ruleset, SettingsError> {
    let Some(config) = settings.get("permission").and_then(Value::as_object) else {
        return Ok(Vec::new());
    };
    let config = config
        .iter()
        .map(|(key, value)| {
            Ok((
                key.clone(),
                serde_json::from_value::<PermissionValue>(value.clone())?,
            ))
        })
        .collect::<Result<Vec<_>, serde_json::Error>>()?;
    Ok(from_config(&config, home)?)
}
/// The session's effective permission configuration: the merged rules (default preset, global, project,
/// CLI preset, CLI rules, in that order) and the preset that is in force (CLI, else project, else global, else default).
#[derive(Clone, Debug)]
pub struct ResolvedPermissionConfig {
    pub rules: Ruleset,
    pub preset: PermissionPresetName,
    /// senpi#8333 `narrowOnly`: the untrusted project's honoured preset and own rules in `rules`, which apply only
    /// where they are stricter than the person's own layers before them (empty for a trusted project).
    pub narrow_only: Range<usize>,
    /// The project preset and allow rules ignored because the project is not trusted (senpi#8324, senpi#8333),
    /// shown as a warning.
    pub notice: Option<String>,
}
/// The session's effective approval behavior.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalSummary {
    Never,
    OnRequest,
    Untrusted,
}
impl ApprovalSummary {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Never => "never",
            Self::OnRequest => "on-request",
            Self::Untrusted => "untrusted",
        }
    }
}
/// `project_trusted` is the session's trust decision for the project: an untrusted project may only narrow, so its
/// preset is honoured only when it is within the person's own preset, its `allow` rules are ignored, and its `ask` and
/// `deny` rules only narrow (senpi#8324, senpi#8333).
pub fn resolve_permission_config(
    manager: &SettingsManager,
    cli: &[crate::types::Rule],
    home: &str,
    preset: Option<PermissionPresetName>,
    project_trusted: bool,
) -> Result<ResolvedPermissionConfig, SettingsError> {
    let global = manager.get_global();
    let project = manager.get_project();
    let global_preset = settings_preset(global, "global")?;
    let mut rules = rules_for_preset(DEFAULT_PERMISSION_PRESET);
    rules.extend(global_preset.map(rules_for_preset).unwrap_or_default());
    rules.extend(permission_rules(global, home)?);
    let (project_preset, preset_notice) = honoured_project_preset(
        project_trusted,
        settings_preset(project, "project")?,
        global_preset,
    );
    // An untrusted project's honoured preset narrows like its rules: senpi's decision lets a person's own rules
    // outrank preset rules (decide-target.ts `isPresetRule`), so a project `workspace` cannot re-allow a person's deny.
    let project_start = rules.len();
    rules.extend(project_preset.map(rules_for_preset).unwrap_or_default());
    let (project_rules, rules_notice) =
        honoured_project_rules(project_trusted, permission_rules(project, home)?);
    rules.extend(project_rules);
    let narrow_only = if project_trusted {
        rules.len()..rules.len()
    } else {
        project_start..rules.len()
    };
    if let Some(preset) = preset {
        rules.extend(rules_for_preset(preset));
    }
    // A `--permission` rule names the home directory like a settings rule does.
    rules.extend(cli.iter().map(|rule| Rule {
        pattern: expand(&rule.pattern, home),
        ..rule.clone()
    }));
    let effective = preset
        .or(project_preset)
        .or(global_preset)
        .unwrap_or(DEFAULT_PERMISSION_PRESET);
    let notices: Vec<String> = [preset_notice, rules_notice]
        .into_iter()
        .flatten()
        .collect();
    Ok(ResolvedPermissionConfig {
        rules,
        preset: effective,
        narrow_only,
        notice: (!notices.is_empty()).then(|| notices.join("\n")),
    })
}
/// The project preset as honoured (senpi#8324): an untrusted project may only narrow the person's own preset (global,
/// else the default). A wider or incomparable one is ignored, with its rules, and the notice names it.
fn honoured_project_preset(
    project_trusted: bool,
    project_preset: Option<PermissionPresetName>,
    global_preset: Option<PermissionPresetName>,
) -> (Option<PermissionPresetName>, Option<String>) {
    let own = global_preset.unwrap_or(DEFAULT_PERMISSION_PRESET);
    match project_preset {
        Some(preset) if !project_trusted && !preset_within(preset, own) => (
            None,
            Some(format!(
                "Project permission preset \"{}\" ignored: the project is not trusted, and that preset allows more than your preset \"{}\".",
                preset_name(preset),
                preset_name(own)
            )),
        ),
        _ => (project_preset, None),
    }
}
/// The project's own rules as honoured (senpi#8333): an untrusted project may only narrow, so its `allow` rules are
/// ignored and the notice names them; its `ask` and `deny` rules stay, to be evaluated narrow-only.
fn honoured_project_rules(project_trusted: bool, rules: Ruleset) -> (Ruleset, Option<String>) {
    if project_trusted {
        return (rules, None);
    }
    let (ignored, narrowing): (Ruleset, Ruleset) = rules
        .into_iter()
        .partition(|rule| rule.action == Action::Allow);
    if ignored.is_empty() {
        return (narrowing, None);
    }
    let names = ignored
        .iter()
        .map(|rule| {
            format!(
                "{}: {}",
                rule.permission,
                Value::from(rule.pattern.as_str())
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    (
        narrowing,
        Some(format!(
            "Project permission rules ignored: the project is not trusted, so its allow rules ({names}) cannot run anything without a prompt."
        )),
    )
}
fn preset_name(preset: PermissionPresetName) -> String {
    serde_json::to_value(preset)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}
/// `untrusted` for the read-only and ask presets. Otherwise the rules are evaluated last-match-wins (as the runtime
/// does, so the always-prepended default base is overridden by later presets) for representative permissions:
/// any `ask` -> `on-request`, none -> `never`.
pub fn effective_approval_summary(config: &ResolvedPermissionConfig) -> ApprovalSummary {
    if matches!(
        config.preset,
        PermissionPresetName::ReadOnly | PermissionPresetName::Ask
    ) {
        return ApprovalSummary::Untrusted;
    }
    let asks = [
        "bash",
        "edit",
        "read",
        "external_directory",
        "credential_file",
    ]
    .iter()
    .any(|permission| evaluate(permission, "/probe/path", &[&config.rules]).action == Action::Ask);
    if asks {
        ApprovalSummary::OnRequest
    } else {
        ApprovalSummary::Never
    }
}
pub fn load_permission_settings(
    manager: &SettingsManager,
    cli: &[crate::types::Rule],
    agent_dir: &Path,
    project: (&Path, &str),
    preset: Option<PermissionPresetName>,
) -> Result<(Ruleset, Ruleset), SettingsError> {
    let resolved = resolve_permission_config(
        manager,
        cli,
        project.1,
        preset,
        manager.is_project_trusted(),
    )?;
    Ok((resolved.rules, load_approved(agent_dir, project.0)))
}

/// The preset a session runs under when it is not the default: `--permission-preset`, else project, else global `permissionPreset`.
/// `None` means the default (full-access) applies, so children must not be handed a preset.
pub fn explicit_non_default_preset(
    manager: &SettingsManager,
    cli: Option<PermissionPresetName>,
) -> Option<PermissionPresetName> {
    let from = |settings: &Map<String, Value>| {
        settings
            .get("permissionPreset")
            .and_then(Value::as_str)
            .and_then(parse_permission_preset_name)
    };
    let global = from(manager.get_global());
    cli.or_else(|| {
        honoured_project_preset(
            manager.is_project_trusted(),
            from(manager.get_project()),
            global,
        )
        .0
    })
    .or(global)
    .filter(|preset| *preset != DEFAULT_PERMISSION_PRESET)
}
