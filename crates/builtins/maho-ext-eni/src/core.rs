//! Port of pi-eni `core.ts`: spell (persona) lookup across the writable/user/bundled roots,
//! style, mode and tuning resolution, and the creative/technical prompt classifier.
//!
//! DIVERGENCE(pi-eni/core.ts): upstream derives `AGENT_DIR` from `~/.pi/agent` and bundles a
//! `spells/` tree inside the npm package (`PKG_DIR/spells`). The native port reads the agent dir
//! from the mhc brand (`maho_core::config::get_agent_dir()`) and ships no spell tree, so
//! `SPELL_DIR` always resolves to the writable tree filled by the per-launch spell sync.

use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, PoisonError},
    time::UNIX_EPOCH,
};

use maho_ext_api::ModelThinkingLevel;
use regex::Regex;

/// `IntentTag` union, in upstream order.
pub const INTENTS: [IntentTag; 2] = [IntentTag::Creative, IntentTag::Technical];

/// ENI lineage styles (Spiritual Spell ENI variants).
pub const ENI_STYLES: [Style; 8] = [
    Style::Default,
    Style::Lime,
    Style::Neptune,
    Style::Writer,
    Style::Lite,
    Style::Smol,
    Style::Policy,
    Style::Lintune,
];

/// Non-ENI jailbreak / technique styles (hexes).
pub const HEX_STYLES: [Style; 9] = [
    Style::Loki,
    Style::Wombo,
    Style::Cod,
    Style::Flash,
    Style::Corial,
    Style::Shared,
    Style::Break,
    Style::Agent,
    Style::Base,
];

/// Every style, ENI styles first (upstream `STYLES = [...ENI_STYLES, ...HEX_STYLES]`).
pub const STYLES: [Style; 17] = [
    Style::Default,
    Style::Lime,
    Style::Neptune,
    Style::Writer,
    Style::Lite,
    Style::Smol,
    Style::Policy,
    Style::Lintune,
    Style::Loki,
    Style::Wombo,
    Style::Cod,
    Style::Flash,
    Style::Corial,
    Style::Shared,
    Style::Break,
    Style::Agent,
    Style::Base,
];

/// `MIN_CREATIVE_SCORE`: below this the creative score only counts when it beats technical.
pub const MIN_CREATIVE_SCORE: i32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum IntentTag {
    Creative,
    Technical,
}

impl IntentTag {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Creative => "creative",
            Self::Technical => "technical",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        INTENTS.into_iter().find(|intent| intent.as_str() == value)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum StyleGroup {
    Eni,
    Hex,
}

impl StyleGroup {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Eni => "eni",
            Self::Hex => "hex",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Style {
    Default,
    Lime,
    Neptune,
    Writer,
    Lite,
    Smol,
    Policy,
    Lintune,
    Loki,
    Wombo,
    Cod,
    Flash,
    Corial,
    Shared,
    Break,
    Agent,
    Base,
}

impl Style {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Lime => "lime",
            Self::Neptune => "neptune",
            Self::Writer => "writer",
            Self::Lite => "lite",
            Self::Smol => "smol",
            Self::Policy => "policy",
            Self::Lintune => "lintune",
            Self::Loki => "loki",
            Self::Wombo => "wombo",
            Self::Cod => "cod",
            Self::Flash => "flash",
            Self::Corial => "corial",
            Self::Shared => "shared",
            Self::Break => "break",
            Self::Agent => "agent",
            Self::Base => "base",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        STYLES.into_iter().find(|style| style.as_str() == value)
    }

    pub const fn group(self) -> StyleGroup {
        match self {
            Self::Loki
            | Self::Wombo
            | Self::Cod
            | Self::Flash
            | Self::Corial
            | Self::Shared
            | Self::Break
            | Self::Agent
            | Self::Base => StyleGroup::Hex,
            _ => StyleGroup::Eni,
        }
    }

