use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const DEFAULT_HARD_LIMIT_SECONDS: f64 = 1800.0;
pub const DEFAULT_FOREGROUND_WINDOW_SECONDS: f64 = 60.0;
pub const DEFAULT_RUN_BUDGET_SECONDS: f64 = 300.0;
pub const DEFAULT_MAX_DETACHED_CELLS: f64 = 15.0;
pub const HARD_LIMIT_ENVIRONMENT_FLAG: &str = "SENPI_CODEMODE_HARD_LIMIT_SECONDS";
pub const FOREGROUND_WINDOW_ENVIRONMENT_FLAG: &str = "SENPI_CODEMODE_FOREGROUND_SECONDS";
pub const RUN_BUDGET_ENVIRONMENT_FLAG: &str = "SENPI_CODEMODE_RUN_BUDGET_SECONDS";
pub const MAX_DETACHED_CELLS_ENVIRONMENT_FLAG: &str = "SENPI_CODEMODE_MAX_DETACHED_CELLS";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(from = "LanguagesFile")]
pub struct Languages {
    pub js: bool,
}

impl Default for Languages {
    fn default() -> Self {
        Self { js: true }
    }
}

/// On-disk shape of `languages`: older config files still name the removed py/rb/jl kernels,
/// which parse and are discarded, while any other key is still rejected.
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct LanguagesFile {
    js: bool,
    py: serde::de::IgnoredAny,
    rb: serde::de::IgnoredAny,
    jl: serde::de::IgnoredAny,
}

impl Default for LanguagesFile {
    fn default() -> Self {
        Self {
            js: Languages::default().js,
            py: serde::de::IgnoredAny,
            rb: serde::de::IgnoredAny,
            jl: serde::de::IgnoredAny,
        }
    }
}

