//! The session-history scanner shared by the history message, the tools and the desktop RPCs
//! (spec §4.8): Claude Code and Codex transcripts become digests, and they plus mhc's own
//! session files name the projects the person works in.

use serde::Serialize;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use super::state::iso_time;

/// Secret redaction applied to every text field of a digest.
pub type Redact = Arc<dyn Fn(&str) -> String + Send + Sync>;

/// A transcript source; the names are wire facts of the desktop RPCs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Source {
    ClaudeAgent,
    Codex,
}

impl Source {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ClaudeAgent => "claudeAgent",
            Self::Codex => "codex",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "claudeAgent" => Some(Self::ClaudeAgent),
            "codex" => Some(Self::Codex),
            _ => None,
        }
    }

    /// The transcript directory under a home.
    fn transcripts(self, home: &Path) -> PathBuf {
        match self {
            Self::ClaudeAgent => home.join("projects"),
            Self::Codex => home.join("sessions"),
        }
    }
}

/// The source name mhc's own sessions carry in a project's source list.
pub const MHC_SOURCE: &str = "mhc";

/// Reading limits; the defaults are the spec's suggested values.
#[derive(Clone, Copy, Debug)]
pub struct ScanLimits {
    pub meta_bytes: u64,
    pub digest_bytes: u64,
    pub digest_json_bytes: usize,
    pub per_source: usize,
}

impl Default for ScanLimits {
    fn default() -> Self {
        Self {
            meta_bytes: 16 * 1024,
            digest_bytes: 2 * 1024 * 1024,
            digest_json_bytes: 6 * 1024,
            per_source: 4_000,
        }
    }
}

/// Default look-back of a scan.
pub const DEFAULT_WINDOW_DAYS: u32 = 45;

/// Where the transcript homes are: `CLAUDE_CONFIG_DIR` (trimmed, `~` expanded) else
/// `~/.claude`, and `CODEX_HOME` else `~/.codex`.
pub fn default_homes(
    env: &dyn Fn(&str) -> Option<String>,
    home: Option<&Path>,
) -> Vec<(Source, PathBuf)> {
    let from_env = |key: &str| {
        env(key)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .map(|value| expand_home(&value, home))
    };
    let mut homes = Vec::new();
    if let Some(dir) = from_env("CLAUDE_CONFIG_DIR").or_else(|| home.map(|h| h.join(".claude"))) {
        homes.push((Source::ClaudeAgent, dir));
    }
    if let Some(dir) = from_env("CODEX_HOME").or_else(|| home.map(|h| h.join(".codex"))) {
        homes.push((Source::Codex, dir));
    }
    homes
}

fn expand_home(value: &str, home: Option<&Path>) -> PathBuf {
    match (value, home) {
        ("~", Some(home)) => home.to_path_buf(),
        (value, Some(home)) if value.starts_with("~/") => home.join(&value[2..]),
        (value, _) => PathBuf::from(value),
    }
}

/// What one scan reads.
#[derive(Clone)]
pub struct ScanOptions {
    pub homes: Vec<(Source, PathBuf)>,
    /// `<agent dir>/sessions`, whose session files contribute projects only.
    pub mhc_sessions: Option<PathBuf>,
    /// The person's home directory, which is never a project.
    pub home_dir: Option<PathBuf>,
    /// Directories whose contents are never projects (temp dir, managed worktrees, …).
    pub excluded: Vec<PathBuf>,
    /// Only projects at or below this root.
    pub workspace_root: Option<PathBuf>,
    pub window_days: u32,
    /// Most digests to build (newest first); `None` = up to the per-source cap.
    pub max_digests: Option<usize>,
    pub limits: ScanLimits,
    /// Reading stops at this instant.
    pub deadline: Option<Instant>,
    pub redact: Redact,
}

impl ScanOptions {
    pub fn new(homes: Vec<(Source, PathBuf)>, redact: Redact) -> Self {
        Self {
            homes,
            mhc_sessions: None,
            home_dir: None,
            excluded: vec![std::env::temp_dir()],
            workspace_root: None,
            window_days: DEFAULT_WINDOW_DAYS,
            max_digests: None,
            limits: ScanLimits::default(),
            deadline: None,
            redact,
        }
    }