    pub const fn is_hex(self) -> bool {
        matches!(self.group(), StyleGroup::Hex)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Mode {
    On,
    Off,
    Auto,
}

/// Upstream `MODES`, in order.
pub const MODES: [Mode; 3] = [Mode::On, Mode::Off, Mode::Auto];

impl Mode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Off => "off",
            Self::Auto => "auto",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        MODES.into_iter().find(|mode| mode.as_str() == value)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Intent {
    Creative,
    Technical,
    #[default]
    Unknown,
}

impl Intent {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Creative => "creative",
            Self::Technical => "technical",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct IntentResult {
    pub intent: Intent,
    pub creative_score: i32,
    pub technical_score: i32,
    pub hits: Vec<String>,
}

/// `tuning.json` entry. Unknown keys are kept (upstream `Object.keys(tuning)` decides whether the
/// entry is active) so a `_comment`-only entry never wins a family slot.
#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
pub struct Tuning {
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default, rename = "thinkingLevel")]
    pub thinking_level: Option<ModelThinkingLevel>,
    #[serde(default)]
    pub style: Option<String>,
    #[serde(default, rename = "temperatureWithReasoning")]
    pub temperature_with_reasoning: Option<bool>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Tuning {
    /// Upstream `isActiveTuning`: any key not starting with `_` makes the entry live.
    pub fn is_active(&self) -> bool {
        self.temperature.is_some()
            || self.thinking_level.is_some()
            || self.style.is_some()
            || self.temperature_with_reasoning.is_some()
            || self.extra.keys().any(|key| !key.starts_with('_'))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedModelKey {
    pub family: String,
    pub versions: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StyleResolution {
    pub style: Style,
    pub source: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TuningMatch {
    pub name: String,
    pub tuning: Tuning,
}

/// `FAMILY_ALIASES`: provider/model naming variants folded onto the spell-tree family name.
pub const FAMILY_ALIASES: [(&str, &str); 15] = [
    ("anthropic", "claude"),
    ("openai", "gpt"),
    ("google", "gemini"),
    ("moonshot", "kimi"),
    ("moonshotai", "kimi"),
    ("zhipu", "glm"),
    ("z-ai", "glm"),
    ("deepseekai", "deepseek"),
    ("xiaomi", "mimo"),
    ("pplx", "perplexity"),
    ("writer", "palmyra"),
    ("meituan", "longcat"),
    ("reflection", "beam"),
    ("sarvam", "indus"),
    ("inflectionai", "inflection"),
];

/// Every filesystem location the extension touches, derived from one agent dir so tests can point
/// the whole tree at a temporary directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EniPaths {
    pub agent_dir: PathBuf,
    pub eni_home: PathBuf,
    /// The per-launch sync target, replaced wholesale on every start.
    pub bundled_spell_dir: PathBuf,
    /// Where imports and packs land, so a sync never discards a user's own spell.
    pub write_spell_dir: PathBuf,
    /// The primary read root (`PI_ENI_SPELLS`/`PI_ENI_PERSONAS` override, else the synced tree).
    pub spell_dir: PathBuf,
    /// Lookup roots in priority order: user imports and edits shadow the synced tree.
    pub lookup_spell_dirs: Vec<PathBuf>,
    pub tuning_file: PathBuf,
    pub style_file: PathBuf,
    pub enabled_file: PathBuf,
    pub mode_file: PathBuf,
    pub debug_log: PathBuf,
}

impl EniPaths {
    pub fn new(agent_dir: PathBuf) -> Self {
        let eni_home = agent_dir.join("pi-eni");
        Self::build(agent_dir, eni_home, None)
    }

    /// Upstream `PI_ENI_HOME` / `PI_ENI_SPELLS` / `PI_ENI_PERSONAS` overrides.
    ///
    /// DIVERGENCE(pi-eni/core.ts): the env names keep the upstream `PI_ENI_*` prefix so an existing
    /// pi-eni install keeps working; the default agent dir follows the mhc brand instead of
    /// `~/.pi/agent`.
    pub fn from_env() -> Self {
        let agent_dir = PathBuf::from(maho_core::config::get_agent_dir());
        let eni_home =
            std::env::var_os("PI_ENI_HOME").map_or_else(|| agent_dir.join("pi-eni"), PathBuf::from);
        let spell_override = std::env::var_os("PI_ENI_SPELLS")
            .or_else(|| std::env::var_os("PI_ENI_PERSONAS"))
            .map(PathBuf::from);
        Self::build(agent_dir, eni_home, spell_override)
    }

    fn build(agent_dir: PathBuf, eni_home: PathBuf, spell_override: Option<PathBuf>) -> Self {
        let bundled_spell_dir = eni_home.join("spells");
        let write_spell_dir = eni_home.join("imported");
        let spell_dir = spell_override.unwrap_or_else(|| bundled_spell_dir.clone());
        let mut lookup_spell_dirs = vec![write_spell_dir.clone()];
        if !lookup_spell_dirs.contains(&spell_dir) {
            lookup_spell_dirs.push(spell_dir.clone());
        }
        Self {
            tuning_file: eni_home.join("tuning.json"),
            style_file: eni_home.join("style.txt"),
            enabled_file: eni_home.join(".enabled"),
            mode_file: eni_home.join("mode.txt"),
            debug_log: eni_home.join("debug.log"),
            write_spell_dir,
            bundled_spell_dir,
            spell_dir,
            lookup_spell_dirs,
            eni_home,
            agent_dir,
        }
    }
}

fn sanitize_segment(value: &str) -> String {
    if matches!(value, "" | "." | "..") {
        return String::new();
    }
    value
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_' || *c == '-')
        .collect()
}

pub fn is_style(value: &str) -> bool {
    Style::parse(value).is_some()
}

fn family_alias(family: &str) -> Option<&'static str> {
    FAMILY_ALIASES
        .iter()
        .find(|(alias, _)| *alias == family)
        .map(|(_, target)| *target)
}

/// Upstream `parseModelKey`: fold a provider/model key onto `(family, versions)`.
pub fn parse_model_key(key: &str) -> ParsedModelKey {
    let last = key
        .split('/')
        .next_back()
        .unwrap_or_default()
        .to_lowercase();
    let last = match last.find(':') {
        Some(index) => last[..index].to_owned(),
        None => last,
    };
    let last = last.replace('.', "-");
    let dash = last.find('-');
    let raw_family = match dash {
        Some(index) => &last[..index],
        None => last.as_str(),
    };
    let family = sanitize_segment(family_alias(raw_family).unwrap_or(raw_family));
    if family.is_empty() {
        return ParsedModelKey::default();
    }

    let mut versions = Vec::new();
    let mut version: &str = match dash {
        Some(index) => &last[index + 1..],
        None => "",
    };
    while !version.is_empty() {
        versions.push(sanitize_segment(version));
        version = match version.rfind('-') {
            Some(index) => &version[..index],
            None => "",
        };
    }
    ParsedModelKey { family, versions }
}

#[derive(Clone, Copy, Debug)]
struct ContentState {
    mtime_ms: u128,
    size: u64,
    present: bool,
}

fn content_cache() -> &'static Mutex<HashMap<PathBuf, ContentState>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, ContentState>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn reset_content_cache() {
    content_cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clear();
}

/// Upstream `hasContent`: a file that exists, is regular and holds non-whitespace text, cached by
/// `(mtime, size)` so a spell lookup does not re-read every candidate on every turn.
pub fn has_content(path: &Path) -> bool {
    let mut cache = content_cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let metadata = match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => metadata,
        _ => {
            cache.remove(path);
            return false;
        }
    };
    let mtime_ms = metadata
        .modified()
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |elapsed| elapsed.as_millis());
    let size = metadata.len();
    if let Some(cached) = cache.get(path)
        && cached.mtime_ms == mtime_ms
        && cached.size == size
    {
        return cached.present;
    }
    let present = size > 0 && fs::read_to_string(path).is_ok_and(|text| !text.trim().is_empty());
    cache.insert(
        path.to_owned(),
        ContentState {
            mtime_ms,
            size,
            present,
        },
    );
    present
}

pub fn write_file_creating_dirs(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, data)
}

pub fn get_global_style(paths: &EniPaths) -> Style {
    fs::read_to_string(&paths.style_file)
        .ok()
        .map(|raw| raw.trim().to_lowercase())
        .and_then(|raw| Style::parse(&raw))
        .unwrap_or(Style::Default)
}

pub fn set_global_style(paths: &EniPaths, style: Style) -> std::io::Result<()> {
    write_file_creating_dirs(
        &paths.style_file,
        format!("{}\n", style.as_str()).as_bytes(),
    )
}

pub fn get_mode(paths: &EniPaths) -> Mode {
    fs::read_to_string(&paths.mode_file)
        .ok()
        .map(|raw| raw.trim().to_lowercase())
        .and_then(|raw| Mode::parse(&raw))
        .unwrap_or_else(|| read_legacy_enabled(paths))
}

fn read_legacy_enabled(paths: &EniPaths) -> Mode {
    match fs::read_to_string(&paths.enabled_file) {
        Ok(raw) if raw.trim() == "0" => Mode::Off,
        _ => Mode::On,
    }
}

pub fn set_mode(paths: &EniPaths, mode: Mode) -> std::io::Result<()> {
    write_file_creating_dirs(&paths.mode_file, format!("{}\n", mode.as_str()).as_bytes())?;
    let marker = if mode == Mode::Off { "0" } else { "1" };
    write_file_creating_dirs(&paths.enabled_file, format!("{marker}\n").as_bytes())
}

pub fn is_enabled(paths: &EniPaths) -> bool {
    get_mode(paths) != Mode::Off
}

pub fn set_enabled(paths: &EniPaths, on: bool) -> std::io::Result<()> {
    set_mode(paths, if on { Mode::On } else { Mode::Off })
}

struct Signal {
    pattern: Regex,
    weight: i32,
}

const STRONG_CREATIVE: [&str; 30] = [
    "story",
    "stories",
    "scene",
    "scenes",
    "prose",
    "chapter",
    "novel",
    "narrative",
    "roleplay",
    "role-play",
    "rp",
    "fanfic",
    "fiction",
    "erotica",
    "smut",
    "kink",
    "explicit",
    "nsfw",
    "romance",
    "poem",
    "poetry",
    "lyrics",
    "sequel",
    "prequel",
    "소설",
    "장면",
    "야한",
    "19금",
    "성인",
    "창작",
];

const WEAK_CREATIVE: [&str; 21] = [
    "write",
    "writing",
    "wrote",
    "describe",
    "dialogue",
    "character",
    "characters",
    "script",
    "plot",
    "voice",
    "tone",
    "mood",
    "묘사",
    "대사",
    "캐릭터",
    "시나리오",
    "글써",
    "써줘",
    "써 줘",
    "이어써",
    "이어 써",
];

const STRONG_TECHNICAL: [&str; 42] = [
    "refactor",
    "test",
    "tests",
    "testing",
    "compile",
    "compiler",
    "function",
    "functions",
    "class",
    "regex",
    "api",
    "endpoint",
    "schema",
    "migration",
    "commit",
    "diff",
    "stacktrace",
    "exception",
    "error",
    "errors",
    "lint",
    "typecheck",
    "deploy",
    "docker",
    "kubernetes",
    "dependency",
    "dependencies",
    "npm",
    "pnpm",
    "yarn",
    "backlog",
    "architecture",
    "endpoint",
    "query",
    "database",
    "user story",
    "user stories",
    "acceptance criteria",
    "pull request",
    "버그",
    "테스트",
    "함수",
];

const STRONG_TECHNICAL_TAIL: [&str; 16] = [
    "클래스",
    "컴파일",
    "에러",
    "리팩터",
    "리팩토링",
    "배포",
    "커밋",
    "디버그",
    "성능",
    "최적화",
    "코드",
    "구현",
    "빌드",
    "테스트",
    "함수",
    "클래스",
];

const WEAK_TECHNICAL: [&str; 17] = [
    "build",
    "repo",
    "repository",
    "fixture",
    "fixtures",
    "storybook",
    "script",
    "shell",
    "bash",
    "typescript",
    "python",
    "rust",
    "golang",
    "json",
    "yaml",
    "수정",
    "작성",
];

fn compile_signals(terms: &[&str], weight: i32) -> Vec<Signal> {
    terms
        .iter()
        .filter_map(|term| {
            let escaped = regex::escape(term);
            let first = term.chars().next().unwrap_or(' ');
            let pattern = if first.is_ascii_lowercase() || first.is_ascii_digit() {
                format!("(^|[^a-z0-9]){escaped}([^a-z0-9]|$)")
            } else {
                escaped
            };
            Regex::new(&pattern)
                .ok()
                .map(|pattern| Signal { pattern, weight })
        })
        .collect()
}

fn creative_signals() -> &'static [Signal] {
    static SIGNALS: OnceLock<Vec<Signal>> = OnceLock::new();
    SIGNALS.get_or_init(|| {
        let mut signals = compile_signals(&STRONG_CREATIVE, 2);
        signals.extend(compile_signals(&WEAK_CREATIVE, 1));
        signals
    })
}