impl From<LanguagesFile> for Languages {
    fn from(file: LanguagesFile) -> Self {
        Self { js: file.js }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CodemodeTaskTools {
    pub task: String,
    pub output: String,
}

impl Default for CodemodeTaskTools {
    fn default() -> Self {
        Self {
            task: "task".into(),
            output: "task_output".into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct CodemodeOutputSink {
    pub head_bytes: f64,
    pub max_columns: f64,
}

impl Default for CodemodeOutputSink {
    fn default() -> Self {
        Self {
            head_bytes: 20_480.0,
            max_columns: 768.0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct CodemodeSettings {
    pub isolation: super::feature_settings::IsolationSettings,
    pub languages: Languages,
    pub cell_timeout_seconds: f64,
    pub foreground_window_seconds: f64,
    pub run_budget_seconds: f64,
    pub hard_limit_seconds: f64,
    pub max_detached_cells: f64,
    pub parallel_pool_width: f64,
    /// Upstream `memory` (memory-settings.ts): thresholds and settled-cell budgets in MiB.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory: Option<super::memory_settings::CodemodeMemorySettingsInput>,
    pub task_tools: CodemodeTaskTools,
    pub output_sink: CodemodeOutputSink,
    pub status_events: bool,
    pub environments: crate::environments::js_environments::EnvironmentSettings,
    /// Host-supplied (never read from codemode.json): `Some(passthrough)` scrubs secret-looking
    /// variables from the eval kernel environment; `None` leaves it untouched.
    #[serde(skip)]
    pub env_passthrough: Option<Vec<String>>,
}

impl Default for CodemodeSettings {
    fn default() -> Self {
        Self {
            languages: Languages::default(),
            isolation: Default::default(),
            cell_timeout_seconds: 30.0,
            foreground_window_seconds: DEFAULT_FOREGROUND_WINDOW_SECONDS,
            run_budget_seconds: DEFAULT_RUN_BUDGET_SECONDS,
            hard_limit_seconds: DEFAULT_HARD_LIMIT_SECONDS,
            max_detached_cells: DEFAULT_MAX_DETACHED_CELLS,
            parallel_pool_width: 4.0,
            memory: None,
            task_tools: CodemodeTaskTools::default(),
            output_sink: CodemodeOutputSink::default(),
            status_events: true,
            environments: Default::default(),
            env_passthrough: None,
        }
    }
}

#[derive(Debug)]
pub struct LoadedCodemodeSettings {
    pub settings: CodemodeSettings,
    pub source: Option<PathBuf>,
    pub warnings: Vec<String>,
}

/// The sections only the user's own `codemode.json` (`~/.omo/agent/codemode.json`) may set: where the
/// JavaScript kernel's managed environment lives, whether it provisions itself and with which
/// installer (`environments`: `managedRoot`, `autoProvision`, `js.installer`), and how the kernel is
/// isolated (`isolation.js`). A project file is written by whoever wrote the repository, so it may
/// not choose a path, a program or a safety setting: what it sets here is dropped with one warning,
/// and the user's file supplies these sections even though a project file replaces the rest.
// SAFETY-DIVERGENCE(packages/senpi-codemode/src/config/project-trust.ts): upstream lets a project file
// set every setting except `languages.pyInterpreter`, which only a trusted project may name; mhc never
// lets a project file choose the managed environment's location, its installer, its auto-provisioning
// or the kernel's isolation, whatever the trust decision, and applies the user's values instead.
pub const USER_ONLY_SETTINGS: &[&str] = &["environments", "isolation"];

pub async fn load_codemode_settings(
    cwd: &Path,
    home_dir: &Path,
) -> Result<LoadedCodemodeSettings, std::io::Error> {
    // The native user configuration home is .omo; project artifacts remain .omo.
    let project_file = cwd.join(".omo/codemode.json");
    let user_file = home_dir.join(".omo/agent/codemode.json");
    let Some(mut loaded) = read_settings_file(&project_file, Some(&user_file)).await? else {
        return Ok(read_settings_file(&user_file, None)
            .await?
            .unwrap_or_else(|| LoadedCodemodeSettings {
                settings: CodemodeSettings::default(),
                source: None,
                warnings: Vec::new(),
            }));
    };
    // The project's file replaces the user's, but what only the user may set still comes from it.
    match read_settings_file(&user_file, None).await {
        Ok(Some(user)) => {
            loaded.settings.environments = user.settings.environments;
            loaded.settings.isolation = user.settings.isolation;
            loaded.warnings.extend(user.warnings);
        }
        Ok(None) => {}
        Err(error) => loaded.warnings.push(format!(
            "Cannot read {}: {error}. Its {} settings are not applied.",
            user_file.display(),
            USER_ONLY_SETTINGS.join(" and ")
        )),
    }
    Ok(loaded)
}

/// The settings of one `codemode.json`, or `None` when there is no such file. `user_file` is given
/// for a project's file, whose [`USER_ONLY_SETTINGS`] are dropped before the rest is read.
async fn read_settings_file(
    candidate: &Path,
    user_file: Option<&Path>,
) -> Result<Option<LoadedCodemodeSettings>, std::io::Error> {
    if tokio::fs::metadata(candidate).await.is_err() {
        return Ok(None);
    }
    let raw = tokio::fs::read_to_string(candidate).await?;
    let mut parsed: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(value) => value,
        Err(error) => {
            return Ok(Some(LoadedCodemodeSettings {
                settings: CodemodeSettings::default(),
                source: Some(candidate.to_path_buf()),
                warnings: vec![format!(
                    "Invalid JSON in {}: {error}. Falling back to codemode defaults.",
                    candidate.display()
                )],
            }));
        }
    };
    let mut warnings = Vec::new();
    if let Some(user_file) = user_file {
        warnings.extend(without_user_only_settings(
            &mut parsed,
            candidate,
            user_file,
        ));
    }
    let known = super::unknown_settings::without_unknown_top_level_keys(
        parsed,
        &known_setting_keys(),
        candidate,
    );
    warnings.extend(known.warnings);
    let settings = serde_json::from_value::<CodemodeSettings>(known.value)
        .ok()
        .filter(valid_settings);
    if let Some(settings) = &settings {
        warnings
            .extend(super::memory_settings::validated_memory_settings(settings.memory.as_ref()).1);
    }
    Ok(Some(match settings {
        Some(settings) => LoadedCodemodeSettings {
            settings,
            source: Some(candidate.to_path_buf()),
            warnings,
        },
        None => {
            warnings.push(format!(
                "Invalid codemode settings in {}. Falling back to codemode defaults.",
                candidate.display()
            ));
            LoadedCodemodeSettings {
                settings: CodemodeSettings::default(),
                source: Some(candidate.to_path_buf()),
                warnings,
            }
        }
    }))
}

/// Removes the [`USER_ONLY_SETTINGS`] from a project file's parsed settings; the one warning it
/// returns names each setting the file had set there.
fn without_user_only_settings(
    parsed: &mut serde_json::Value,
    project_file: &Path,
    user_file: &Path,
) -> Vec<String> {
    let serde_json::Value::Object(object) = parsed else {
        return Vec::new();
    };
    let mut dropped = Vec::new();
    for section in USER_ONLY_SETTINGS {
        if let Some(value) = object.remove(*section) {
            setting_names(section, &value, &mut dropped);
        }
    }
    if dropped.is_empty() {
        return Vec::new();
    }
    vec![format!(
        "Codemode setting(s) {} in {} are ignored; only the user's {} may set them.",
        dropped.join(", "),
        project_file.display(),
        user_file.display()
    )]
}

/// The dotted names of the settings `value` holds under `prefix`.
fn setting_names(prefix: &str, value: &serde_json::Value, names: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(object) => {
            for (key, child) in object {
                setting_names(&format!("{prefix}.{key}"), child, names);
            }
        }
        _ => names.push(prefix.to_owned()),
    }
}

/// The top-level keys `CodemodeSettings` accepts (upstream `codemodeSettingsSchema.properties`).
fn known_setting_keys() -> Vec<String> {
    let defaults = CodemodeSettings {
        memory: Some(Default::default()),
        ..Default::default()
    };
    match serde_json::to_value(defaults) {
        Ok(serde_json::Value::Object(object)) => object.into_iter().map(|(key, _)| key).collect(),
        _ => Vec::new(),
    }
}

fn valid_settings(settings: &CodemodeSettings) -> bool {
    [
        settings.cell_timeout_seconds,
        settings.foreground_window_seconds,
        settings.run_budget_seconds,
        settings.hard_limit_seconds,
        settings.max_detached_cells,
        settings.parallel_pool_width,
    ]
    .iter()
    .all(|value| value.is_finite() && *value >= 1.0)
        && [
            settings.output_sink.head_bytes,
            settings.output_sink.max_columns,
        ]
        .iter()
        .all(|value| value.is_finite() && *value >= 0.0)
        && settings.memory.as_ref().is_none_or(|memory| memory.valid())
}

impl CodemodeSettings {
    /// The resolved `memory` settings: file values over defaults, thresholds out of order replaced
    /// by the defaults (memory-settings.ts `validatedMemorySettings`).
    pub fn memory(&self) -> super::memory_settings::CodemodeMemorySettings {
        super::memory_settings::validated_memory_settings(self.memory.as_ref()).0
    }
}

pub type Environment = HashMap<String, String>;

pub fn resolve_enabled_languages(settings: &CodemodeSettings, env: &Environment) -> Languages {
    fn language(value: bool, override_value: Option<&String>) -> bool {
        match override_value
            .map(|value| value.trim().to_lowercase())
            .as_deref()
        {
            Some("0" | "false") => false,
            Some("1" | "true") => true,
            _ => value,
        }
    }
    Languages {
        js: language(settings.languages.js, env.get("SENPI_CODEMODE_JS")),
    }
}

fn positive_seconds_override(value: Option<&String>) -> Option<f64> {
    let value = value?.trim_start();
    let (sign, digits) = match value.strip_prefix('-') {
        Some(digits) => (-1.0, digits),
        None => (1.0, value.strip_prefix('+').unwrap_or(value)),
    };
    let length = digits.bytes().take_while(u8::is_ascii_digit).count();
    let parsed = digits.get(..length)?.parse::<f64>().ok()? * sign;
    (parsed.is_finite() && parsed > 0.0).then_some(parsed)
}

pub fn resolve_hard_limit_seconds(settings: &CodemodeSettings, env: &Environment) -> f64 {
    positive_seconds_override(env.get(HARD_LIMIT_ENVIRONMENT_FLAG))
        .unwrap_or(settings.hard_limit_seconds)
}
pub fn resolve_foreground_window_seconds(settings: &CodemodeSettings, env: &Environment) -> f64 {
    positive_seconds_override(env.get(FOREGROUND_WINDOW_ENVIRONMENT_FLAG))
        .unwrap_or(settings.foreground_window_seconds)
}
pub fn resolve_run_budget_seconds(settings: &CodemodeSettings, env: &Environment) -> f64 {
    positive_seconds_override(env.get(RUN_BUDGET_ENVIRONMENT_FLAG))
        .unwrap_or(settings.run_budget_seconds)
}
pub fn resolve_max_detached_cells(settings: &CodemodeSettings, env: &Environment) -> f64 {
    positive_seconds_override(env.get(MAX_DETACHED_CELLS_ENVIRONMENT_FLAG))
        .unwrap_or(settings.max_detached_cells)
}