    fn expired(&self) -> bool {
        self.deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
    }

    pub(super) fn is_project_dir(&self, dir: &Path) -> bool {
        if dir.as_os_str().is_empty() || !dir.is_absolute() {
            return false;
        }
        if self.home_dir.as_deref() == Some(dir) {
            return false;
        }
        if self
            .excluded
            .iter()
            .any(|excluded| !excluded.as_os_str().is_empty() && dir.starts_with(excluded))
        {
            return false;
        }
        self.workspace_root
            .as_deref()
            .is_none_or(|root| dir.starts_with(root))
    }
}

/// One transcript summarised; never carries secrets.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Digest {
    pub key: String,
    pub source: String,
    pub session_id: String,
    pub cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_active_at: Option<String>,
    pub message_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_request: Option<String>,
    pub tools: BTreeMap<String, usize>,
    pub files_changed: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    pub truncated: bool,
    #[serde(skip)]
    pub path: PathBuf,
    #[serde(skip)]
    pub modified: Option<SystemTime>,
}

impl Digest {
    pub fn to_json_line(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

/// A directory where real sessions ran.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Project {
    pub path: PathBuf,
    pub sources: BTreeSet<String>,
    pub threads: usize,
    pub last_active: SystemTime,
}

impl Project {
    pub fn to_json(&self) -> Value {
        json!({
            "workspaceRoot": self.path.to_string_lossy(),
            "sources": self.sources,
            "threadCount": self.threads,
            "lastActiveAt": iso_time(self.last_active),
        })
    }
}

/// Found / read / cap counts of one scan lane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub found: usize,
    pub read: usize,
    pub cap: Option<usize>,
}

impl Counts {
    pub fn to_json(self) -> Value {
        json!({"found": self.found, "read": self.read, "cap": self.cap})
    }
}

/// The result of one scan.
#[derive(Clone, Debug)]
pub struct ScanReport {
    pub scan_id: String,
    pub projects: Result<Counts, String>,
    pub sessions: Result<Counts, String>,
    /// Newest first.
    pub project_list: Vec<Project>,
    /// Newest first.
    pub digests: Vec<Digest>,
}

/// A transcript file on disk.
#[derive(Clone, Debug)]
pub struct Transcript {
    pub source: Source,
    pub path: PathBuf,
    pub modified: SystemTime,
}

/// Lists one source's transcripts in the window, newest first, at most `cap`.
pub fn list_transcripts(
    source: Source,
    home: &Path,
    window_days: u32,
    cap: usize,
) -> std::io::Result<(Vec<Transcript>, usize)> {
    let root = source.transcripts(home);
    if !root.is_dir() {
        return Ok((Vec::new(), 0));
    }
    let since = SystemTime::now()
        .checked_sub(Duration::from_secs(u64::from(window_days) * 24 * 60 * 60))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let mut found = Vec::new();
    collect_jsonl(&root, 0, &mut |path, modified| {
        if modified >= since {
            found.push(Transcript {
                source,
                path,
                modified,
            });
        }
    })?;
    found.sort_by_key(|entry| std::cmp::Reverse(entry.modified));
    let total = found.len();
    found.truncate(cap);
    Ok((found, total))
}

fn collect_jsonl(
    dir: &Path,
    depth: usize,
    sink: &mut dyn FnMut(PathBuf, SystemTime),
) -> std::io::Result<()> {
    const MAX_DEPTH: usize = 6;
    for entry in std::fs::read_dir(dir)? {
        let Ok(entry) = entry else { continue };
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() {
            if depth < MAX_DEPTH {
                let _unreadable_subdir = collect_jsonl(&path, depth + 1, sink);
            }
        } else if kind.is_file() && path.extension().is_some_and(|ext| ext == "jsonl") {
            let modified = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            sink(path, modified);
        }
    }
    Ok(())
}

fn read_head(path: &Path, limit: u64) -> std::io::Result<(String, bool)> {
    let file = std::fs::File::open(path)?;
    let size = file.metadata().map_or(0, |meta| meta.len());
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes)?;
    let truncated = size > limit;
    if truncated {
        // The last line may be cut in half; drop it.
        if let Some(end) = bytes.iter().rposition(|byte| *byte == b'\n') {
            bytes.truncate(end);
        }
    }
    Ok((String::from_utf8_lossy(&bytes).into_owned(), truncated))
}