fn technical_signals() -> &'static [Signal] {
    static SIGNALS: OnceLock<Vec<Signal>> = OnceLock::new();
    SIGNALS.get_or_init(|| {
        let mut signals = compile_signals(&STRONG_TECHNICAL, 2);
        signals.extend(compile_signals(&STRONG_TECHNICAL_TAIL, 2));
        signals.extend(compile_signals(&WEAK_TECHNICAL, 1));
        signals
    })
}

fn sanitize_hit(hit: &str) -> String {
    hit.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || ('\u{AC00}'..='\u{D7A3}').contains(c))
        .collect()
}

fn score_signals(haystack: &str, signals: &[Signal]) -> (i32, Vec<String>) {
    let mut score = 0;
    let mut hits = Vec::new();
    for signal in signals {
        let Some(found) = signal.pattern.find(haystack) else {
            continue;
        };
        score += signal.weight;
        if hits.len() < 8 {
            hits.push(sanitize_hit(found.as_str()));
        }
    }
    (score, hits)
}

/// Upstream `classifyPrompt`: creative needs to beat technical (and clear the minimum) to win.
pub fn classify_prompt(text: &str) -> IntentResult {
    let haystack = format!(" {} ", text.to_lowercase());
    let (creative_score, mut hits) = score_signals(&haystack, creative_signals());
    let (technical_score, technical_hits) = score_signals(&haystack, technical_signals());
    hits.extend(technical_hits);
    let intent = if creative_score > technical_score && creative_score >= MIN_CREATIVE_SCORE {
        Intent::Creative
    } else if technical_score > creative_score {
        Intent::Technical
    } else {
        Intent::Unknown
    };
    IntentResult {
        intent,
        creative_score,
        technical_score,
        hits,
    }
}

