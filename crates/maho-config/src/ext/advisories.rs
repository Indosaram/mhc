//! Startup advisories (spec profile-config-onboarding §9, D12): OpenCode-edition config files
//! that mhc does not read, and model selectors naming a lane their provider does not serve.

use super::notices::{NoticeLevel, PRODUCT, StartupNotice};
use crate::env::Env;
use crate::fs::RealFs;
use crate::paths::{MAX_WALK_DEPTH, user_candidate};
use crate::writer::{Edit, WriteOptions, WriteTarget, update_config};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// Marker id recorded in `_migrations` of the user `omo.jsonc` once a set of legacy files was
/// reported (interface fact); each distinct set gets `<id>:<digest>`.
pub const LEGACY_FILES_DETECTED: &str = "2026-12-opencode-files-detected";

/// OpenCode-edition file names mhc does not read (interface facts).
pub const LEGACY_FILE_NAMES: [&str; 4] = [
    "oh-my-openagent.jsonc",
    "oh-my-openagent.json",
    "oh-my-opencode.jsonc",
    "oh-my-opencode.json",
];

fn env_dir(env: &Env, key: &str) -> Option<PathBuf> {
    env.get(key)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// The OpenCode desktop app's identifier; its config dir is `<platform config dir>/<id>`.
pub const OPENCODE_DESKTOP_ID: &str = "ai.opencode.desktop";

/// OpenCode config roots: `OPENCODE_CONFIG_DIR`, `$XDG_CONFIG_HOME/opencode` (else
/// `<home>/.config/opencode`), `%APPDATA%\opencode`, the desktop app's config dirs
/// (`$XDG_CONFIG_HOME` or `<home>/.config`, `<home>/Library/Application Support` and `%APPDATA%`,
/// each joined with [`OPENCODE_DESKTOP_ID`]), and `.opencode` in `cwd` and its parents.
pub fn opencode_roots(cwd: &Path, env: &Env, home: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    roots.extend(env_dir(env, "OPENCODE_CONFIG_DIR"));
    let config = env_dir(env, "XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
    let appdata = env_dir(env, "APPDATA");
    roots.push(config.join("opencode"));
    roots.extend(appdata.as_ref().map(|dir| dir.join("opencode")));
    roots.push(config.join(OPENCODE_DESKTOP_ID));
    roots.push(
        home.join("Library")
            .join("Application Support")
            .join(OPENCODE_DESKTOP_ID),
    );
    roots.extend(appdata.map(|dir| dir.join(OPENCODE_DESKTOP_ID)));
    let cwd = maho_support::normalize_lexically(cwd);
    roots.extend(
        cwd.ancestors()
            .take(MAX_WALK_DEPTH)
            .map(|dir| dir.join(".opencode")),
    );
    roots
}

/// Every existing legacy file under the roots and their `profiles/<name>/` directories, sorted
/// and de-duplicated.
pub fn find_legacy_files(cwd: &Path, env: &Env, home: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for root in opencode_roots(cwd, env, home) {
        if let Ok(entries) = std::fs::read_dir(root.join("profiles")) {
            dirs.extend(
                entries
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| path.is_dir()),
            );
        }
        dirs.push(root);
    }
    let mut found: Vec<PathBuf> = dirs
        .iter()
        .flat_map(|dir| LEGACY_FILE_NAMES.iter().map(move |name| dir.join(name)))
        .filter(|path| path.is_file())
        .collect();
    found.sort();
    found.dedup();
    found
}

fn marker_for(files: &[PathBuf]) -> String {
    let mut hasher = Sha256::new();
    for file in files {
        hasher.update(file.to_string_lossy().as_bytes());
        hasher.update([0]);
    }
    let digest = format!("{:x}", hasher.finalize());
    format!("{LEGACY_FILES_DETECTED}:{}", &digest[..12])
}

/// One warning listing the legacy files, once per distinct set of found paths. The set is
/// remembered in `_migrations` of the user `omo.jsonc`; no legacy file is moved or merged.
pub fn legacy_files_notice(cwd: &Path, env: &Env, home: &Path) -> Option<StartupNotice> {
    let files = find_legacy_files(cwd, env, home);
    if files.is_empty() {
        return None;
    }
    let marker = marker_for(&files);
    let user = user_candidate(home, &RealFs);
    let mut markers: Vec<Value> = maho_support::read_jsonc_file(&user)
        .and_then(|config| config.get("_migrations").and_then(Value::as_array).cloned())
        .unwrap_or_default();
    if markers
        .iter()
        .any(|id| id.as_str() == Some(marker.as_str()))
    {
        return None;
    }
    if markers.iter().all(Value::is_string) {
        markers.push(Value::from(marker));
        // A failed write only means the warning is shown again at the next start.
        let _ = update_config(
            &[Edit::set(&["_migrations"], Value::Array(markers))],
            &WriteOptions::new(WriteTarget::Path(user), env.clone()),
        );
    }
    let listed: Vec<String> = files.iter().map(|f| f.display().to_string()).collect();
    Some(StartupNotice {
        level: NoticeLevel::Warning,
        text: format!(
            "{PRODUCT}: these OpenCode-edition config files are not read by mhc: {}. Settings you want to keep belong in ~/.omo/omo.jsonc.",
            listed.join(", ")
        ),
    })
}

/// A provider advisory over the model selectors of `categories.*` / `agents.*` (config.md §13).
pub struct SelectorAdvisory {
    /// Whether a selector names a lane the provider does not serve.
    pub predicate: fn(&str) -> bool,
    /// The warning text for the offending `(config path, selector)` pairs.
    pub describe: fn(&[(String, String)]) -> String,
}

/// Devin lanes served (provider facts).
pub const DEVIN_SERVED_LANES: [&str; 3] = ["swe-2-medium", "swe-2-high", "swe-2-max"];

/// `devin/<id>` (provider case-insensitive, reasoning suffix after `:` or `(` ignored) where
/// `<id>` is a SWE-2 lane Devin does not serve.
pub fn is_unserved_devin_lane(selector: &str) -> bool {
    let Some((provider, rest)) = selector.trim().split_once('/') else {
        return false;
    };
    if !provider.eq_ignore_ascii_case("devin") {
        return false;
    }
    let id = rest
        .split([':', '('])
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    id.starts_with("swe-2") && !DEVIN_SERVED_LANES.contains(&id.as_str())
}

fn describe_devin(offending: &[(String, String)]) -> String {
    let listed: Vec<String> = offending
        .iter()
        .map(|(path, selector)| format!("{selector} ({path})"))
        .collect();
    format!(
        "{PRODUCT}: Devin serves only the {} lanes; these selectors name another SWE-2 lane and will not resolve: {}",
        DEVIN_SERVED_LANES.join(", "),
        listed.join(", ")
    )
}

pub const DEVIN_ADVISORY: SelectorAdvisory = SelectorAdvisory {
    predicate: is_unserved_devin_lane,
    describe: describe_devin,
};

fn selector_of(value: &Value) -> Option<&str> {
    value
        .as_str()
        .or_else(|| value.get("model").and_then(Value::as_str))
}

/// `(config path, selector)` of every model selector in `categories.*` / `agents.*`: `model`,
/// `models[*]` and `fallback_models` (a string or an array), strings or objects with `model`.
pub fn model_selectors(view: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for section in ["categories", "agents"] {
        let Some(entries) = view.get(section).and_then(Value::as_object) else {
            continue;
        };
        for (name, entry) in entries {
            let base = format!("{section}.{name}");
            if let Some(selector) = entry.get("model").and_then(selector_of) {
                out.push((format!("{base}.model"), selector.to_owned()));
            }
            for key in ["models", "fallback_models"] {
                match entry.get(key) {
                    Some(Value::Array(items)) => {
                        for (index, item) in items.iter().enumerate() {
                            if let Some(selector) = selector_of(item) {
                                out.push((format!("{base}.{key}[{index}]"), selector.to_owned()));
                            }
                        }
                    }
                    Some(Value::String(selector)) => {
                        out.push((format!("{base}.{key}"), selector.clone()));
                    }
                    _ => {}
                }
            }
        }
    }
    out
}

/// One warning for the selectors of `view` the advisory flags, or `None`.
pub fn selector_notice(view: &Value, advisory: &SelectorAdvisory) -> Option<StartupNotice> {
    let offending: Vec<(String, String)> = model_selectors(view)
        .into_iter()
        .filter(|(_, selector)| (advisory.predicate)(selector))
        .collect();
    (!offending.is_empty()).then(|| StartupNotice {
        level: NoticeLevel::Warning,
        text: (advisory.describe)(&offending),
    })
}