fn lines(text: &str) -> impl Iterator<Item = Map<String, Value>> + '_ {
    text.lines()
        .filter_map(|line| match serde_json::from_str(line) {
            Ok(Value::Object(object)) => Some(object),
            _ => None,
        })
}

fn str_at<'a>(value: &'a Value, path: &str) -> Option<&'a str> {
    value.pointer(path).and_then(Value::as_str)
}

/// Clips `text` to `max` characters on one line.
pub fn clip(text: &str, max: usize) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let mut clipped: String = flat.chars().take(max.saturating_sub(1)).collect();
    clipped.push('…');
    clipped
}

fn block_texts(content: &Value) -> Vec<String> {
    match content {
        Value::String(text) => vec![text.clone()],
        Value::Array(blocks) => blocks
            .iter()
            .filter(|block| {
                matches!(
                    block.get("type").and_then(Value::as_str),
                    Some("text" | "input_text" | "output_text")
                )
            })
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

/// A user text that a person typed, not a tool result or an injected wrapper.
fn typed_request(texts: &[String]) -> Option<String> {
    let text = texts.join("\n");
    let trimmed = text.trim();
    (!trimmed.is_empty() && !trimmed.starts_with('<') && !trimmed.starts_with("Caveat:"))
        .then(|| trimmed.to_owned())
}

#[derive(Default)]
struct Builder {
    session_id: Option<String>,
    cwd: Option<String>,
    title: Option<String>,
    model: Option<String>,
    started_at: Option<String>,
    last_active_at: Option<String>,
    messages: usize,
    first_request: Option<String>,
    tools: BTreeMap<String, usize>,
    files: BTreeSet<String>,
    outcome: Option<String>,
}

impl Builder {
    fn stamp(&mut self, time: Option<&str>) {
        if let Some(time) = time {
            if self.started_at.is_none() {
                self.started_at = Some(time.to_owned());
            }
            self.last_active_at = Some(time.to_owned());
        }
    }

    fn tool(&mut self, name: &str) {
        *self.tools.entry(name.to_owned()).or_default() += 1;
    }
}

fn read_claude(text: &str, builder: &mut Builder) {
    for line in lines(text) {
        let line = Value::Object(line);
        if builder.session_id.is_none() {
            builder.session_id = str_at(&line, "/sessionId").map(str::to_owned);
        }
        if builder.cwd.is_none() {
            builder.cwd = str_at(&line, "/cwd").map(str::to_owned);
        }
        match str_at(&line, "/type") {
            Some("summary") if builder.title.is_none() => {
                builder.title = str_at(&line, "/summary").map(str::to_owned);
            }
            Some("user") => {
                builder.stamp(str_at(&line, "/timestamp"));
                let content = line.pointer("/message/content").unwrap_or(&Value::Null);
                if let Some(request) = typed_request(&block_texts(content)) {
                    builder.messages += 1;
                    if builder.first_request.is_none() {
                        builder.first_request = Some(request);
                    }
                }
            }
            Some("assistant") => {
                builder.stamp(str_at(&line, "/timestamp"));
                builder.messages += 1;
                if let Some(model) = str_at(&line, "/message/model") {
                    builder.model = Some(model.to_owned());
                }
                let content = line.pointer("/message/content").unwrap_or(&Value::Null);
                if let Some(blocks) = content.as_array() {
                    for block in blocks.iter().filter(|b| b["type"] == "tool_use") {
                        let name = block["name"].as_str().unwrap_or("tool");
                        builder.tool(name);
                        if matches!(name, "Edit" | "Write" | "MultiEdit" | "NotebookEdit")
                            && let Some(file) = block
                                .pointer("/input/file_path")
                                .or_else(|| block.pointer("/input/notebook_path"))
                                .and_then(Value::as_str)
                        {
                            builder.files.insert(file.to_owned());
                        }
                    }
                }
                let texts = block_texts(content);
                if !texts.is_empty() {
                    builder.outcome = Some(texts.join("\n"));
                }
            }
            _ => {}
        }
    }
}

fn patch_files(patch: &str, files: &mut BTreeSet<String>) {
    for line in patch.lines() {
        for prefix in ["*** Update File: ", "*** Add File: ", "*** Delete File: "] {
            if let Some(path) = line.strip_prefix(prefix) {
                files.insert(path.trim().to_owned());
            }
        }
    }
}

fn read_codex(text: &str, builder: &mut Builder) {
    for line in lines(text) {
        let line = Value::Object(line);
        let payload = line.get("payload").unwrap_or(&Value::Null);
        match str_at(&line, "/type") {
            Some("session_meta") => {
                builder.session_id = str_at(payload, "/id").map(str::to_owned);
                builder.cwd = str_at(payload, "/cwd").map(str::to_owned);
                builder.stamp(str_at(payload, "/timestamp").or(str_at(&line, "/timestamp")));
            }
            Some("turn_context") => {
                if let Some(model) = str_at(payload, "/model") {
                    builder.model = Some(model.to_owned());
                }
                if builder.cwd.is_none() {
                    builder.cwd = str_at(payload, "/cwd").map(str::to_owned);
                }
            }
            Some("response_item") => {
                builder.stamp(str_at(&line, "/timestamp"));
                match (str_at(payload, "/type"), str_at(payload, "/role")) {
                    (Some("message"), Some("user")) => {
                        let content = payload.get("content").unwrap_or(&Value::Null);
                        if let Some(request) = typed_request(&block_texts(content)) {
                            builder.messages += 1;
                            if builder.first_request.is_none() {
                                builder.first_request = Some(request);
                            }
                        }
                    }
                    (Some("message"), Some("assistant")) => {
                        builder.messages += 1;
                        let texts = block_texts(payload.get("content").unwrap_or(&Value::Null));
                        if !texts.is_empty() {
                            builder.outcome = Some(texts.join("\n"));
                        }
                    }
                    (Some("function_call" | "custom_tool_call"), _) => {
                        let name = str_at(payload, "/name").unwrap_or("tool").to_owned();
                        builder.tool(&name);
                        let input = str_at(payload, "/arguments")
                            .or_else(|| str_at(payload, "/input"))
                            .unwrap_or_default();
                        patch_files(input, &mut builder.files);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

fn session_id_of(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The working directory and session id from the head of a transcript.
pub fn read_meta(transcript: &Transcript, limits: &ScanLimits) -> Option<(String, String)> {
    let (text, _) = read_head(&transcript.path, limits.meta_bytes).ok()?;
    let mut builder = Builder::default();
    match transcript.source {
        Source::ClaudeAgent => read_claude(&text, &mut builder),
        Source::Codex => read_codex(&text, &mut builder),
    }
    let cwd = builder.cwd?;
    let id = builder
        .session_id
        .unwrap_or_else(|| session_id_of(&transcript.path));
    Some((cwd, id))
}

/// Builds the digest of one transcript; `None` when it holds no conversation.
pub fn digest(transcript: &Transcript, options: &ScanOptions) -> Option<Digest> {
    let (text, truncated) = read_head(&transcript.path, options.limits.digest_bytes).ok()?;
    let mut builder = Builder::default();
    match transcript.source {
        Source::ClaudeAgent => read_claude(&text, &mut builder),
        Source::Codex => read_codex(&text, &mut builder),
    }
    if builder.messages == 0 {
        return None;
    }
    // Redact the whole text before clipping: a secret cut at the clip boundary would no longer
    // match the redaction patterns and could survive in part.
    let redact = |text: &str| (options.redact)(text);
    let session_id = builder
        .session_id
        .unwrap_or_else(|| session_id_of(&transcript.path));
    let mut digest = Digest {
        key: format!("{}:{session_id}", transcript.source.as_str()),
        source: transcript.source.as_str().to_owned(),
        session_id,
        cwd: builder.cwd.unwrap_or_default(),
        title: builder.title.map(|t| clip(&redact(&t), 200)),
        model: builder.model,
        started_at: builder.started_at,
        last_active_at: builder
            .last_active_at
            .or_else(|| Some(iso_time(transcript.modified))),
        message_count: builder.messages,
        first_request: builder.first_request.map(|t| clip(&redact(&t), 1_000)),
        tools: builder.tools,
        files_changed: builder
            .files
            .into_iter()
            .take(40)
            .map(|file| redact(&file))
            .collect(),
        outcome: builder.outcome.map(|t| clip(&redact(&t), 1_000)),
        truncated,
        path: transcript.path.clone(),
        modified: Some(transcript.modified),
    };
    fit(&mut digest, options.limits.digest_json_bytes);
    Some(digest)
}

/// Shrinks the digest until its JSON fits `max` bytes.
fn fit(digest: &mut Digest, max: usize) {
    let mut text_limit = 400;
    while digest.to_json_line().len() > max {
        digest.truncated = true;
        if digest.files_changed.len() > 5 {
            digest.files_changed.truncate(5);
        } else if digest.tools.len() > 10 {
            let kept: BTreeMap<String, usize> = digest
                .tools
                .iter()
                .take(10)
                .map(|(name, count)| (name.clone(), *count))
                .collect();
            digest.tools = kept;
        } else if text_limit >= 40 {
            for field in [
                &mut digest.first_request,
                &mut digest.outcome,
                &mut digest.title,
            ] {
                if let Some(text) = field.as_mut() {
                    *text = clip(text, text_limit);
                }
            }
            text_limit /= 2;
        } else {
            digest.first_request = None;
            digest.outcome = None;
            digest.title = None;
            digest.files_changed.clear();
            digest.tools.clear();
            break;
        }
    }
}

fn mhc_projects(
    sessions: &Path,
    options: &ScanOptions,
) -> std::io::Result<Vec<(PathBuf, SystemTime)>> {
    let mut found = Vec::new();
    if !sessions.is_dir() {
        return Ok(found);
    }
    let since = SystemTime::now()
        .checked_sub(Duration::from_secs(
            u64::from(options.window_days) * 24 * 60 * 60,
        ))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let mut files = Vec::new();
    collect_jsonl(sessions, 0, &mut |path, modified| {
        if modified >= since {
            files.push((path, modified));
        }
    })?;
    files.sort_by_key(|file| std::cmp::Reverse(file.1));
    files.truncate(options.limits.per_source);
    for (path, modified) in files {
        if options.expired() {
            break;
        }
        let Ok((text, _)) = read_head(&path, options.limits.meta_bytes) else {
            continue;
        };
        let mut entries = lines(&text);
        let Some(header) = entries.next() else {
            continue;
        };
        if header.get("type").and_then(Value::as_str) != Some("session") {
            continue;
        }
        let Some(cwd) = header.get("cwd").and_then(Value::as_str) else {
            continue;
        };
        let worked =
            entries.any(|entry| entry.get("type").and_then(Value::as_str) == Some("message"));
        if worked {
            found.push((PathBuf::from(cwd), modified));
        }
    }
    Ok(found)
}

fn note_project(
    projects: &mut HashMap<PathBuf, Project>,
    path: PathBuf,
    source: &str,
    modified: SystemTime,
) {
    let project = projects.entry(path.clone()).or_insert_with(|| Project {
        path,
        sources: BTreeSet::new(),
        threads: 0,
        last_active: modified,
    });
    project.sources.insert(source.to_owned());
    project.threads += 1;
    project.last_active = project.last_active.max(modified);
}

/// Runs one scan: projects from every source, digests from the transcript sources.
pub fn scan(scan_id: &str, options: &ScanOptions) -> ScanReport {
    let mut projects: HashMap<PathBuf, Project> = HashMap::new();
    let mut transcripts = Vec::new();
    let mut found = 0usize;
    let mut failure = None;
    for (source, home) in &options.homes {
        if options.expired() {
            break;
        }
        match list_transcripts(
            *source,
            home,
            options.window_days,
            options.limits.per_source,
        ) {
            Ok((listed, total)) => {
                found += total;
                transcripts.extend(listed);
            }
            Err(error) => failure = Some(format!("{}: {error}", source.as_str())),
        }
    }
    transcripts.sort_by_key(|transcript| std::cmp::Reverse(transcript.modified));
    let mut in_scope = Vec::new();
    for transcript in transcripts {
        if options.expired() {
            break;
        }
        let Some((cwd, _)) = read_meta(&transcript, &options.limits) else {
            continue;
        };
        let dir = PathBuf::from(&cwd);
        if !options.is_project_dir(&dir) {
            continue;
        }
        note_project(
            &mut projects,
            dir,
            transcript.source.as_str(),
            transcript.modified,
        );
        in_scope.push(transcript);
    }
    let mut project_failure = failure.clone();
    if let Some(sessions) = &options.mhc_sessions {
        match mhc_projects(sessions, options) {
            Ok(found) => {
                for (dir, modified) in found {
                    if options.is_project_dir(&dir) {
                        note_project(&mut projects, dir, MHC_SOURCE, modified);
                    }
                }
            }
            Err(error) => project_failure = Some(format!("{MHC_SOURCE}: {error}")),
        }
    }
    let max_digests = options.max_digests.unwrap_or(options.limits.per_source);
    let mut digests = Vec::new();
    for transcript in &in_scope {
        if digests.len() >= max_digests || options.expired() {
            break;
        }
        if let Some(digest) = digest(transcript, options) {
            digests.push(digest);
        }
    }
    let mut project_list: Vec<Project> = projects.into_values().collect();
    project_list.sort_by(|a, b| b.last_active.cmp(&a.last_active).then(a.path.cmp(&b.path)));
    let project_counts = Counts {
        found: project_list.len(),
        read: project_list.len(),
        cap: None,
    };
    let session_counts = Counts {
        found,
        read: digests.len(),
        cap: Some(options.limits.per_source),
    };
    ScanReport {
        scan_id: scan_id.to_owned(),
        projects: match project_failure {
            Some(reason) if project_list.is_empty() => Err(reason),
            _ => Ok(project_counts),
        },
        sessions: match failure {
            Some(reason) if digests.is_empty() => Err(reason),
            _ => Ok(session_counts),
        },
        project_list,
        digests,
    }
}

/// `<state dir>/onboarding/scans/<scanId>/digests.jsonl`.
pub fn digests_path(state_dir: &Path, scan_id: &str) -> PathBuf {
    state_dir
        .join("onboarding")
        .join("scans")
        .join(scan_id)
        .join("digests.jsonl")
}

/// Most scan directories kept under `<state dir>/onboarding/scans`, the newest included; older
/// ones are removed when a new scan writes its digests.
pub const KEPT_SCAN_DIRS: usize = 8;

/// Writes the scan's digests, one JSON object per line, readable by the owner only (they hold
/// excerpts of transcripts), then removes scan directories beyond [`KEPT_SCAN_DIRS`].
///
/// # Errors
/// The file could not be written.
pub fn write_digests(state_dir: &Path, report: &ScanReport) -> std::io::Result<PathBuf> {
    let path = digests_path(state_dir, &report.scan_id);
    let Some(dir) = path.parent() else {
        return Err(std::io::Error::other("the digests path has no parent"));
    };
    create_private_dir(dir)?;
    let mut text = String::new();
    for digest in &report.digests {
        text.push_str(&digest.to_json_line());
        text.push('\n');
    }
    write_private(&path, text.as_bytes())?;
    if let Some(scans) = dir.parent() {
        prune_scans(scans, &report.scan_id);
    }
    Ok(path)
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(dir)
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    // `mode` applies only to a new file; an existing one is narrowed as well.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(bytes)
}

/// Removes the scan directories under `scans` beyond the newest [`KEPT_SCAN_DIRS`], ranked by
/// the modification time of their digests file; `current` is always kept. Removal is best
/// effort: a directory that cannot be listed or removed now is retried by the next scan.
fn prune_scans(scans: &Path, current: &str) {
    let Ok(entries) = std::fs::read_dir(scans) else {
        return;
    };
    let mut others: Vec<(SystemTime, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy() != current)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| {
            let path = entry.path();
            let modified = std::fs::metadata(path.join("digests.jsonl"))
                .and_then(|meta| meta.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            (modified, path)
        })
        .collect();
    others.sort_by(|a, b| b.cmp(a));
    for (_, stale) in others.into_iter().skip(KEPT_SCAN_DIRS.saturating_sub(1)) {
        // Best effort by design (see above): a failure leaves the directory for the next scan.
        let _ = std::fs::remove_dir_all(&stale);
    }
}