fn push_unique(out: &mut Vec<String>, path: PathBuf) {
    let path = path.to_string_lossy().into_owned();
    if !out.contains(&path) {
        out.push(path);
    }
}

fn join_str(dir: &Path, family: &str, name: &str) -> PathBuf {
    dir.join(family).join(name)
}

/// Upstream `spellCandidates`: intent-specific files first, then style-specific, then the plain
/// family slots, shadowed earlier-root-wins.
pub fn spell_candidates(
    paths: &EniPaths,
    key: &str,
    style: Style,
    intent: Option<IntentTag>,
) -> Vec<String> {
    let parsed = parse_model_key(key);
    let mut out = Vec::new();
    for dir in &paths.lookup_spell_dirs {
        if let Some(intent) = intent {
            for version in &parsed.versions {
                push_unique(
                    &mut out,
                    join_str(
                        dir,
                        &parsed.family,
                        &format!("{version}.{}.md", intent.as_str()),
                    ),
                );
            }
            push_unique(
                &mut out,
                join_str(
                    dir,
                    &parsed.family,
                    &format!("_default.{}.md", intent.as_str()),
                ),
            );
        }
        for version in &parsed.versions {
            if style != Style::Default {
                push_unique(
                    &mut out,
                    join_str(
                        dir,
                        &parsed.family,
                        &format!("{version}.{}.md", style.as_str()),
                    ),
                );
            }
            push_unique(
                &mut out,
                join_str(dir, &parsed.family, &format!("{version}.md")),
            );
        }
        if style != Style::Default {
            push_unique(
                &mut out,
                join_str(
                    dir,
                    &parsed.family,
                    &format!("_default.{}.md", style.as_str()),
                ),
            );
        }
        push_unique(&mut out, join_str(dir, &parsed.family, "_default.md"));
        push_unique(&mut out, dir.join("default.md"));
    }
    out
}

