//! Spec §4: the `formatOnMutation` keys.
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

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

/// Modification time and length of a config file, `None` when it is absent. A file whose time the
/// platform cannot give counts as modified now, which keeps it out of the cache.
type FileStamp = Option<(SystemTime, u64)>;

/// A config file younger than this can change again without its stamp changing (coarse file times).
const RACY_WINDOW: Duration = Duration::from_secs(2);

/// What [`Settings::load`] reads for one `cwd`: the config files the loader considers, in its
/// order, with their stamps, and the profile that picks the overlay.
#[derive(PartialEq, Eq)]
struct ConfigStamp {
    files: Vec<(PathBuf, FileStamp)>,
    profile: Option<String>,
}

impl ConfigStamp {
    fn of(cwd: &Path, env: &maho_config::Env) -> Self {
        let account = maho_config::account_home();
        let files = maho_config::resolve_paths(cwd, env, &maho_config::RealFs, account.as_deref())
            .into_iter()
            .map(|candidate| {
                let stamp = std::fs::metadata(&candidate.path).ok().map(|meta| {
                    let modified = meta.modified().unwrap_or_else(|_| SystemTime::now());
                    (modified, meta.len())
                });
                (candidate.path, stamp)
            })
            .collect();
        Self {
            files,
            profile: maho_config::resolve_profile_name(env, None),
        }
    }

    /// Whether every file is old enough that a later change shows in its stamp.
    fn settled(&self, now: SystemTime) -> bool {
        self.files.iter().all(|(_, stamp)| {
            stamp.as_ref().is_none_or(|(modified, _)| {
                now.duration_since(*modified)
                    .is_ok_and(|age| age >= RACY_WINDOW)
            })
        })
    }
}

/// The settings last loaded for each `cwd`, with the stamp of the config they came from.
type Loaded = Mutex<HashMap<PathBuf, (ConfigStamp, Settings)>>;

static LOADED: LazyLock<Loaded> = LazyLock::new(Default::default);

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
    // config of the session cwd for every tool result; this port reuses the previous read of a cwd
    // until the stamps of its config files change (never for a file written in the last 2 s).
    pub fn load(cwd: &Path) -> Self {
        let env = maho_config::process_env();
        // Stamped before the read: a file that changes meanwhile only costs one more load.
        let stamp = ConfigStamp::of(cwd, &env);
        let cached = LOADED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(cwd)
            .filter(|(seen, _)| *seen == stamp)
            .map(|(_, settings)| settings.clone());
        if let Some(settings) = cached {
            return settings;
        }
        let settings = Self::from_view(&maho_config::load_native(cwd, &env).view);
        if stamp.settled(SystemTime::now()) {
            LOADED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(cwd.to_path_buf(), (stamp, settings.clone()));
        }
        settings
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
