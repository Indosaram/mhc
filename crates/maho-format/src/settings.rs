//! Spec §4: the `formatOnMutation` keys.
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

pub const DEFAULT_MAX_FILE_BYTES: u64 = 1_048_576;
pub const DEFAULT_TIMEOUT_MS: u64 = 3000;
pub const SECTION: &str = "formatOnMutation";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    Off,
    #[default]
    BestEffort,
    Required,
}

impl Mode {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "off" => Some(Self::Off),
            "best-effort" => Some(Self::BestEffort),
            "required" => Some(Self::Required),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub mode: Mode,
    /// Language name -> enabled; `false` turns formatting off for that language.
    pub languages: BTreeMap<String, bool>,
    pub max_file_bytes: u64,
    pub timeout: Duration,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            mode: Mode::BestEffort,
            languages: BTreeMap::new(),
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            timeout: Duration::from_millis(DEFAULT_TIMEOUT_MS),
        }
    }
}

fn positive(object: &Map<String, Value>, keys: [&str; 2]) -> Result<Option<u64>, ()> {
    match keys.iter().find_map(|key| object.get(*key)) {
        None => Ok(None),
        Some(value) => value
            .as_u64()
            .filter(|number| *number > 0)
            .map(Some)
            .ok_or(()),
    }
}

fn parse_section(value: &Value) -> Result<Settings, ()> {
    let object = value.as_object().ok_or(())?;
    let mut settings = Settings::default();
    if let Some(mode) = object.get("mode") {
        settings.mode = mode.as_str().and_then(Mode::parse).ok_or(())?;
    }
    if let Some(languages) = object.get("languages") {
        for (name, enabled) in languages.as_object().ok_or(())? {
            settings
                .languages
                .insert(name.clone(), enabled.as_bool().ok_or(())?);
        }
    }
    if let Some(bytes) = positive(object, ["maxFileBytes", "max_file_bytes"])? {
        settings.max_file_bytes = bytes;
    }
    if let Some(ms) = positive(object, ["timeoutMs", "timeout_ms"])? {
        settings.timeout = Duration::from_millis(ms);
    }
    Ok(settings)
}

impl Settings {
    /// From a `formatOnMutation` value; absent or invalid values give the defaults.
    pub fn from_section(value: Option<&Value>) -> Self {
        value
            .and_then(|value| parse_section(value).ok())
            .unwrap_or_default()
    }

    /// From a merged config view (the object holding `formatOnMutation`).
    pub fn from_view(view: &Value) -> Self {
        Self::from_section(view.get(SECTION))
    }

    /// The merged native-harness config of `cwd` (top level, `[native]` block, active profile).
    /// The previous load of `cwd` is reused while no config file, profile or file time differs.
    // PERF-DIVERGENCE(docs/cleanroom/specs/post-edit-format.md §4): the spec reads the merged
    // config of the session cwd for every tool result; this port goes through
    // `maho_config::load_native_cached`, which reuses the previous read of a cwd until the stamps
    // of its config files change (never for a file written in the last 2 s).
    pub fn load(cwd: &Path) -> Self {
        Self::from_view(&maho_config::load_native_cached(cwd, &maho_config::process_env()).view)
    }

    /// The effective mode for `language`.
    pub fn mode_for(&self, language: &str) -> Mode {
        if self.mode == Mode::Off || self.languages.get(language) == Some(&false) {
            Mode::Off
        } else {
            self.mode
        }
    }
}

/// Language name of `path`: `.ts`/`.tsx` -> `typescript`, `.py` -> `python`, else the bare
/// extension (empty when there is none).
pub fn language_of(path: &Path) -> String {
    let extension = path
        .extension()
        .map(|ext| ext.to_string_lossy().into_owned())
        .unwrap_or_default();
    match extension.as_str() {
        "ts" | "tsx" => "typescript".to_owned(),
        "py" => "python".to_owned(),
        _ => extension,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn mode_parse_and_mode_for_truth_table() {
        assert_eq!(Mode::parse("off"), Some(Mode::Off));
        assert_eq!(Mode::parse("best-effort"), Some(Mode::BestEffort));
        assert_eq!(Mode::parse("required"), Some(Mode::Required));
        assert_eq!(Mode::parse("OFF"), None);
        assert_eq!(Mode::parse(""), None);

        for mode in [Mode::Off, Mode::BestEffort, Mode::Required] {
            let mut s = Settings {
                mode,
                ..Default::default()
            };
            assert_eq!(s.mode_for("rust"), mode);
            s.languages.insert("rust".to_owned(), true);
            assert_eq!(s.mode_for("rust"), mode);
            s.languages.insert("rust".to_owned(), false);
            assert_eq!(s.mode_for("rust"), Mode::Off);
        }
    }

    #[test]
    fn from_section_rejects_zero_and_invalid_values_to_defaults() {
        assert_eq!(Settings::from_section(None), Settings::default());
        for bad in [
            json!(null),
            json!({"mode": "invalid"}),
            json!({"maxFileBytes": 0}),
            json!({"max_file_bytes": -5}),
            json!({"timeoutMs": 0}),
            json!({"timeout_ms": "3000"}),
            json!({"languages": {"rs": "yes"}}),
        ] {
            assert_eq!(
                Settings::from_section(Some(&bad)),
                Settings::default(),
                "{bad}"
            );
        }
    }

    #[test]
    fn from_section_accepts_camel_and_snake_case() {
        let val = json!({
            "mode": "required",
            "maxFileBytes": 2048,
            "timeout_ms": 500,
            "languages": {"typescript": false, "rust": true}
        });
        let s = Settings::from_section(Some(&val));
        assert_eq!(s.mode, Mode::Required);
        assert_eq!(s.max_file_bytes, 2048);
        assert_eq!(s.timeout, Duration::from_millis(500));
        assert_eq!(s.mode_for("typescript"), Mode::Off);
        assert_eq!(s.mode_for("rust"), Mode::Required);
    }

    #[test]
    fn language_of_maps_known_extensions() {
        assert_eq!(language_of(Path::new("a.ts")), "typescript");
        assert_eq!(language_of(Path::new("a.tsx")), "typescript");
        assert_eq!(language_of(Path::new("a.py")), "python");
        assert_eq!(language_of(Path::new("a.rs")), "rs");
        assert_eq!(language_of(Path::new("Makefile")), "");
    }
}