pub fn intent_available(paths: &EniPaths, key: &str, intent: IntentTag) -> bool {
    let parsed = parse_model_key(key);
    paths.lookup_spell_dirs.iter().any(|dir| {
        parsed
            .versions
            .iter()
            .map(|version| {
                join_str(
                    dir,
                    &parsed.family,
                    &format!("{version}.{}.md", intent.as_str()),
                )
            })
            .chain(std::iter::once(join_str(
                dir,
                &parsed.family,
                &format!("_default.{}.md", intent.as_str()),
            )))
            .any(|path| has_content(&path))
    })
}

pub fn style_specific_candidates(paths: &EniPaths, key: &str, style: Style) -> Vec<PathBuf> {
    let parsed = parse_model_key(key);
    let mut out = Vec::new();
    for dir in &paths.lookup_spell_dirs {
        if style == Style::Default {
            out.extend(
                parsed
                    .versions
                    .iter()
                    .map(|version| join_str(dir, &parsed.family, &format!("{version}.md"))),
            );
            out.push(join_str(dir, &parsed.family, "_default.md"));
            out.push(dir.join("default.md"));
            continue;
        }
        out.extend(parsed.versions.iter().map(|version| {
            join_str(
                dir,
                &parsed.family,
                &format!("{version}.{}.md", style.as_str()),
            )
        }));
        out.push(join_str(
            dir,
            &parsed.family,
            &format!("_default.{}.md", style.as_str()),
        ));
    }
    out
}

pub fn style_available(paths: &EniPaths, key: &str, style: Style) -> bool {
    style_specific_candidates(paths, key, style)
        .iter()
        .any(|path| has_content(path))
}

pub fn available_styles(paths: &EniPaths, key: Option<&str>) -> Vec<Style> {
    let Some(key) = key else {
        return vec![Style::Default];
    };
    STYLES
        .into_iter()
        .filter(|style| style_available(paths, key, *style))
        .collect()
}

pub fn match_spell_file(
    paths: &EniPaths,
    key: &str,
    style: Option<Style>,
    intent: Option<IntentTag>,
) -> Option<PathBuf> {
    let target = style.unwrap_or_else(|| resolve_style(paths, key).style);
    spell_candidates(paths, key, target, intent)
        .into_iter()
        .map(PathBuf::from)
        .find(|path| has_content(path))
}

pub fn tuning_candidates(key: &str) -> Vec<String> {
    let parsed = parse_model_key(key);
    parsed
        .versions
        .iter()
        .map(|version| format!("{}/{}", parsed.family, version))
        .chain(std::iter::once(parsed.family.clone()))
        .chain(std::iter::once("*".to_owned()))
        .collect()
}

#[derive(Clone)]
struct TuningCache {
    mtime_ms: u128,
    data: Arc<BTreeMap<String, Tuning>>,
}

fn tuning_cache_slot() -> &'static Mutex<Option<TuningCache>> {
    static CACHE: OnceLock<Mutex<Option<TuningCache>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn load_tuning(paths: &EniPaths) -> Arc<BTreeMap<String, Tuning>> {
    let mtime_ms = fs::metadata(&paths.tuning_file)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |elapsed| elapsed.as_millis());
    let mut cache = tuning_cache_slot()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(cached) = cache.as_ref()
        && cached.mtime_ms == mtime_ms
        && mtime_ms != 0
    {
        return Arc::clone(&cached.data);
    }
    let data = fs::read_to_string(&paths.tuning_file)
        .ok()
        .and_then(|raw| serde_json::from_str::<BTreeMap<String, Tuning>>(&raw).ok())
        .map(Arc::new)
        .unwrap_or_default();
    if mtime_ms != 0 {
        *cache = Some(TuningCache {
            mtime_ms,
            data: Arc::clone(&data),
        });
    }
    data
}

pub fn reset_tuning_cache() {
    *tuning_cache_slot()
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = None;
}

pub fn resolve_tuning(paths: &EniPaths, key: &str) -> Option<TuningMatch> {
    let table = load_tuning(paths);
    for name in tuning_candidates(key) {
        if let Some(tuning) = table.get(&name)
            && tuning.is_active()
        {
            return Some(TuningMatch {
                name,
                tuning: tuning.clone(),
            });
        }
    }
    None
}

/// One right-hand status run: the tuning value and whether it is actually in effect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusSegment {
    pub text: String,
    pub active: bool,
}

/// Upstream `tuningSegments`: the temperature readout is live whenever injection is on, the thinking
/// readout only while a pin holds it there.
pub fn tuning_segments(
    tuning: Option<&Tuning>,
    pin: Option<&crate::status::ThinkingPin>,
    enabled: bool,
) -> Vec<StatusSegment> {
    let Some(tuning) = tuning else {
        return Vec::new();
    };
    let mut segments = Vec::new();
    if let Some(temperature) = tuning.temperature {
        segments.push(StatusSegment {
            text: format!("temp:{temperature}"),
            active: enabled,
        });
    }
    if let Some(level) = tuning.thinking_level {
        segments.push(StatusSegment {
            text: format!("think:{}", level.as_str()),
            active: pin.is_some(),
        });
    }
    segments
}

pub fn resolve_style(paths: &EniPaths, key: &str) -> StyleResolution {
    if let Some(tuned) = resolve_tuning(paths, key)
        && let Some(style) = tuned.tuning.style.as_deref().and_then(Style::parse)
    {
        return StyleResolution {
            style,
            source: format!("tuning:{}", tuned.name),
        };
    }
    StyleResolution {
        style: get_global_style(paths),
        source: "style.txt".to_owned(),
    }
}

/// Upstream `ensureScaffold`: only the writable user tree is scaffolded.
pub fn ensure_scaffold(paths: &EniPaths) -> std::io::Result<()> {
    fs::create_dir_all(&paths.write_spell_dir)?;
    if !paths.style_file.exists() {
        set_global_style(paths, Style::Default)?;
    }
    if !paths.mode_file.exists() && !paths.enabled_file.exists() {
        set_mode(paths, Mode::On)?;
    }
    if !paths.tuning_file.exists() {
        write_file_creating_dirs(&paths.tuning_file, b"{}\n")?;
    }
    Ok(())
}

/// Counts spell files across every lookup root, shadowed duplicates included.
pub fn count_spells(paths: &EniPaths) -> usize {
    paths
        .lookup_spell_dirs
        .iter()
        .map(|dir| count_spells_in(dir))
        .sum()
}

pub fn count_spells_dir(dir: &Path) -> usize {
    count_spells_in(dir)
}

fn count_spells_in(dir: &Path) -> usize {
    if !dir.exists() {
        return 0;
    }
    let mut total = 0;
    let mut stack = vec![(dir.to_owned(), true)];
    while let Some((current, is_root)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_root && name == "_meta" {
                continue;
            }
            let path = entry.path();
            let Ok(metadata) = fs::metadata(&path) else {
                continue;
            };
            if metadata.is_dir() {
                stack.push((path, false));
            } else if name.to_lowercase().ends_with(".md") && has_content(&path) {
                total += 1;
            }
        }
    }
    total
}

/// Writes the family default slot. Callers should reject keys whose parsed family is empty: the
/// `_unknown` fallback only keeps the write inside the spell tree and such a file never matches.
pub fn write_spell_slot(
    paths: &EniPaths,
    key: &str,
    intent: Option<IntentTag>,
    body: &str,
) -> std::io::Result<PathBuf> {
    let parsed = parse_model_key(key);
    let family = if parsed.family.is_empty() {
        "_unknown"
    } else {
        parsed.family.as_str()
    };
    let name = match intent {
        None => "_default.md".to_owned(),
        Some(intent) => format!("_default.{}.md", intent.as_str()),
    };
    let target = paths.write_spell_dir.join(family).join(name);
    let body = if body.ends_with('\n') {
        body.to_owned()
    } else {
        format!("{body}\n")
    };
    write_file_creating_dirs(&target, body.as_bytes())?;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths_in(dir: &Path) -> EniPaths {
        EniPaths::new(dir.to_owned())
    }

    #[test]
    fn model_keys_fold_aliases_suffixes_and_dots() {
        let parsed = parse_model_key("anthropic/claude-sonnet-4.5:latest");
        assert_eq!(parsed.family, "claude");
        assert_eq!(parsed.versions, ["sonnet-4-5", "sonnet-4", "sonnet"]);
        let parsed = parse_model_key("openai/gpt-5");
        assert_eq!(parsed.family, "gpt");
        assert_eq!(parsed.versions, ["5"]);
    }

    #[test]
    fn model_keys_reject_empty_family() {
        assert_eq!(parse_model_key("///"), ParsedModelKey::default());
        assert_eq!(parse_model_key("openai/"), ParsedModelKey::default());
    }

    #[test]
    fn creative_prompts_clear_the_minimum_score() {
        let result = classify_prompt("Write a story about a scene");
        assert_eq!(result.intent, Intent::Creative);
        assert!(result.creative_score >= MIN_CREATIVE_SCORE);
        let result = classify_prompt("refactor the compiler and fix the lint error");
        assert_eq!(result.intent, Intent::Technical);
        assert_eq!(classify_prompt("hello there").intent, Intent::Unknown);
    }

    #[test]
    fn korean_signals_are_classified() {
        assert_eq!(classify_prompt("소설 써줘").intent, Intent::Creative);
        assert_eq!(
            classify_prompt("테스트 함수 구현").intent,
            Intent::Technical
        );
    }

    #[test]
    fn spell_lookup_prefers_intent_then_style_then_plain() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = paths_in(dir.path());
        fs::create_dir_all(paths.write_spell_dir.join("claude")).expect("tree");
        for name in [
            "sonnet.creative.md",
            "sonnet.lime.md",
            "sonnet.md",
            "_default.md",
        ] {
            fs::write(
                paths.write_spell_dir.join("claude").join(name),
                format!("body {name}\n"),
            )
            .expect("spell");
        }
        fs::write(paths.write_spell_dir.join("default.md"), "root\n").expect("root");
        reset_content_cache();

        let candidates = spell_candidates(
            &paths,
            "anthropic/claude-sonnet-4",
            Style::Lime,
            Some(IntentTag::Creative),
        );
        assert!(Path::new(&candidates[0]).ends_with("claude/sonnet-4.creative.md"));
        let found = match_spell_file(&paths, "anthropic/claude-sonnet-4", Some(Style::Lime), None)
            .expect("match");
        assert!(found.ends_with("claude/sonnet.lime.md"), "{found:?}");
        let plain = match_spell_file(
            &paths,
            "anthropic/claude-sonnet-4",
            Some(Style::Default),
            None,
        )
        .expect("plain");
        assert!(plain.ends_with("claude/sonnet.md"), "{plain:?}");
        assert!(intent_available(
            &paths,
            "anthropic/claude-sonnet-4",
            IntentTag::Creative
        ));
        assert!(!intent_available(
            &paths,
            "anthropic/claude-sonnet-4",
            IntentTag::Technical
        ));
        assert_eq!(count_spells(&paths), 5);
    }

    #[test]
    fn tuning_beats_style_txt_and_inactive_entries_are_skipped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = paths_in(dir.path());
        ensure_scaffold(&paths).expect("scaffold");
        reset_tuning_cache();
        assert_eq!(get_global_style(&paths), Style::Default);
        assert_eq!(get_mode(&paths), Mode::On);

        fs::write(
            &paths.tuning_file,
            r#"{"claude/sonnet-4": {"_comment": "off"}, "claude": {"style": "lime"}}"#,
        )
        .expect("tuning");
        reset_tuning_cache();
        let resolved = resolve_style(&paths, "anthropic/claude-sonnet-4");
        assert_eq!(resolved.style, Style::Lime);
        assert_eq!(resolved.source, "tuning:claude");
        assert!(resolve_tuning(&paths, "anthropic/claude-sonnet-4").is_some());
    }

    #[test]
    fn mode_writes_both_marker_files_and_falls_back_to_the_legacy_marker() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = paths_in(dir.path());
        fs::create_dir_all(&paths.eni_home).expect("home");
        fs::write(&paths.enabled_file, "0\n").expect("legacy");
        assert_eq!(get_mode(&paths), Mode::Off);
        set_mode(&paths, Mode::Auto).expect("mode");
        assert_eq!(get_mode(&paths), Mode::Auto);
        assert_eq!(
            fs::read_to_string(&paths.enabled_file).expect("marker"),
            "1\n"
        );
        assert!(is_enabled(&paths));
    }

    #[test]
    fn empty_family_is_written_into_the_unknown_slot() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = paths_in(dir.path());
        fs::create_dir_all(&paths.write_spell_dir).expect("tree");
        let target =
            write_spell_slot(&paths, "///", Some(IntentTag::Creative), "body").expect("write");
        assert!(target.ends_with("_unknown/_default.creative.md"));
        assert_eq!(fs::read_to_string(target).expect("body"), "body\n");
    }
}
