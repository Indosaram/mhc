//! The memory engine's store: which identity a session uses, the git-backed Markdown repository for
//! it, and the writer lock every change to that repository holds.
//!
//! Behaviour spec: `docs/cleanroom/specs/memory-engine.md` §1-§3. The layout comes from
//! [`crate::identity_layout`], linked-worktree resolution from [`crate::git_layout`], the lock from
//! [`crate::lock_acquire`], and the seed files from [`crate::seeds`]; this module joins them and owns
//! the git command line.
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;

use crate::git_layout::{GitEntryKind, GitLayoutProbe, resolve_linked_worktree_source};
use crate::git_status::StatusEntry;
use crate::identity_layout::{MemoryIdentityPaths, build_identity_paths};
use crate::lock_acquire::{
    AcquireError, HeldLock, Liveness, LocalHost, LockState, inspect, try_acquire,
};
use crate::lock_record::{CreateLockRecordOptions, LockHost, LockRecord, create_lock_record};
use crate::store::sha256_hex;

/// Set by a lane for the children it starts; a process with it set runs no engine (§1).
pub const LANE_ENV: &str = "MHC_MEMORY_LANE";
/// The custom entry type that records a session's identity.
pub const BINDING_ENTRY_TYPE: &str = "memory-binding";
/// The binding type earlier builds wrote; read for compatibility, never written.
pub const LEGACY_BINDING_ENTRY_TYPE: &str = "senpi-memory.session-binding";
/// Subject of the commit that seeds a new store.
pub const SEED_COMMIT_SUBJECT: &str = "chore(memory): seed a new memory store";
/// Files larger than this are listed by name only and never read into a prompt.
pub const MAX_PROJECTED_FILE_BYTES: u64 = 256 * 1024;

const GIT_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const PUSH_TIMEOUT: Duration = Duration::from_secs(60);
/// How long git's output may take to end after git exited. Only a helper that keeps the pipe open
/// uses it up.
const PIPE_GRACE: Duration = Duration::from_secs(1);
const WRITER_LOCK_WAIT: Duration = Duration::from_secs(5);
/// Shorter than [`WRITER_LOCK_WAIT`], so a write that waits for a collection still gets its turn.
const COLLECT_TIMEOUT: Duration = Duration::from_secs(4);
/// About how many loose objects a repository holds before they are packed.
const COLLECT_LOOSE_OBJECTS: &str = "gc.auto=1000";
const OBJECT_RACE_ATTEMPTS: u32 = 5;
const OBJECT_RACE_PAUSE: Duration = Duration::from_millis(25);
const WRITER_LOCK_STEP: Duration = Duration::from_millis(25);
const SAFE_ID_MAX: usize = 48;

/// Whether this process may run the engine: not a lane child.
pub fn lane_child(env: &BTreeMap<String, String>) -> bool {
    env.get(LANE_ENV)
        .is_some_and(|value| !value.trim().is_empty())
}

// PERF-DIVERGENCE(memory-engine spec §1): the spec only asks whether `git` runs; this port spawned `git --version` for every engine, status line and MCP server, on the runtime thread during extension registration. A `git` that ran is now remembered for the rest of the process.
/// Whether a `git` executable runs here. A `git` that runs is remembered; a missing one is looked
/// for again, because it can be installed while mhc is up. The lock is held across the probe, so
/// concurrent first callers share one run.
pub fn git_available() -> bool {
    static RUNS: Mutex<bool> = Mutex::new(false);
    let mut runs = RUNS.lock().unwrap_or_else(PoisonError::into_inner);
    if !*runs {
        *runs = Command::new("git")
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
    }
    *runs
}

/// The filesystem-safe form of an identity (§2.2).
pub fn safe_form(raw: &str) -> String {
    let mut out = String::new();
    let mut pending = false;
    for ch in raw.to_lowercase().chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '_' | '-') {
            if pending {
                out.push('-');
            }
            pending = false;
            out.push(ch);
        } else {
            pending = true;
        }
    }
    if pending {
        out.push('-');
    }
    let trim = |text: &str| text.trim_matches(['-', '.']).to_owned();
    let trimmed = trim(&out);
    let cut = trim(&trimmed.chars().take(SAFE_ID_MAX).collect::<String>());
    if cut.is_empty() || cut == "." || cut == ".." {
        "agent".to_owned()
    } else {
        cut
    }
}

/// Reads the real filesystem for linked-worktree resolution.
pub struct FsLayoutProbe;

impl GitLayoutProbe for FsLayoutProbe {
    fn entry_kind(&self, path: &Path) -> Option<GitEntryKind> {
        let metadata = std::fs::metadata(path).ok()?;
        if metadata.is_dir() {
            Some(GitEntryKind::Directory)
        } else if metadata.is_file() {
            Some(GitEntryKind::File)
        } else {
            None
        }
    }

    fn read_text(&self, path: &Path) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    fn real_path(&self, path: &Path) -> Option<PathBuf> {
        path.canonicalize().ok()
    }
}

/// The identity derived from a working directory (§2.1 step 2) when `memory.auto_identity` is
/// unset: the identity existing stores carry, so a linked worktree root keeps the hash of its main
/// checkout path with a trailing separator.
pub fn derive_identity(cwd: &Path, probe: &dyn GitLayoutProbe) -> String {
    derive_with(cwd, probe, |source| source.legacy_hash_source.clone())
}

/// The identity for an explicit `memory.auto_identity: "git"`: a linked worktree resolves to the
/// same identity as its main checkout reached directly.
pub fn derive_git_identity(cwd: &Path, probe: &dyn GitLayoutProbe) -> String {
    derive_with(cwd, probe, |source| source.hash_source.clone())
}

fn derive_with(
    cwd: &Path,
    probe: &dyn GitLayoutProbe,
    hashed: fn(&crate::git_layout::LinkedWorktreeSource) -> PathBuf,
) -> String {
    let (hash_source, slug_source) = match resolve_linked_worktree_source(cwd, probe) {
        Some(source) => (hashed(&source), source.slug_source),
        None => {
            let name = cwd
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            (cwd.to_path_buf(), name)
        }
    };
    let hash: String = sha256_hex(&hash_source.to_string_lossy())
        .chars()
        .take(8)
        .collect();
    format!("{}-{hash}", safe_form(&slug_source))
}

/// The identity derived from the working directory itself, without following a linked worktree
/// to its main checkout (`memory.auto_identity: "path"`).
pub fn derive_path_identity(cwd: &Path) -> String {
    let name = cwd
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let hash: String = sha256_hex(&cwd.to_string_lossy()).chars().take(8).collect();
    format!("{}-{hash}", safe_form(&name))
}

/// The identity for `memory.auto_identity: "remote"` (§2.1): `<slug>-<hash>` over the repository's
/// canonical `origin` URL, the same for every checkout and linked worktree of the repository on every
/// machine. `None` when the repository has no usable origin.
pub fn derive_remote_identity(cwd: &Path, probe: &dyn GitLayoutProbe) -> Option<String> {
    let key = crate::remote_identity::remote_key(cwd, probe)?;
    Some(format!("{}-{}", safe_form(&key.slug), key.hash8()))
}

/// The remote-keyed identity `cwd` uses under `view`, when the view selects remote keying (the
/// default) and the repository has a usable origin; `None` for an explicit `memory.agent`, an
/// explicit `path` or `git` mode, or a repository without an origin.
pub fn remote_identity_with(
    view: &Value,
    cwd: &Path,
    probe: &dyn GitLayoutProbe,
) -> Option<String> {
    if explicit_agent(view).is_some() {
        return None;
    }
    match view
        .pointer("/memory/auto_identity")
        .and_then(Value::as_str)
    {
        None | Some("remote") => derive_remote_identity(cwd, probe),
        Some(_) => None,
    }
}

fn explicit_agent(view: &Value) -> Option<&str> {
    view.pointer("/memory/agent")
        .and_then(Value::as_str)
        .filter(|agent| agent.trim() != "auto" && !agent.trim().is_empty())
}

/// The path-keyed identities `cwd` has had under every earlier mode: the ones a remote-keyed
/// store adopts (§2.5). The remote identity itself is never among them.
pub fn path_keyed_identities(cwd: &Path, probe: &dyn GitLayoutProbe) -> Vec<String> {
    let mut out = Vec::new();
    for identity in [
        derive_identity(cwd, probe),
        derive_git_identity(cwd, probe),
        derive_path_identity(cwd),
    ] {
        if !out.contains(&identity) {
            out.push(identity);
        }
    }
    out
}

/// The identity a session in `cwd` uses when it has no binding (§2.1).
pub fn identity_for(view: &Value, cwd: &Path) -> String {
    identity_with(view, cwd, &FsLayoutProbe)
}

/// [`identity_for`] with an explicit layout probe.
///
/// `memory.auto_identity` is honoured only when the view carries it, which [`engine_view`] keeps
/// only for an explicitly configured key: `path` derives from `cwd` itself, `git` resolves a
/// linked worktree to its main checkout's identity, and `remote` (also what an unset key means)
/// keys the store by the repository's canonical origin, falling back to the identity linked
/// worktrees had before the key existed ([`derive_identity`]) when there is no origin.
pub fn identity_with(view: &Value, cwd: &Path, probe: &dyn GitLayoutProbe) -> String {
    if let Some(agent) = explicit_agent(view) {
        return safe_form(agent);
    }
    match view
        .pointer("/memory/auto_identity")
        .and_then(Value::as_str)
    {
        Some("path") => derive_path_identity(cwd),
        Some("git") => derive_git_identity(cwd, probe),
        _ => derive_remote_identity(cwd, probe).unwrap_or_else(|| derive_identity(cwd, probe)),
    }
}

/// The config view the engine reads: `view` without the schema default of
/// `memory.auto_identity` unless one of the loaded `layers` sets the key explicitly, so an unset key
/// keeps the identity existing users already have.
pub fn engine_view<'a>(view: &Value, layers: impl IntoIterator<Item = &'a Value>) -> Value {
    let explicit = layers
        .into_iter()
        .any(|layer| layer.pointer("/memory/auto_identity").is_some());
    let mut view = view.clone();
    if !explicit && let Some(memory) = view.get_mut("memory").and_then(Value::as_object_mut) {
        memory.remove("auto_identity");
    }
    view
}

/// The engine's config view for `cwd`: the loaded view through [`engine_view`]. Every surface that
/// derives an identity (the session, `mhc memory status`, the memory MCP server, the panel status)
/// reads it this way, so they agree on which store a directory uses.
pub fn load_engine_view(cwd: &Path, env: &maho_config::Env) -> Value {
    let loaded = maho_config::load_native(cwd, env);
    engine_view(&loaded.view, loaded.layers.iter().map(|layer| &layer.value))
}

/// The `memory` config with the identity's `memory.agents.<id>` overrides merged in (§2.3).
#[derive(Clone, Debug, Default)]
pub struct EngineConfig {
    memory: Value,
    categories: Value,
}

fn merge(base: &mut Value, overlay: &Value) {
    match (base, overlay) {
        (Value::Object(base), Value::Object(overlay)) => {
            for (key, value) in overlay {
                match base.get_mut(key) {
                    Some(existing) if existing.is_object() && value.is_object() => {
                        merge(existing, value);
                    }
                    _ => {
                        base.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (base, overlay) => *base = overlay.clone(),
    }
}

impl EngineConfig {
    pub fn for_identity(view: &Value, identity: &str) -> Self {
        let mut memory = view.get("memory").cloned().unwrap_or(Value::Null);
        if !memory.is_object() {
            memory = Value::Object(serde_json::Map::new());
        }
        if let Some(overlay) = view
            .pointer("/memory/agents")
            .and_then(|agents| agents.get(identity))
        {
            merge(&mut memory, overlay);
        }
        Self {
            memory,
            categories: view.get("categories").cloned().unwrap_or(Value::Null),
        }
    }

    fn get(&self, pointer: &str) -> Option<&Value> {
        self.memory.pointer(pointer)
    }

    /// A boolean under `memory`; `pointer` is relative, like `/facts/enabled`.
    pub fn flag(&self, pointer: &str, default: bool) -> bool {
        self.get(pointer)
            .and_then(Value::as_bool)
            .unwrap_or(default)
    }

    pub fn number(&self, pointer: &str, default: u64) -> u64 {
        self.get(pointer).and_then(Value::as_u64).unwrap_or(default)
    }

    pub fn text(&self, pointer: &str) -> Option<String> {
        self.get(pointer)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    }

    /// The model references of category `name`, primary first: the configured models, then the
    /// candidates of a built-in category's delegation lane (the built-in `quick` runs on the fast
    /// lane even when nothing is configured).
    pub fn category_candidates(&self, name: &str) -> Vec<String> {
        let view = serde_json::json!({ "categories": self.categories });
        maho_task::models::category_models(Some(&view), name)
    }

    /// `categories.<name>.model`, or the first of `categories.<name>.models`.
    pub fn category_model(&self, name: &str) -> Option<String> {
        let category = self.categories.get(name)?;
        let first = category
            .get("models")
            .and_then(Value::as_array)
            .and_then(|models| models.first())
            .and_then(|entry| {
                entry
                    .as_str()
                    .or_else(|| entry.get("model").and_then(Value::as_str))
            });
        first
            .or_else(|| category.get("model").and_then(Value::as_str))
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(str::to_owned)
    }
}

/// The identity a binding entry names, newest first, when it may still be used (§2.4).
pub fn bound_identity<'a>(
    entries: impl DoubleEndedIterator<Item = &'a Value>,
    root: &Path,
) -> Option<String> {
    for entry in entries.rev() {
        if entry.get("type").and_then(Value::as_str) != Some("custom") {
            continue;
        }
        let kind = entry.get("customType").and_then(Value::as_str);
        if kind != Some(BINDING_ENTRY_TYPE) && kind != Some(LEGACY_BINDING_ENTRY_TYPE) {
            continue;
        }
        let identity = entry.pointer("/data/identity").and_then(Value::as_str)?;
        let usable =
            safe_form(identity) == identity && build_identity_paths(root, identity).repo.is_dir();
        return usable.then(|| identity.to_owned());
    }
    None
}

/// The data of a new `memory-binding` entry.
pub fn binding_data(store: &MemoryStore, now_ms: i64) -> Value {
    serde_json::json!({
        "identity": store.identity,
        "repoPathHash": sha256_hex(&store.paths.repo.to_string_lossy()),
        "boundAt": now_ms,
    })
}

/// What one git command printed.
#[derive(Debug)]
pub struct GitOutput {
    pub success: bool,
    /// The exit code, when the process exited normally.
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

impl GitOutput {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    /// The first line of stderr, for a failure report.
    pub fn reason(&self) -> String {
        self.stderr
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("git failed")
            .to_owned()
    }

    /// Whether git failed because a concurrent `git prune` removed the empty `.git/objects/<xx>`
    /// directory it was about to write into. The same command succeeds when it runs again.
    fn lost_object_directory(&self) -> bool {
        !self.success
            && self
                .stderr
                .contains("unable to create temporary file: No such file or directory")
    }
}

/// Run a git command again while it fails by [`GitOutput::lost_object_directory`], calling `undo`
/// after each such failure.
fn retry_object_race(
    run: impl Fn() -> Result<GitOutput, String>,
    undo: impl Fn(),
) -> Result<GitOutput, String> {
    let mut pause = OBJECT_RACE_PAUSE;
    for _ in 1..OBJECT_RACE_ATTEMPTS {
        let output = run()?;
        if !output.lost_object_directory() {
            return Ok(output);
        }
        undo();
        blocking_in_place(|| std::thread::sleep(pause));
        pause *= 2;
    }
    run()
}

/// Run git in `dir` with no prompt, no pager and the user's hooks disabled, killed after `timeout`.
/// The repository is the one `dir` belongs to, whatever repository this process was started for.
pub fn run_git(
    dir: &Path,
    hooks: &Path,
    args: &[&str],
    stdin: Option<&[u8]>,
    timeout: Duration,
) -> Result<GitOutput, String> {
    run_git_on(dir, hooks, None, args, stdin, timeout)
}

/// [`run_git`] on the index file `index` instead of the repository's own.
fn run_git_on(
    dir: &Path,
    hooks: &Path,
    index: Option<&Path>,
    args: &[&str],
    stdin: Option<&[u8]>,
    timeout: Duration,
) -> Result<GitOutput, String> {
    let mut command = git_command(dir, hooks, args);
    maho_support::clear_repository_env(&mut command);
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    run_to_exit(command, git_label(args), stdin, timeout)
}

/// [`run_git`] for code that git itself started as a hook: it keeps the repository and index git
/// exported, because `git commit -a` stages into a temporary index only `GIT_INDEX_FILE` names.
pub(crate) fn run_git_in_hook(
    dir: &Path,
    hooks: &Path,
    args: &[&str],
    timeout: Duration,
) -> Result<GitOutput, String> {
    run_to_exit(
        git_command(dir, hooks, args),
        git_label(args),
        None,
        timeout,
    )
}

fn git_label<'a>(args: &[&'a str]) -> &'a str {
    args.first().copied().unwrap_or_default()
}

fn git_command(dir: &Path, hooks: &Path, args: &[&str]) -> Command {
    #[cfg(test)]
    assert!(
        args.iter().map(|arg| arg.len() + 3).sum::<usize>() < 32_000,
        "a git {} command line Windows cannot start",
        args[0]
    );
    let mut command = Command::new("git");
    command
        .arg("--no-pager")
        .arg("-c")
        .arg(format!("core.hooksPath={}", hooks.display()))
        .arg("-c")
        .arg("core.quotePath=true")
        // Files are read as they are on disk, so git must not write other bytes than it stored.
        .arg("-c")
        .arg("core.autocrlf=false")
        .arg("-c")
        .arg("core.eol=lf")
        // A commit or merge must not start a collection that outlives it and races the next write;
        // [`MemoryStore::collect_garbage`] does that work under the writer lock.
        .arg("-c")
        .arg("maintenance.auto=false")
        .arg("-c")
        .arg("gc.auto=0")
        .args(args)
        .current_dir(dir)
        // Failures are recognised by their text, which git translates.
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat");
    command
}

/// Run `command` (reported as `git <label>`) until it exits or `timeout` passes, feeding it
/// `stdin`. A helper git leaves behind (fsmonitor, a credential cache) may keep the pipes open, so
/// after the exit the output gets [`PIPE_GRACE`] to end and unread input is abandoned.
fn run_to_exit(
    mut command: Command,
    label: &str,
    stdin: Option<&[u8]>,
    timeout: Duration,
) -> Result<GitOutput, String> {
    command
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| format!("git {label}: {error}"))?;
    if let (Some(mut pipe), Some(bytes)) = (child.stdin.take(), stdin.map(<[u8]>::to_vec)) {
        std::thread::spawn(move || {
            let _ignored = pipe.write_all(&bytes);
        });
    }
    let stdout = PipeReader::start(child.stdout.take());
    let stderr = PipeReader::start(child.stderr.take());
    let status = match wait_timeout::ChildExt::wait_timeout(&mut child, timeout) {
        Ok(Some(status)) => status,
        Ok(None) => {
            let _ignored = child.kill();
            let _ignored = child.wait();
            return Err(format!(
                "git {label} timed out after {}s",
                timeout.as_secs()
            ));
        }
        Err(error) => return Err(format!("git: {error}")),
    };
    let deadline = Instant::now() + PIPE_GRACE;
    Ok(GitOutput {
        success: status.success(),
        code: status.code(),
        stdout: stdout.finish(deadline),
        stderr: String::from_utf8_lossy(&stderr.finish(deadline)).into_owned(),
    })
}

/// Reads one output pipe on its own thread, which stops at the first read after the reader is gone.
struct PipeReader {
    bytes: Arc<Mutex<Vec<u8>>>,
    /// Disconnects when the pipe has ended.
    ended: mpsc::Receiver<()>,
}

impl PipeReader {
    fn start(pipe: Option<impl Read + Send + 'static>) -> Self {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let (open, ended) = mpsc::channel();
        if let Some(mut pipe) = pipe {
            let target = Arc::downgrade(&bytes);
            std::thread::spawn(move || {
                let _open: mpsc::Sender<()> = open;
                let mut chunk = [0; 16 * 1024];
                loop {
                    let count = match pipe.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(count) => count,
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    };
                    let Some(bytes) = target.upgrade() else {
                        break;
                    };
                    bytes
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .extend_from_slice(&chunk[..count]);
                }
            });
        }
        Self { bytes, ended }
    }

    /// Everything read once the pipe ended, or by `deadline` when something still holds it open.
    fn finish(self, deadline: Instant) -> Vec<u8> {
        let _ended = self
            .ended
            .recv_timeout(deadline.saturating_duration_since(Instant::now()));
        std::mem::take(&mut *self.bytes.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// Whether `path` names memory content (§4.1): the union of the content homes.
pub fn is_content_path(path: &str) -> bool {
    if path.contains(['\n', '\r']) {
        return false;
    }
    if let Some(rest) = path.strip_prefix("skills/") {
        return rest
            .strip_suffix("/SKILL.md")
            .is_some_and(|slug| !slug.is_empty() && !slug.contains('/'));
    }
    ["system/", "notes/", "people/", "project/", "reference/"]
        .iter()
        .any(|home| {
            path.strip_prefix(home)
                .is_some_and(|rest| rest.len() > 3 && rest.ends_with(".md"))
        })
}

/// One committed content file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommittedFile {
    pub path: String,
    pub bytes: u64,
    /// `None` when the file is over [`MAX_PROJECTED_FILE_BYTES`].
    pub content: Option<String>,
    /// The file is not UTF-8: `content` has replacement characters where bytes were lost. It can be
    /// shown or searched, never stored or sent as the note.
    pub damaged: bool,
}

/// The paths a write touched, and the git commit that recorded them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Committed {
    pub sha: String,
    pub paths: Vec<String>,
}

/// The `.git/config` bytes of each repository [`MemoryStore::prepare`] finished in this process.
static PREPARED_REPOS: std::sync::Mutex<BTreeMap<PathBuf, Vec<u8>>> =
    std::sync::Mutex::new(BTreeMap::new());

fn prepared_repos() -> std::sync::MutexGuard<'static, BTreeMap<PathBuf, Vec<u8>>> {
    PREPARED_REPOS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Whether a local `.git/config` already carries every key [`MemoryStore::prepare`] checks.
/// Falls back (`false`) on includes, bare/worktree repos, or any missing/ambiguous key.
fn git_config_is_prepared(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let mut section = String::new();
    let mut has_user_name = false;
    let mut has_user_email = false;
    let mut has_commit_gpgsign = false;
    let mut autocrlf_false = false;
    let mut eol_lf = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[')
            && let Some(header) = rest.strip_suffix(']')
        {
            let name = header
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if name == "include" || name == "includeif" {
                return false;
            }
            section = if header.contains('"') {
                String::new()
            } else {
                name
            };
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.split(['#', ';']).next().unwrap_or("").trim();
        match (section.as_str(), key.as_str()) {
            ("core", "bare") if value.eq_ignore_ascii_case("true") => return false,
            ("core", "worktree") => return false,
            ("core", "autocrlf") => autocrlf_false = value == "false",
            ("core", "eol") => eol_lf = value == "lf",
            ("user", "name") => has_user_name = !value.is_empty(),
            ("user", "email") => has_user_email = !value.is_empty(),
            ("commit", "gpgsign") => has_commit_gpgsign = !value.is_empty(),
            _ => {}
        }
    }
    has_user_name && has_user_email && has_commit_gpgsign && autocrlf_false && eol_lf
}

fn git_config_may_have_upstream(text: &str) -> bool {
    text.lines().any(|raw| {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix('[') {
            let name = rest
                .trim_end_matches(']')
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            name == "branch" || name == "include" || name == "includeif"
        } else {
            false
        }
    })
}

/// A file on disk that differs from `HEAD` only by line endings.
pub(crate) struct LineEndingChange {
    target: PathBuf,
    found: String,
    committed: String,
}

impl LineEndingChange {
    /// Write the committed text back, unless the file was edited since it was found.
    fn undo(&self) {
        if std::fs::read_to_string(&self.target).is_ok_and(|text| text == self.found)
            && let Err(error) = write_atomic(&self.target, self.committed.as_bytes())
        {
            warn(&format!("memory line endings: {error}"));
        }
    }
}

/// Fast, allocation-free 128-bit streaming fingerprint for in-memory corpus cache validation.
///
/// Covers every byte of every path and content string with explicit length framing so any edit
/// (including same-length, same-mtime edits), addition, deletion, or rename produces a distinct
/// fingerprint without spawning `git` or running cryptographic hashing on every warm recall.
pub(crate) struct CorpusHasher {
    h1: u64,
    h2: u64,
}

impl CorpusHasher {
    const K1: u64 = 0x9e37_79b9_7f4a_7c15;
    const K2: u64 = 0xbf58_476d_1ce4_e5b9;
    const M1: u64 = 0x517c_c1b7_2722_0a95;
    const M2: u64 = 0x94d0_49bb_1331_11eb;

    pub(crate) fn new() -> Self {
        Self {
            h1: 0x243f_6a88_85a3_08d3,
            h2: 0x1319_8a2e_0370_7344,
        }
    }

    #[inline]
    pub(crate) fn write_u64(&mut self, value: u64) {
        self.h1 = (self.h1 ^ value).wrapping_mul(Self::M1).rotate_left(27) ^ Self::K1;
        self.h2 = self
            .h2
            .wrapping_add(value)
            .wrapping_mul(Self::M2)
            .rotate_left(31)
            ^ Self::K2;
    }

    pub(crate) fn write_bytes(&mut self, bytes: &[u8]) {
        self.write_u64(bytes.len() as u64);
        let mut chunks = bytes.chunks_exact(8);
        for chunk in &mut chunks {
            let word = u64::from_le_bytes([
                chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
            ]);
            self.write_u64(word);
        }
        let remainder = chunks.remainder();
        if !remainder.is_empty() {
            let mut tail = [0u8; 8];
            tail[..remainder.len()].copy_from_slice(remainder);
            self.write_u64(u64::from_le_bytes(tail));
        }
    }

    pub(crate) fn finish(self) -> [u64; 2] {
        let mix = |mut x: u64| {
            x ^= x >> 30;
            x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
            x ^= x >> 27;
            x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
            x ^ (x >> 31)
        };
        [
            mix(self.h1 ^ self.h2.rotate_left(17)),
            mix(self.h2 ^ self.h1.rotate_left(23)),
        ]
    }
}

#[derive(Clone, Debug)]
struct CachedRecallCorpus {
    fingerprint: [u64; 2],
    corpus: Arc<crate::select::PreparedRecallCorpus>,
}

/// One identity's store: `repo/` plus its `runtime/` directories.
#[derive(Clone, Debug)]
pub struct MemoryStore {
    pub identity: String,
    pub paths: MemoryIdentityPaths,
    recall_cache: Arc<Mutex<Option<CachedRecallCorpus>>>,
}

impl MemoryStore {
    pub fn new(root: &Path, identity: &str) -> Self {
        Self {
            identity: identity.to_owned(),
            paths: build_identity_paths(root, identity),
            recall_cache: Arc::new(Mutex::new(None)),
        }
    }

    /// Return a cached [`crate::select::PreparedRecallCorpus`] matching `fingerprint`,
    /// or build and cache a fresh one when any note path or content changed.
    // PERF-DIVERGENCE(memory-engine.md §5.2, §6): caches the lazily-built inverted BM25 index and
    // pre-normalized haystacks per content/path fingerprint so repeated recall/search turns
    // against an unchanged corpus skip full re-indexing without spawning `git`, while any commit
    // or uncommitted edit invalidates the cache immediately.
    pub(crate) fn cached_recall_corpus(
        &self,
        fingerprint: [u64; 2],
        build: impl FnOnce() -> crate::select::PreparedRecallCorpus,
    ) -> Arc<crate::select::PreparedRecallCorpus> {
        let mut cache = self
            .recall_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = cache.as_ref()
            && entry.fingerprint == fingerprint
        {
            return Arc::clone(&entry.corpus);
        }
        let corpus = Arc::new(build());
        *cache = Some(CachedRecallCorpus {
            fingerprint,
            corpus: Arc::clone(&corpus),
        });
        corpus
    }

    pub(crate) fn hooks_dir(&self) -> PathBuf {
        self.paths.runtime.join("no-hooks")
    }

    /// Run git in `dir` (the repo or one of its worktrees) with the engine's settings.
    pub fn git_in(&self, dir: &Path, args: &[&str]) -> Result<GitOutput, String> {
        run_git(dir, &self.hooks_dir(), args, None, GIT_TIMEOUT)
    }

    pub fn git(&self, args: &[&str]) -> Result<GitOutput, String> {
        self.git_in(&self.paths.repo, args)
    }

    /// Run git and require success.
    pub fn git_ok(&self, dir: &Path, args: &[&str]) -> Result<String, String> {
        self.git_fed(dir, None, args, None)
    }

    /// [`MemoryStore::git_ok`] with `stdin`, on the index file `index` when one is named.
    fn git_fed(
        &self,
        dir: &Path,
        index: Option<&Path>,
        args: &[&str],
        stdin: Option<&[u8]>,
    ) -> Result<String, String> {
        let hooks = self.hooks_dir();
        let output = retry_object_race(
            || run_git_on(dir, &hooks, index, args, stdin, GIT_TIMEOUT),
            || {},
        )?;
        if output.success {
            Ok(output.text())
        } else {
            Err(format!(
                "git {}: {}",
                args.first().unwrap_or(&""),
                output.reason()
            ))
        }
    }

    /// Run the merge `args` in `dir`. A merge that failed while writing its commit is still in
    /// progress and has to be aborted before it can run again.
    pub(crate) fn merge_in(&self, dir: &Path, args: &[&str]) -> Result<GitOutput, String> {
        retry_object_race(
            || self.git_in(dir, args),
            || {
                let _ignored = self.git_in(dir, &["merge", "--abort"]);
            },
        )
    }

    /// Pack the repository when it has collected many loose objects or packs (§3.4); git decides
    /// whether it has. A store somebody is writing to is left for the next session.
    pub(crate) fn collect_garbage(&self) {
        let lock = crate::locks::memory_writer_lock_path(&self.paths.locks);
        let Ok(_guard) = acquire_lock(&lock, "memory-gc", Duration::ZERO) else {
            return;
        };
        let collected = run_git(
            &self.paths.repo,
            &self.hooks_dir(),
            &[
                "-c",
                COLLECT_LOOSE_OBJECTS,
                "-c",
                "gc.autoDetach=false",
                "gc",
                "--auto",
                "--quiet",
            ],
            None,
            COLLECT_TIMEOUT,
        );
        match collected {
            Ok(output) if output.success => {}
            Ok(output) => warn(&format!("memory gc: {}", output.reason())),
            Err(error) => warn(&format!("memory gc: {error}")),
        }
    }

    /// Make the store usable; idempotent (§3.1). Returns whether it seeded a new store.
    pub fn open(&self) -> Result<bool, String> {
        self.prepare()?;
        if self.head().is_some() {
            return Ok(false);
        }
        let guard = self.writer_lock("memory-seed")?;
        self.seed(&guard)
    }

    /// Create the store's directories and the repository with its local identity.
    fn prepare(&self) -> Result<(), String> {
        let directories = [
            &self.paths.repo,
            &self.paths.locks,
            &self.paths.reflection,
            &self.paths.reflection_sessions,
            &self.paths.worktrees,
            &self.paths.push_queue,
            &self.paths.facts_queue,
            &self.paths.recall_ledger,
        ];
        for directory in directories {
            std::fs::create_dir_all(directory)
                .map_err(|error| format!("{}: {error}", directory.display()))?;
        }
        std::fs::create_dir_all(self.hooks_dir()).map_err(|error| error.to_string())?;
        // PERF-DIVERGENCE(memory store open): every open re-checks the repository and its local
        // identity with five git calls; this port skips them while `.git/config` still holds the
        // bytes it had when this process last finished preparing the same repository, or when
        // `.git/HEAD` and `.git/config` already carry every required local key on cold start.
        let config = self.paths.repo.join(".git").join("config");
        let config_bytes = std::fs::read(&config).ok();
        if prepared_repos()
            .get(&self.paths.repo)
            .is_some_and(|prepared| Some(prepared) == config_bytes.as_ref())
        {
            return Ok(());
        }
        if let Some(bytes) = config_bytes.as_deref()
            && self.paths.repo.join(".git").join("HEAD").is_file()
            && git_config_is_prepared(bytes)
        {
            prepared_repos().insert(self.paths.repo.clone(), bytes.to_vec());
            return Ok(());
        }
        let inside = self
            .git(&["rev-parse", "--is-inside-work-tree"])
            .is_ok_and(|output| output.success && output.text().trim() == "true");
        let top_is_repo = self
            .git(&["rev-parse", "--show-toplevel"])
            .ok()
            .filter(|output| output.success)
            .and_then(|output| PathBuf::from(output.text().trim()).canonicalize().ok())
            == self.paths.repo.canonicalize().ok();
        if !inside || !top_is_repo {
            self.git_ok(&self.paths.repo, &["init", "-q"])?;
        }
        let email = format!("{}@mhc.local", self.identity);
        for (key, value) in [
            ("user.name", "mhc memory"),
            ("user.email", email.as_str()),
            ("commit.gpgsign", "false"),
        ] {
            let present = self
                .git(&["config", "--local", "--get", key])
                .is_ok_and(|output| output.success);
            if !present {
                self.git_ok(&self.paths.repo, &["config", "--local", key, value])?;
            }
        }
        // For a git the owner or an agent runs here by hand; mhc's own git carries these settings, so
        // a store that cannot be pinned now opens all the same and the next open tries again.
        let mut pinned = true;
        for (key, value) in [
            ("core.autocrlf", "false"),
            ("core.eol", "lf"),
            ("maintenance.auto", "false"),
            ("gc.auto", "0"),
        ] {
            let set = self
                .git_in(&self.paths.repo, &["config", "--local", "--get", key])
                .is_ok_and(|output| output.success && output.text().trim() == value);
            if !set
                && let Err(error) =
                    self.git_ok(&self.paths.repo, &["config", "--local", key, value])
            {
                warn(&format!("memory: {key} is not pinned: {error}"));
                pinned = false;
            }
        }
        if pinned && let Ok(bytes) = std::fs::read(&config) {
            prepared_repos().insert(self.paths.repo.clone(), bytes);
        }
        Ok(())
    }

    /// [`MemoryStore::open`] for a caller that already holds the writer lock (`/memfs reset`
    /// replaces the repository and seeds the new one in one critical section).
    pub fn open_holding(&self, writer: &WriterGuard) -> Result<bool, String> {
        self.prepare()?;
        if self.head().is_some() {
            return Ok(false);
        }
        self.seed(writer)
    }

    /// Write and commit the seed files; the writer lock is held by the caller.
    fn seed(&self, _writer: &WriterGuard) -> Result<bool, String> {
        let mut written = Vec::new();
        for seed in crate::seeds::default_seed_files() {
            let target = self.paths.repo.join(&seed.relative_path);
            if target.exists() {
                continue;
            }
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            }
            std::fs::write(&target, &seed.content).map_err(|error| error.to_string())?;
            written.push(seed.relative_path);
        }
        Ok(self.commit_paths(&written, SEED_COMMIT_SUBJECT)?.is_some())
    }

    /// The commit `HEAD` names, or `None` before the first commit.
    pub fn head(&self) -> Option<String> {
        self.git(&["rev-parse", "--verify", "-q", "HEAD"])
            .ok()
            .filter(|output| output.success)
            .map(|output| output.text().trim().to_owned())
    }

    /// Stage exactly `paths` and commit them; `None` when nothing changed (§3.4).
    ///
    /// The caller holds the writer lock.
    pub fn commit_paths(&self, paths: &[String], message: &str) -> Result<Option<String>, String> {
        self.commit_paths_in(&self.paths.repo, paths, message)
    }

    /// Paths go to git on stdin and mean themselves: a command line holds 32,767 characters on
    /// Windows, and a pathspec would read `[a].md` as a pattern. `update-index` does both in every
    /// git version, unlike `--pathspec-from-file` (git 2.26).
    pub fn commit_paths_in(
        &self,
        dir: &Path,
        paths: &[String],
        message: &str,
    ) -> Result<Option<String>, String> {
        if paths.is_empty() {
            return Ok(None);
        }
        let mut listed = paths.join("\0").into_bytes();
        listed.push(0);
        let stage = [
            "update-index",
            "-z",
            "--add",
            "--remove",
            "--replace",
            "--stdin",
        ];
        self.git_fed(dir, None, &stage, Some(&listed))?;
        let staged = self.git_ok(
            dir,
            &["diff", "--cached", "--name-only", "--no-renames", "-z"],
        )?;
        let wanted: BTreeSet<&str> = paths.iter().map(String::as_str).collect();
        let (ours, others): (Vec<&str>, Vec<&str>) = staged
            .split('\0')
            .filter(|path| !path.is_empty())
            .partition(|path| wanted.contains(path));
        if ours.is_empty() {
            return Ok(None);
        }
        if self
            .git_in(dir, &["rev-parse", "-q", "--verify", "MERGE_HEAD"])?
            .success
        {
            return Err("git commit: a merge is in progress".to_owned());
        }
        let commit = ["commit", "-q", "--no-verify", "-m", message];
        if others.is_empty() {
            self.git_ok(dir, &commit)?;
        } else {
            // Something else is staged and stays so: commit from an index that has only `paths`.
            let index = self
                .paths
                .runtime
                .join(format!("commit-index-{}", crate::random_ids::random_id()));
            let index = std::path::absolute(&index).map_err(|error| error.to_string())?;
            let head = self.git_in(dir, &["rev-parse", "-q", "--verify", "HEAD"])?;
            let committed = if head.success {
                self.git_fed(dir, Some(&index), &["read-tree", "HEAD"], None)
            } else {
                Ok(String::new())
            }
            .and_then(|_| self.git_fed(dir, Some(&index), &stage, Some(&listed)))
            .and_then(|_| self.git_fed(dir, Some(&index), &commit, None));
            let _missing = std::fs::remove_file(&index);
            committed?;
        }
        Ok(Some(
            self.git_ok(dir, &["rev-parse", "HEAD"])?.trim().to_owned(),
        ))
    }

    /// The files that differ from `HEAD` only by line endings.
    pub(crate) fn line_ending_changes(&self) -> Result<Vec<LineEndingChange>, String> {
        let mut changes = Vec::new();
        for file in self.committed_files()? {
            let Some(committed) = file.content else {
                continue;
            };
            let target = self.paths.repo.join(&file.path);
            let Ok(text) = std::fs::read_to_string(&target) else {
                continue;
            };
            if text != committed && text.replace("\r\n", "\n") == committed.replace("\r\n", "\n") {
                changes.push(LineEndingChange {
                    target,
                    found: text,
                    committed,
                });
            }
        }
        Ok(changes)
    }

    /// Give files that differ from `HEAD` only by line endings their committed text back: a git
    /// with `core.autocrlf=true` checked them out, nobody edited them. A file that cannot be
    /// restored stays as it is and holds nothing else back.
    fn restore_line_endings(&self) {
        match self.line_ending_changes() {
            Ok(changes) => {
                for change in changes {
                    change.undo();
                }
            }
            Err(error) => warn(&format!("memory line endings: {error}")),
        }
    }

    /// Put `paths` back in the index as `HEAD` has them. The caller holds the writer lock.
    pub(crate) fn unstage_paths(&self, paths: &BTreeSet<&str>) -> Result<(), String> {
        let repo = &self.paths.repo;
        let tree = self.git_ok(repo, &["ls-tree", "-r", "-z", "HEAD"])?;
        let mut absent = paths.clone();
        let mut entries = String::new();
        let mut oid_length = 40;
        for record in tree.split('\0') {
            let Some((entry, path)) = record.split_once('\t') else {
                continue;
            };
            oid_length = entry.rsplit(' ').next().map_or(oid_length, str::len);
            if absent.remove(path) {
                entries.push_str(record);
                entries.push('\0');
            }
        }
        for path in absent {
            entries.push_str(&format!("0 {}\t{path}\0", "0".repeat(oid_length)));
        }
        self.git_fed(
            repo,
            None,
            &["update-index", "-z", "--index-info"],
            Some(entries.as_bytes()),
        )
        .map(|_| ())
    }

    /// Whether this repository never had a commit, so it holds no memory. `false` for one whose
    /// `HEAD` should name a commit and cannot be read. Reads files only: most stores of a machine
    /// may be like this.
    pub fn never_committed(&self) -> bool {
        let git = self.paths.repo.join(".git");
        let Ok(head) = std::fs::read_to_string(git.join("HEAD")) else {
            return false;
        };
        let Some(branch) = head.trim().strip_prefix("ref: ") else {
            return false;
        };
        let packed = match std::fs::read_to_string(git.join("packed-refs")) {
            Ok(refs) => refs
                .lines()
                .any(|line| line.split_once(' ').is_some_and(|(_, name)| name == branch)),
            Err(error) => error.kind() != std::io::ErrorKind::NotFound,
        };
        let logged =
            std::fs::metadata(git.join("logs").join("HEAD")).is_ok_and(|log| log.len() > 0);
        !packed && !logged && !git.join(branch).exists() && !git.join("reftable").exists()
    }

    /// Every committed content file at `HEAD`, read with `ls-tree` and `cat-file --batch` (§4.1).
    pub fn committed_files(&self) -> Result<Vec<CommittedFile>, String> {
        match self.head() {
            Some(head) => self.committed_files_at(&head),
            None => Ok(Vec::new()),
        }
    }

    /// [`MemoryStore::committed_files`] of the commit `sha`.
    pub fn committed_files_at(&self, sha: &str) -> Result<Vec<CommittedFile>, String> {
        let listing = self.git_ok(&self.paths.repo, &["ls-tree", "-r", "-z", "-l", sha])?;
        let sizes: BTreeMap<String, u64> = crate::git_tree::parse_ls_tree_sized(&listing)
            .into_iter()
            .map(|entry| (entry.path, entry.bytes))
            .collect();
        let blobs: Vec<_> = crate::git_tree::parse_ls_tree_blobs(&listing)
            .into_iter()
            .filter(|blob| is_content_path(&blob.path))
            .collect();
        let wanted: Vec<&str> = blobs
            .iter()
            .filter(|blob| sizes.get(&blob.path).copied().unwrap_or(0) <= MAX_PROJECTED_FILE_BYTES)
            .map(|blob| blob.oid.as_str())
            .collect();
        let mut input = wanted.join("\n");
        input.push('\n');
        let contents = if wanted.is_empty() {
            BTreeMap::new()
        } else {
            let output = run_git(
                &self.paths.repo,
                &self.hooks_dir(),
                &["cat-file", "--batch"],
                Some(input.as_bytes()),
                GIT_TIMEOUT,
            )?;
            if !output.success {
                return Err(format!("git cat-file: {}", output.reason()));
            }
            crate::git_tree::parse_cat_file_batch(&output.stdout)
                .map_err(|error| error.to_string())?
        };
        Ok(blobs
            .into_iter()
            .map(|blob| {
                let bytes = sizes.get(&blob.path).copied().unwrap_or(0);
                let body = contents.get(&blob.oid);
                CommittedFile {
                    content: body.map(|body| String::from_utf8_lossy(body).into_owned()),
                    damaged: body.is_some_and(|body| std::str::from_utf8(body).is_err()),
                    path: blob.path,
                    bytes,
                }
            })
            .collect())
    }

    /// The committed bytes of one path, when it exists at `HEAD`.
    pub fn committed_text(&self, path: &str) -> Option<String> {
        self.head()?;
        self.git(&["show", &format!("HEAD:{path}")])
            .ok()
            .filter(|output| output.success)
            .map(|output| output.text())
    }

    /// `git status` of the repository (or a worktree of it).
    pub fn status_in(&self, dir: &Path, paths: &[String]) -> Result<Vec<StatusEntry>, String> {
        let mut args = vec!["status", "--porcelain=v1", "--untracked-files=all"];
        if !paths.is_empty() {
            args.push("--");
            args.extend(paths.iter().map(String::as_str));
        }
        let text = self.git_ok(dir, &args)?;
        crate::git_status::parse(&text).map_err(|error| error.to_string())
    }

    /// Every content file in the working tree, with its text.
    pub fn working_files(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        collect_markdown(&self.paths.repo, &self.paths.repo, &mut out);
        out.sort();
        out
    }

    /// Take the writer lock, waiting up to 5 s for a live holder (§3.3), and undo converted line
    /// endings: every writer then reads and commits the committed text, so its commit holds its
    /// own change only.
    pub fn writer_lock(&self, purpose: &str) -> Result<WriterGuard, String> {
        let guard = acquire_lock(
            &crate::locks::memory_writer_lock_path(&self.paths.locks),
            purpose,
            WRITER_LOCK_WAIT,
        )?;
        self.restore_line_endings();
        Ok(guard)
    }

    fn push_state_path(&self) -> PathBuf {
        self.paths.push_queue.join("state.json")
    }

    /// The last push failure (sync remote or memory-repository mirror), until a later push of the
    /// same target succeeds.
    pub fn push_failure(&self) -> Option<String> {
        std::fs::read_to_string(self.push_state_path())
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|state| state.get("reason")?.as_str().map(str::to_owned))
            .or_else(|| crate::mirror::failure(self))
    }

    /// Push the current branch in the background after an engine commit (§3.5), and the
    /// memory-repository mirror when one is configured. Returns the push threads, which a
    /// short-lived process (the memory MCP server) joins before it exits; a session ignores them.
    pub fn push_in_background(&self, config: &EngineConfig) -> Vec<std::thread::JoinHandle<()>> {
        let mut pushes = Vec::new();
        if crate::mirror::url(self).is_some() {
            let store = self.clone();
            pushes.push(std::thread::spawn(move || {
                if let Err(error) = crate::mirror::push(&store) {
                    warn(&format!("memory repository push: {error}"));
                }
            }));
        }
        if !config.flag("/sync/enabled", true) {
            return pushes;
        }
        let remote = config.text("/sync/remote").or_else(|| {
            self.git(&["remote", "get-url", "origin"])
                .ok()
                .filter(|output| output.success)
                .map(|_| "origin".to_owned())
        });
        let Some(remote) = remote else {
            return pushes;
        };
        let store = self.clone();
        pushes.push(std::thread::spawn(move || store.push_now(&remote)));
        pushes
    }

    fn push_now(&self, remote: &str) {
        let outcome = run_git(
            &self.paths.repo,
            &self.hooks_dir(),
            &["push", "-q", remote, "HEAD"],
            None,
            PUSH_TIMEOUT,
        );
        let failure = match outcome {
            Ok(output) if output.success => None,
            Ok(output) => Some(output.reason()),
            Err(error) => Some(error),
        };
        let path = self.push_state_path();
        match failure {
            None => {
                let _ignored = std::fs::remove_file(path);
            }
            Some(reason) => {
                let _ignored =
                    std::fs::write(path, serde_json::json!({ "reason": reason }).to_string());
            }
        }
    }

    /// Commits on the current branch the upstream does not have; 0 without an upstream.
    pub fn ahead_count(&self) -> usize {
        if let Ok(config) = std::fs::read_to_string(self.paths.repo.join(".git").join("config"))
            && !git_config_may_have_upstream(&config)
        {
            return 0;
        }
        self.git(&["rev-list", "--count", "@{upstream}..HEAD"])
            .ok()
            .filter(|output| output.success)
            .and_then(|output| output.text().trim().parse().ok())
            .unwrap_or(0)
    }

    /// Append one receipt line to `runtime/receipts.jsonl`.
    pub fn append_receipt(&self, receipt: &crate::receipts::Receipt) {
        let path = crate::receipts::receipts_path(&self.paths.runtime);
        let line = format!("{}\n", receipt.to_line());
        let written = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut file| file.write_all(line.as_bytes()));
        if let Err(error) = written {
            crate::engine::warn(&format!("memory receipt {}: {error}", path.display()));
        }
    }
}

fn collect_markdown(root: &Path, dir: &Path, out: &mut Vec<(String, String)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            if entry.file_name() != ".git" {
                collect_markdown(root, &path, out);
            }
            continue;
        }
        let Ok(relative) = path.strip_prefix(root) else {
            continue;
        };
        let relative = relative.to_string_lossy().replace('\\', "/");
        if !kind.is_file() || !is_content_path(&relative) {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(&path) {
            out.push((relative, text));
        }
    }
}

/// One user or assistant message of a session, text only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Turn {
    pub id: String,
    pub role: String,
    pub text: String,
}

fn message_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// The user and assistant text of session entries (full entry lines), in order.
pub fn conversation_turns(entries: &[Value]) -> Vec<Turn> {
    entries
        .iter()
        .filter(|entry| entry.get("type").and_then(Value::as_str) == Some("message"))
        .filter_map(|entry| {
            let message = entry.get("message")?;
            let role = message.get("role").and_then(Value::as_str)?;
            if role != "user" && role != "assistant" {
                return None;
            }
            let text = message_text(message.get("content").unwrap_or(&Value::Null));
            (!text.trim().is_empty()).then(|| Turn {
                id: entry
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                role: role.to_owned(),
                text,
            })
        })
        .collect()
}

/// The newest turns whose text fits `max_chars` together, oldest first.
pub fn newest_within(turns: &[Turn], max_chars: usize) -> Vec<Turn> {
    let mut kept = Vec::new();
    let mut used = 0usize;
    for turn in turns.iter().rev() {
        let size = turn.text.chars().count() + turn.role.len() + 4;
        if used + size > max_chars {
            break;
        }
        used += size;
        kept.push(turn.clone());
    }
    kept.reverse();
    kept
}

/// Render turns as a plain transcript.
pub fn render_turns(turns: &[Turn]) -> String {
    turns
        .iter()
        .map(|turn| format!("[{}]\n{}\n", turn.role, turn.text.trim_end()))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Read a session file (`*.jsonl`): its id and its entry lines.
pub fn read_session_file(path: &Path) -> Option<(String, Vec<Value>)> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut lines = text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok());
    let header = lines.next()?;
    let id = header.get("id").and_then(Value::as_str)?.to_owned();
    Some((id, lines.collect()))
}

/// The identity line `/memory status` and `mhc memory status` print first.
pub fn status_line(root: &Path, view: &Value, cwd: &Path) -> String {
    if lane_child(&maho_support::utf8_env().into_iter().collect()) {
        return "Memory engine: off in a memory lane child".to_owned();
    }
    if !git_available() {
        return "Memory engine: off (git is not available)".to_owned();
    }
    let identity = identity_for(view, cwd);
    let store = MemoryStore::new(root, &identity);
    if !store.paths.repo.join(".git").exists() {
        return format!(
            "Memory engine: {identity} at {} (not created yet)",
            store.paths.repo.display()
        );
    }
    let head = store.head().map_or_else(
        || "no commits".to_owned(),
        |sha| sha.chars().take(8).collect(),
    );
    let dirty = store
        .status_in(&store.paths.repo, &[])
        .map_or(0, |e| e.len());
    format!(
        "Memory engine: {identity} at {} (HEAD {head}, {dirty} uncommitted)",
        store.paths.repo.display()
    )
}

/// A diagnostic line for failures that have no user-facing surface.
pub fn warn(message: &str) {
    maho_ext_api::diagnostic(message);
}

/// The current instant as `2026-11-11T10:00:00.000Z`.
pub fn now_iso() -> String {
    jiff::Timestamp::now()
        .strftime("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// A live process that is still the one the record names.
struct HostLiveness;

impl Liveness for HostLiveness {
    fn is_alive(&self, record: &LockRecord) -> bool {
        use crate::stale_holder::{
            ProcessLiveness, SystemReflectionLockProbe, recorded_process_liveness,
        };
        recorded_process_liveness(
            record.pid,
            Some(&record.process_start),
            Some(&record.created_at),
            &SystemReflectionLockProbe,
        ) != ProcessLiveness::Dead
    }
}

struct ThisHost;

impl LocalHost for ThisHost {
    fn hostname(&self) -> String {
        crate::host_identity::hostname()
    }
}

/// Judge the lock file at `path` by the rules [`acquire_lock`] reclaims by, without taking it.
pub(crate) fn lock_state(path: &Path) -> std::io::Result<Option<LockState>> {
    inspect(path, &HostLiveness, &ThisHost, SystemTime::now())
}

/// A held file lock, released on drop.
pub type WriterGuard = HeldLock;

/// Take the first free of `count` machine-wide slot locks `<dir>/slot-<k>.lock` without waiting;
/// `None` when every slot has a live holder. Dead holders are reclaimed by [`try_acquire`].
pub fn take_slot(dir: &Path, count: u64, purpose: &str) -> Option<WriterGuard> {
    std::fs::create_dir_all(dir).ok()?;
    (0..count.max(1)).find_map(|slot| {
        acquire_lock(
            &dir.join(format!("slot-{slot}.lock")),
            purpose,
            Duration::ZERO,
        )
        .ok()
    })
}

impl MemoryStore {
    /// The memory root this store lives under (`<root>/agents/<id>`).
    pub fn memory_root(&self) -> PathBuf {
        self.paths
            .root
            .parent()
            .and_then(Path::parent)
            .map_or_else(|| self.paths.root.clone(), Path::to_path_buf)
    }
}

/// Run blocking file and git work on tokio's blocking pool, so an event handler or a wake future
/// does not hold up an async worker thread for the length of a git call.
pub async fn off_worker<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| format!("background task failed: {error}"))
}

/// Run blocking `work` from synchronous code that may sit on an async worker: on a multi-thread
/// runtime the worker hands its other tasks off while `work` runs; elsewhere (no runtime, or a
/// current-thread runtime that cannot do that) it runs inline.
pub fn blocking_in_place<T>(work: impl FnOnce() -> T) -> T {
    let multi_thread = tokio::runtime::Handle::try_current()
        .is_ok_and(|handle| handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread);
    if multi_thread {
        tokio::task::block_in_place(work)
    } else {
        work()
    }
}

/// Acquire `path` through [`try_acquire`], retrying a live holder for up to `wait`.
pub fn acquire_lock(path: &Path, purpose: &str, wait: Duration) -> Result<WriterGuard, String> {
    let deadline = Instant::now() + wait;
    let host = crate::host_identity::SystemLockHost;
    // The process identity in the record does not change between attempts; only its time does.
    let mut record = create_lock_record(&host, purpose, CreateLockRecordOptions::default())
        .map_err(|error| error.to_string())?;
    loop {
        match try_acquire(path, &record, &HostLiveness, &ThisHost, SystemTime::now()) {
            Ok(guard) => return Ok(guard),
            Err(AcquireError::Contention(contention)) => {
                if Instant::now() >= deadline {
                    return Err(format!("memory is busy: {contention}"));
                }
                // A cross-process file lock has no wake-up signal; a short bounded retry is the
                // only way to wait for another process to release it. On a multi-thread runtime
                // the wait hands the worker's other tasks off; mhc's runtimes are current-thread,
                // where it runs inline, so the per-turn and per-tool callers (the
                // `before_agent_start` hook and `memory_apply_patch`) call this from tokio's
                // blocking pool instead.
                blocking_in_place(|| std::thread::sleep(WRITER_LOCK_STEP));
                record.created_at = host.now();
            }
            Err(AcquireError::Io(error)) => return Err(format!("memory lock: {error}")),
        }
    }
}

/// What the working tree has at a path. Only a missing file is [`OnDisk::Absent`]: content that
/// is not text is somebody's file all the same.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum OnDisk {
    Absent,
    Text(String),
    /// Bytes that are not UTF-8.
    NotText,
}

impl OnDisk {
    /// `Err` when the file cannot be read, which says nothing about what it holds.
    pub(crate) fn read(path: &Path) -> Result<Self, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(Self::Text(text)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::Absent),
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => Ok(Self::NotText),
            Err(error) => Err(format!("{}: {error}", path.display())),
        }
    }

    /// Whether the path holds exactly `text` (`None`: no file).
    pub(crate) fn is(&self, text: Option<&str>) -> bool {
        match self {
            Self::Absent => text.is_none(),
            Self::Text(own) => text == Some(own),
            Self::NotText => false,
        }
    }
}

impl From<Option<&str>> for OnDisk {
    fn from(text: Option<&str>) -> Self {
        text.map_or(Self::Absent, |text| Self::Text(text.to_owned()))
    }
}

/// The text a write to `path` starts from: `None` only when there is no file, `Err` when there is
/// one that is not text or cannot be read, and so must not be written over.
pub(crate) fn text_if_there(path: &Path) -> Result<Option<String>, String> {
    match OnDisk::read(path)? {
        OnDisk::Absent => Ok(None),
        OnDisk::Text(text) => Ok(Some(text)),
        OnDisk::NotText => Err(format!("{}: not UTF-8 text", path.display())),
    }
}

/// The bytes of `path`, `None` only when there is no file.
pub(crate) fn read_if_there(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

/// Write through a temp file and rename, so a reader sees the old file or the new one.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let temp = path.with_extension(format!("tmp-{}", crate::random_ids::random_id()));
    std::fs::write(&temp, bytes)
        .and_then(|()| maho_support::rename_over(&temp, path))
        .map_err(|error| {
            let _ignored = std::fs::remove_file(&temp);
            format!("{}: {error}", path.display())
        })
}

/// Restore files to the bytes they had (or their absence).
pub fn restore_snapshot(repo: &Path, snapshot: &BTreeMap<String, Option<Vec<u8>>>) {
    for (path, bytes) in snapshot {
        let target = repo.join(path);
        let outcome = match bytes {
            Some(bytes) => target
                .parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| std::fs::write(&target, bytes)),
            None => match std::fs::remove_file(&target) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                other => other,
            },
        };
        if let Err(error) = outcome {
            warn(&format!("memory restore {}: {error}", target.display()));
        }
    }
}

/// Snapshot the current bytes of `paths`. A file that cannot be read is an error: taken as absent,
/// [`restore_snapshot`] would delete it.
pub fn snapshot_files(
    repo: &Path,
    paths: &BTreeSet<String>,
) -> Result<BTreeMap<String, Option<Vec<u8>>>, String> {
    paths
        .iter()
        .map(|path| Ok((path.clone(), read_if_there(&repo.join(path))?)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_be_read_has_no_snapshot_that_would_delete_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("dir");
        let paths = BTreeSet::from(["a.md".to_owned()]);
        assert_eq!(
            snapshot_files(dir.path(), &paths),
            Ok(BTreeMap::from([("a.md".to_owned(), None)]))
        );
        let file = dir.path().join("a.md");
        std::fs::write(&file, "mine\n").expect("write");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        // Permissions do not stop root.
        if std::fs::read(&file).is_err() {
            snapshot_files(dir.path(), &paths).expect_err("unreadable");
        }
    }

    #[test]
    fn identities_match_existing_stores() {
        let probe = FsLayoutProbe;
        assert_eq!(
            derive_identity(Path::new("/home/projects/mhc"), &probe),
            "mhc-e1e16759"
        );
        assert_eq!(
            derive_identity(Path::new("/home/indo/piratetalk"), &probe),
            "piratetalk-900010b4"
        );
        assert_eq!(derive_identity(Path::new("/tmp"), &probe), "tmp-e9671acd");
        assert_eq!(derive_identity(Path::new("/"), &probe), "agent-8a5edab2");
    }

    #[tokio::test]
    async fn blocking_work_runs_off_the_calling_worker() {
        let caller = std::thread::current().id();
        let worker = off_worker(|| std::thread::current().id())
            .await
            .expect("blocking pool");
        assert_ne!(worker, caller);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn blocking_in_place_runs_on_a_multi_thread_runtime() {
        assert_eq!(blocking_in_place(|| 7), 7);
    }

    #[test]
    fn blocking_in_place_runs_inline_without_a_runtime() {
        assert_eq!(blocking_in_place(|| 7), 7);
    }

    #[test]
    fn a_lock_is_reclaimed_when_its_pid_now_belongs_to_another_process() {
        let host = crate::host_identity::SystemLockHost;
        let mut left =
            create_lock_record(&host, "test", CreateLockRecordOptions::default()).expect("record");
        let own = left.process_start.clone();
        let (scheme, _) = own.split_once(':').expect("scheme");
        for (start, created_at, reclaimed) in [
            (format!("{scheme}:earlier"), now_iso(), true),
            (own.clone(), now_iso(), false),
            ("another-scheme:earlier".to_owned(), now_iso(), false),
            // Written by a version that could not tell the start on this system.
            (
                "unavailable".to_owned(),
                "2020-01-01T00:00:00.000Z".to_owned(),
                true,
            ),
            ("unavailable".to_owned(), now_iso(), false),
        ] {
            let dir = tempfile::tempdir().expect("dir");
            let path = dir.path().join("memory-write.lock");
            left.process_start = start;
            left.created_at = created_at;
            assert!(crate::lock_acquire::publish(&path, &left, &left.nonce).expect("publish"));
            assert_eq!(
                acquire_lock(&path, "test", Duration::ZERO).is_ok(),
                reclaimed,
                "{} {}",
                left.process_start,
                left.created_at
            );
        }
    }

    #[test]
    fn a_configured_agent_name_is_made_safe() {
        // The path may exist on the machine that runs this, as a checkout with an origin.
        struct NoCheckout;
        impl GitLayoutProbe for NoCheckout {
            fn entry_kind(&self, _: &Path) -> Option<GitEntryKind> {
                None
            }
            fn read_text(&self, _: &Path) -> Option<String> {
                None
            }
            fn real_path(&self, _: &Path) -> Option<PathBuf> {
                None
            }
        }
        let view = serde_json::json!({"memory": {"agent": "My Agent"}});
        assert_eq!(
            identity_with(&view, Path::new("/home/projects/mhc"), &NoCheckout),
            "my-agent"
        );
        let auto = serde_json::json!({"memory": {"agent": "auto"}});
        assert_eq!(
            identity_with(&auto, Path::new("/home/projects/mhc"), &NoCheckout),
            "mhc-e1e16759"
        );
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("git");
        assert!(status.success(), "git {args:?}");
    }

    #[test]
    fn auto_identity_path_keeps_a_linked_worktree_apart_and_git_joins_it_to_main() {
        let dir = tempfile::tempdir().expect("dir");
        // Resolve platform temp-dir aliases (macOS `/var -> /private/var`, Windows 8.3 short
        // names) without keeping a Windows `\\?\` verbatim prefix, matching the real path `git
        // worktree add` records in `.git`.
        let canon = dir.path().canonicalize().expect("dir");
        let base = canon
            .to_str()
            .and_then(|text| text.strip_prefix(r"\\?\"))
            .map_or(canon.clone(), PathBuf::from);
        let main = base.join("main");
        std::fs::create_dir_all(&main).expect("main");
        git(&main, &["init", "-q"]);
        git(
            &main,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        );
        let feat = base.join("feat");
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feat",
                &feat.to_string_lossy(),
            ],
        );
        let path_view = serde_json::json!({"memory": {"auto_identity": "path"}});
        let git_view = serde_json::json!({"memory": {"auto_identity": "git"}});
        let unset = serde_json::json!({"memory": {}});
        let on_feat_path = identity_for(&path_view, &feat);
        let on_feat_git = identity_for(&git_view, &feat);
        assert_eq!(on_feat_path, derive_path_identity(&feat));
        assert!(on_feat_path.starts_with("feat-"), "{on_feat_path}");
        assert_eq!(on_feat_git, identity_for(&git_view, &main));
        assert_ne!(on_feat_path, on_feat_git);
        // An unset key keeps the identity existing stores were created under: the main checkout
        // path with the trailing separator `Path::join("")` leaves.
        let legacy_hash: String = sha256_hex(&main.join("").to_string_lossy())
            .chars()
            .take(8)
            .collect();
        let main_name = main
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let on_feat_unset = identity_for(&unset, &feat);
        assert_eq!(
            on_feat_unset,
            format!("{}-{legacy_hash}", safe_form(&main_name))
        );
        assert_ne!(on_feat_unset, on_feat_git);
        assert_eq!(identity_for(&unset, &main), identity_for(&git_view, &main));
    }

    /// Ferryx derives the same identity for other harnesses and pins the same pair
    /// (`agent_memory_project.rs`). A change here splits their memory from mhc's.
    #[test]
    fn a_remote_identity_is_the_one_other_programs_expect() {
        let dir = tempfile::tempdir().expect("dir");
        git(dir.path(), &["init", "-q"]);
        let origin = "git@github.com:Indosaram/ferryx.git";
        git(dir.path(), &["remote", "add", "origin", origin]);
        assert_eq!(
            derive_remote_identity(dir.path(), &FsLayoutProbe).as_deref(),
            Some("ferryx-787dc34f")
        );
    }

    #[test]
    fn remote_identity_joins_every_checkout_of_one_origin() {
        let dir = tempfile::tempdir().expect("dir");
        let first = dir.path().join("one").join("app");
        let second = dir.path().join("two").join("renamed-clone");
        let plain = dir.path().join("plain");
        for (checkout, origin) in [
            (&first, Some("git@GitHub.com:Me/App.git")),
            (&second, Some("https://me:ghp_token@github.com/me/app/")),
            (&plain, None),
        ] {
            std::fs::create_dir_all(checkout.join("src")).expect("checkout");
            git(checkout, &["init", "-q"]);
            if let Some(origin) = origin {
                git(checkout, &["remote", "add", "origin", origin]);
            }
        }
        git(
            &first,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        );
        let worktree = dir.path().join("wt-feature");
        git(
            &first,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature",
                &worktree.to_string_lossy(),
            ],
        );
        // An untracked file in the worktree does not change its identity.
        std::fs::write(worktree.join("scratch.txt"), "wip").expect("dirty");

        let hash: String = sha256_hex("github.com/me/app").chars().take(8).collect();
        let expected = format!("app-{hash}");
        let unset = serde_json::json!({"memory": {}});
        let remote = serde_json::json!({"memory": {"auto_identity": "remote"}});
        for view in [&unset, &remote] {
            for cwd in [&first, &first.join("src"), &second, &worktree] {
                assert_eq!(identity_for(view, cwd), expected, "{}", cwd.display());
            }
        }
        assert_eq!(
            remote_identity_with(&unset, &worktree, &FsLayoutProbe).as_deref(),
            Some(expected.as_str())
        );

        // A repository without an origin keeps its path identity.
        assert_eq!(
            identity_for(&unset, &plain),
            derive_identity(&plain, &FsLayoutProbe)
        );
        assert_eq!(identity_for(&unset, &plain), derive_path_identity(&plain));
        assert_eq!(remote_identity_with(&unset, &plain, &FsLayoutProbe), None);

        // Explicit modes and an explicit agent name are unchanged.
        let path_view = serde_json::json!({"memory": {"auto_identity": "path"}});
        assert_eq!(
            identity_for(&path_view, &first),
            derive_path_identity(&first)
        );
        assert_ne!(
            identity_for(&path_view, &first),
            identity_for(&path_view, &second)
        );
        assert_eq!(
            remote_identity_with(&path_view, &first, &FsLayoutProbe),
            None
        );
        let agent = serde_json::json!({"memory": {"agent": "My Agent"}});
        assert_eq!(identity_for(&agent, &first), "my-agent");
        assert_eq!(remote_identity_with(&agent, &first, &FsLayoutProbe), None);

        // The mnemopi project bank comes from the same key.
        let bank = crate::banks::project_bank(&first);
        assert_eq!(bank, expected);
        assert_eq!(crate::banks::project_bank(&second), bank);
        assert_eq!(crate::banks::project_bank(&worktree), bank);
        assert_eq!(
            crate::banks::project_bank(&plain),
            crate::banks::path_bank(&plain)
        );

        // The path-keyed identities adoption reads never include the remote one.
        let sources = path_keyed_identities(&worktree, &FsLayoutProbe);
        assert!(sources.contains(&derive_path_identity(&worktree)));
        assert!(sources.contains(&derive_identity(&worktree, &FsLayoutProbe)));
        assert!(!sources.contains(&expected));
    }

    #[test]
    fn the_schema_default_of_auto_identity_is_dropped_unless_a_layer_sets_it() {
        let view = serde_json::json!({"memory": {"auto_identity": "path", "enabled": true}});
        let silent = serde_json::json!({"memory": {"enabled": true}});
        let stripped = engine_view(&view, [&silent]);
        assert_eq!(stripped.pointer("/memory/auto_identity"), None);
        assert_eq!(
            stripped.pointer("/memory/enabled"),
            Some(&Value::Bool(true))
        );
        let explicit = serde_json::json!({"memory": {"auto_identity": "path"}});
        let kept = engine_view(&view, [&silent, &explicit]);
        assert_eq!(
            kept.pointer("/memory/auto_identity")
                .and_then(Value::as_str),
            Some("path")
        );
    }

    #[test]
    fn safe_form_collapses_trims_and_falls_back() {
        assert_eq!(safe_form("  Hello, World!! "), "hello-world");
        assert_eq!(safe_form("..."), "agent");
        assert_eq!(safe_form(""), "agent");
        assert_eq!(safe_form(&"a".repeat(60)).len(), SAFE_ID_MAX);
        assert_eq!(safe_form("x.y_z-1"), "x.y_z-1");
    }

    #[test]
    fn per_identity_overrides_merge_key_by_key() {
        let view = serde_json::json!({"memory": {
            "facts": {"enabled": true, "debounce_settles": 4},
            "agents": {"me": {"facts": {"debounce_settles": 2}}}
        }});
        let config = EngineConfig::for_identity(&view, "me");
        assert!(config.flag("/facts/enabled", false));
        assert_eq!(config.number("/facts/debounce_settles", 0), 2);
        let other = EngineConfig::for_identity(&view, "other");
        assert_eq!(other.number("/facts/debounce_settles", 0), 4);
    }

    #[test]
    fn content_paths_are_the_union_of_homes() {
        for path in [
            "system/persona.md",
            "notes/x.md",
            "project/a/b.md",
            "people/p/card.md",
            "reference/self/observations.md",
            "skills/s/SKILL.md",
        ] {
            assert!(is_content_path(path), "{path}");
        }
        for path in [
            "README.md",
            "notes/x.txt",
            "skills/SKILL.md",
            "skills/a/b/SKILL.md",
        ] {
            assert!(!is_content_path(path), "{path}");
        }
    }

    #[test]
    fn an_atomic_write_that_fails_leaves_no_temp_file() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("state.json");
        write_atomic(&path, b"one").expect("written");
        write_atomic(&path, b"two").expect("replaced");
        assert_eq!(std::fs::read(&path).expect("content"), b"two");
        let folder = dir.path().join("folder");
        std::fs::create_dir(&folder).expect("folder");
        write_atomic(&folder, b"x").expect_err("a folder is in the way");
        assert_eq!(std::fs::read_dir(dir.path()).expect("dir").count(), 2);
    }

    #[test]
    fn a_legacy_binding_for_an_existing_identity_is_used() {
        let dir = tempfile::tempdir().expect("dir");
        std::fs::create_dir_all(dir.path().join("agents/old-1234abcd/repo")).expect("repo");
        let entries = [
            serde_json::json!({"type": "message", "id": "a"}),
            serde_json::json!({"type": "custom", "customType": LEGACY_BINDING_ENTRY_TYPE,
                "data": {"identity": "old-1234abcd"}}),
        ];
        assert_eq!(
            bound_identity(entries.iter(), dir.path()).as_deref(),
            Some("old-1234abcd")
        );
        let missing = [
            serde_json::json!({"type": "custom", "customType": BINDING_ENTRY_TYPE,
            "data": {"identity": "gone-00000000"}}),
        ];
        assert_eq!(bound_identity(missing.iter(), dir.path()), None);
    }

    #[test]
    fn opening_seeds_once_with_one_commit() {
        let dir = tempfile::tempdir().expect("dir");
        let store = MemoryStore::new(dir.path(), "proj-12345678");
        assert!(store.open().expect("open"));
        assert!(store.paths.repo.join("system/persona.md").is_file());
        let count = store
            .git_ok(&store.paths.repo, &["rev-list", "--count", "HEAD"])
            .expect("count");
        assert_eq!(count.trim(), "1");
        let subject = store
            .git_ok(&store.paths.repo, &["log", "-1", "--format=%s"])
            .expect("log");
        assert_eq!(subject.trim(), SEED_COMMIT_SUBJECT);
        let committed = store
            .git_ok(&store.paths.repo, &["ls-tree", "-r", "--name-only", "HEAD"])
            .expect("tree");
        assert_eq!(committed.lines().count(), 6);
        assert!(!store.open().expect("reopen"));
        let again = store
            .git_ok(&store.paths.repo, &["rev-list", "--count", "HEAD"])
            .expect("count");
        assert_eq!(again.trim(), "1");
    }

    /// This test program running only `test`, which takes its child role from the variables the
    /// caller sets on the command.
    fn rerun(test: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().expect("test program"));
        command.args(["--exact", test, "--nocapture"]);
        command
    }

    /// Seeds a store and commits a note in a child process that inherits `variables` pointing at a
    /// decoy repository's `.git`; only the store may change.
    fn commits_only_to_the_store(test: &str, variables: &[(&str, &str)]) {
        const STORE_ROOT: &str = "MHC_TEST_MEMORY_STORE_ROOT";
        const NOTE: &str = "notes/a.md";
        if let Some(root) = std::env::var_os(STORE_ROOT) {
            let store = MemoryStore::new(Path::new(&root), "proj-12345678");
            store.open().expect("open");
            let note = store.paths.repo.join(NOTE);
            std::fs::create_dir_all(note.parent().expect("parent")).expect("notes");
            std::fs::write(&note, "---\ndescription: a\n---\nbody\n").expect("note");
            let _writer = store.writer_lock("test").expect("writer lock");
            let sha = store
                .commit_paths(&[NOTE.to_owned()], "add a note")
                .expect("commit");
            assert!(sha.is_some());
            return;
        }

        let dir = tempfile::tempdir().expect("dir");
        let decoy = dir.path().join("decoy");
        std::fs::create_dir_all(&decoy).expect("decoy");
        std::fs::write(decoy.join("user.txt"), "user\n").expect("user file");
        git(&decoy, &["init", "-q"]);
        git(&decoy, &["add", "user.txt"]);
        git(
            &decoy,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "-m",
                "user work",
            ],
        );
        let git_dir = decoy.join(".git");
        let state = || {
            let commits = run_git(
                &decoy,
                dir.path(),
                &["rev-list", "--all"],
                None,
                GIT_TIMEOUT,
            )
            .expect("rev-list");
            (
                commits.text(),
                std::fs::read(git_dir.join("index")).expect("index"),
                std::fs::read(git_dir.join("config")).expect("config"),
            )
        };
        let before = state();

        let root = dir.path().join("memory");
        let mut child = rerun(test);
        child.env(STORE_ROOT, &root).stdin(Stdio::null());
        for (name, file) in variables {
            child.env(name, git_dir.join(file));
        }
        let output = child.output().expect("child");
        assert!(output.status.success(), "{output:?}");

        assert_eq!(state(), before);
        let store = MemoryStore::new(&root, "proj-12345678");
        let log = store
            .git_ok(&store.paths.repo, &["log", "--format=%an: %s"])
            .expect("log");
        assert_eq!(
            log.lines().collect::<Vec<_>>(),
            [
                "mhc memory: add a note".to_owned(),
                format!("mhc memory: {SEED_COMMIT_SUBJECT}"),
            ]
        );
    }

    #[test]
    fn an_inherited_git_repository_gets_no_memory_commit() {
        commits_only_to_the_store(
            "engine::tests::an_inherited_git_repository_gets_no_memory_commit",
            &[
                ("GIT_DIR", ""),
                ("GIT_INDEX_FILE", "index"),
                ("GIT_CONFIG", "config"),
                ("GIT_AUTHOR_NAME", "someone"),
            ],
        );
    }

    /// `git commit -a` exports only its index to the pre-commit hook.
    #[test]
    fn an_inherited_index_alone_gets_no_memory_files() {
        commits_only_to_the_store(
            "engine::tests::an_inherited_index_alone_gets_no_memory_files",
            &[("GIT_INDEX_FILE", "index")],
        );
    }

    /// A stand-in git exits while a helper it started holds all three pipes until the test lets go.
    #[test]
    fn a_helper_that_keeps_the_pipes_does_not_hold_the_call() {
        use std::net::{TcpListener, TcpStream};
        const TEST: &str = "engine::tests::a_helper_that_keeps_the_pipes_does_not_hold_the_call";
        const ROLE: &str = "MHC_TEST_PIPE_ROLE";
        const RELEASE: &str = "MHC_TEST_PIPE_RELEASE";
        const READY: &str = "MHC_TEST_PIPE_READY";
        const LOCALHOST: (&str, u16) = ("127.0.0.1", 0);
        let payload = "x".repeat(200_000) + "end";
        let address = |name: &str| std::env::var(name).expect("address");
        match std::env::var(ROLE).as_deref() {
            Ok("git") => {
                let mut stdout = std::io::stdout();
                stdout.write_all(payload.as_bytes()).expect("payload");
                stdout.flush().expect("flush");
                let ready = TcpListener::bind(LOCALHOST).expect("ready");
                let helper = rerun(TEST)
                    .env(ROLE, "helper")
                    .env(READY, ready.local_addr().expect("address").to_string())
                    .spawn()
                    .expect("helper");
                ready.accept().expect("helper is up");
                drop(helper);
                std::process::exit(0);
            }
            Ok("helper") => {
                let mut release = TcpStream::connect(address(RELEASE)).expect("release");
                drop(TcpStream::connect(address(READY)).expect("ready"));
                // Returns when the test closes its end.
                let _closed = release.read(&mut [0]);
                return;
            }
            _ => {}
        }

        let release = TcpListener::bind(LOCALHOST).expect("release");
        let mut fake = rerun(TEST);
        fake.env(ROLE, "git")
            .env(RELEASE, release.local_addr().expect("address").to_string());
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            // More input than a pipe holds, and nobody reads it.
            let input = vec![b'i'; 1 << 20];
            let _ignored = sender.send(run_to_exit(fake, "fake", Some(&input), GIT_TIMEOUT));
        });
        let output = receiver
            .recv_timeout(Duration::from_secs(20))
            .expect("the call returns while the helper lives")
            .expect("fake git");
        assert!(output.success, "{}", output.stderr);
        assert!(output.text().contains(&payload), "the output is complete");
        // The helper connected before the fake exited and lives until this connection closes.
        release.accept().expect("helper");
    }

    #[test]
    fn a_local_identity_removed_after_open_is_restored_by_the_next_open() {
        let dir = tempfile::tempdir().expect("dir");
        let store = MemoryStore::new(dir.path(), "proj-12345678");
        store.open().expect("open");
        git(
            &store.paths.repo,
            &["config", "--local", "--unset", "user.name"],
        );
        assert!(!store.open().expect("reopen"));
        let name = store
            .git_ok(
                &store.paths.repo,
                &["config", "--local", "--get", "user.name"],
            )
            .expect("user.name");
        assert_eq!(name.trim(), "mhc memory");
    }

    const HUMAN: &str = "system/human.md";

    /// A store whose files on disk, [`HUMAN`] and `note`, got CRLF from another git, and the
    /// committed text of [`HUMAN`].
    fn converted_store(dir: &Path, note: &str) -> (MemoryStore, String) {
        let store = MemoryStore::new(dir, "proj-12345678");
        store.open().expect("open");
        std::fs::create_dir_all(store.paths.repo.join("notes")).expect("notes");
        std::fs::write(
            store.paths.repo.join(note),
            "---\ndescription: a\n---\nbody\n",
        )
        .expect("note");
        store.commit_paths(&[note.to_owned()], "a").expect("commit");
        for path in [note, HUMAN] {
            let committed = store.committed_text(path).expect("committed");
            std::fs::write(store.paths.repo.join(path), committed.replace('\n', "\r\n"))
                .expect("write");
        }
        let committed = store.committed_text(HUMAN).expect("committed");
        (store, committed)
    }

    fn on_disk(store: &MemoryStore, path: &str) -> String {
        std::fs::read_to_string(store.paths.repo.join(path)).expect("read")
    }

    #[test]
    fn an_edit_saved_while_line_endings_are_restored_stays() {
        let dir = tempfile::tempdir().expect("dir");
        let (store, committed) = converted_store(dir.path(), "notes/a.md");
        let changes = store.line_ending_changes().expect("changes");
        assert_eq!(changes.len(), 2);
        std::fs::write(store.paths.repo.join("notes/a.md"), "edited\r\n").expect("edit");

        changes.iter().for_each(LineEndingChange::undo);

        assert_eq!(on_disk(&store, "notes/a.md"), "edited\r\n");
        assert_eq!(on_disk(&store, HUMAN), committed);
    }

    #[cfg(unix)]
    #[test]
    fn a_file_whose_line_endings_cannot_be_restored_holds_nothing_back() {
        let dir = tempfile::tempdir().expect("dir");
        // The longest name a file can have leaves no room for the longer one of the temporary file
        // next to it, whoever runs this. Permissions would not stop root.
        let note = format!("notes/{}.md", "a".repeat(255 - ".md".len()));
        let (store, committed) = converted_store(dir.path(), &note);

        let locked = store.writer_lock("test");

        assert!(locked.is_ok());
        assert!(on_disk(&store, &note).contains("\r\n"));
        assert_eq!(on_disk(&store, HUMAN), committed);
    }

    #[test]
    fn a_store_whose_config_is_locked_opens_and_is_pinned_later() {
        let dir = tempfile::tempdir().expect("dir");
        let store = MemoryStore::new(dir.path(), "proj-12345678");
        store.open().expect("open");
        git(
            &store.paths.repo,
            &["config", "--local", "core.autocrlf", "true"],
        );
        let lock = store.paths.repo.join(".git/config.lock");
        std::fs::write(&lock, "").expect("lock");
        assert_eq!(store.open(), Ok(false));

        std::fs::remove_file(&lock).expect("unlock");
        store.open().expect("reopen");

        let set = store
            .git_ok(
                &store.paths.repo,
                &["config", "--local", "--get", "core.autocrlf"],
            )
            .expect("core.autocrlf");
        assert_eq!(set.trim(), "false");
    }

    /// Leave the repository as a `git prune` does that removes each object directory right after git
    /// looked for it: every one is a dangling link until `heal.sh` runs for the second time.
    #[cfg(unix)]
    fn lose_object_directories(store: &MemoryStore) {
        let git_dir = store.paths.repo.join(".git");
        git(&store.paths.repo, &["gc", "-q"]);
        for name in 0..=0xff_u8 {
            std::os::unix::fs::symlink("missing", git_dir.join(format!("objects/{name:02x}")))
                .expect("dangling object directory");
        }
        std::fs::write(
            git_dir.join("heal.sh"),
            "if [ -e .git/failed-once ]; then find .git/objects -type l -exec rm {} +; fi\n\
             : > .git/failed-once\n",
        )
        .expect("script");
    }

    #[cfg(unix)]
    fn write_note(store: &MemoryStore, body: &str) {
        let note = store.paths.repo.join("notes/a.md");
        std::fs::create_dir_all(note.parent().expect("parent")).expect("notes");
        std::fs::write(note, format!("---\ndescription: a\n---\n{body}\n")).expect("note");
    }

    #[cfg(unix)]
    #[test]
    fn a_commit_survives_a_prune_that_removes_its_object_directory() {
        let dir = tempfile::tempdir().expect("dir");
        let store = MemoryStore::new(dir.path(), "proj-12345678");
        store.open().expect("open");
        let repo = &store.paths.repo;
        lose_object_directories(&store);
        std::fs::write(repo.join(".git/info/attributes"), "*.md filter=heal\n").expect("filter");
        git(
            repo,
            &["config", "filter.heal.clean", "sh .git/heal.sh && cat"],
        );
        write_note(&store, "kept");

        let sha = store
            .commit_paths(&["notes/a.md".to_owned()], "add a note")
            .expect("commit");

        assert_eq!(sha, store.head());
        assert!(
            store
                .committed_text("notes/a.md")
                .is_some_and(|text| text.ends_with("kept\n"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_merge_survives_a_prune_that_removes_its_object_directory() {
        let dir = tempfile::tempdir().expect("dir");
        let store = MemoryStore::new(dir.path(), "proj-12345678");
        store.open().expect("open");
        let repo = &store.paths.repo;
        let commit = |body: &str| {
            write_note(&store, body);
            store
                .commit_paths(&["notes/a.md".to_owned()], body)
                .expect("commit");
        };
        commit("base");
        git(repo, &["checkout", "-q", "-b", "run"]);
        commit("theirs");
        git(repo, &["checkout", "-q", "-"]);
        commit("ours");
        lose_object_directories(&store);
        std::fs::write(repo.join(".git/info/attributes"), "*.md merge=heal\n").expect("driver");
        git(
            repo,
            &[
                "config",
                "merge.heal.driver",
                "sh .git/heal.sh && cat %B >> %A",
            ],
        );

        let merged = store
            .merge_in(repo, &["merge", "--no-ff", "--no-edit", "run"])
            .expect("merge");

        assert!(merged.success, "{}", merged.stderr);
        let text = store.committed_text("notes/a.md").expect("note");
        assert!(text.contains("ours") && text.contains("theirs"), "{text}");
    }

    #[test]
    fn a_commit_never_collects_garbage_and_collect_garbage_does() {
        let dir = tempfile::tempdir().expect("dir");
        let store = MemoryStore::new(dir.path(), "proj-12345678");
        store.open().expect("open");
        let repo = &store.paths.repo;
        // A git that collects at every commit, and before the commit returns.
        for (key, value) in [
            ("gc.auto", "1"),
            ("gc.autoDetach", "false"),
            ("maintenance.auto", "true"),
            ("maintenance.autoDetach", "false"),
        ] {
            git(repo, &["config", key, value]);
        }
        std::fs::create_dir_all(repo.join("notes")).expect("notes");
        let notes: Vec<String> = (0..2_500).map(|n| format!("notes/{n}.md")).collect();
        for note in &notes {
            std::fs::write(repo.join(note), format!("{note}\n")).expect("note");
        }
        let packed = || {
            let counts = store.git_ok(repo, &["count-objects", "-v"]).expect("count");
            !counts.lines().any(|line| line == "packs: 0")
        };

        // In parts: git writes this many objects slower than its time limit on a slow Windows disk.
        for part in notes.chunks(500) {
            store.commit_paths(part, "many notes").expect("commit");
            assert!(!packed(), "the commit collected garbage");
        }

        store.collect_garbage();
        assert!(packed(), "nothing was packed");
        assert_eq!(
            store.committed_text("notes/7.md").as_deref(),
            Some("notes/7.md\n")
        );
    }

    #[test]
    fn a_commit_never_sweeps_in_unrelated_edits() {
        let dir = tempfile::tempdir().expect("dir");
        let store = MemoryStore::new(dir.path(), "proj-12345678");
        store.open().expect("open");
        std::fs::write(store.paths.repo.join("system/human.md"), "hand edit\n").expect("edit");
        std::fs::create_dir_all(store.paths.repo.join("notes")).expect("notes");
        std::fs::write(
            store.paths.repo.join("notes/a.md"),
            "---\ndescription: a\n---\nbody\n",
        )
        .expect("note");
        let sha = store
            .commit_paths(&["notes/a.md".to_owned()], "memory: update notes/a.md")
            .expect("commit");
        assert!(sha.is_some());
        let dirty = store.status_in(&store.paths.repo, &[]).expect("status");
        assert_eq!(
            dirty.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(),
            vec!["system/human.md"]
        );
        assert_eq!(
            store
                .commit_paths(&["notes/a.md".to_owned()], "nothing")
                .expect("noop"),
            None
        );
    }

    #[test]
    fn git_config_fast_paths_handle_normal_and_fallback_cases() {
        let prepared = b"[core]\n\trepositoryformatversion = 0\n\tbare = false\n\tautocrlf = false\n\teol = lf\n[user]\n\tname = mhc memory\n\temail = id@mhc.local\n[commit]\n\tgpgsign = false\n";
        assert!(git_config_is_prepared(prepared));
        assert!(!git_config_may_have_upstream(
            std::str::from_utf8(prepared).expect("utf8")
        ));

        let with_include = b"[include]\n\tpath = extra\n[core]\n\tautocrlf = false\n\teol = lf\n[user]\n\tname = a\n\temail = b\n[commit]\n\tgpgsign = false\n";
        assert!(!git_config_is_prepared(with_include));
        assert!(git_config_may_have_upstream(
            std::str::from_utf8(with_include).expect("utf8")
        ));

        let with_branch = "[branch \"main\"]\n\tremote = origin\n";
        assert!(git_config_may_have_upstream(with_branch));

        let wrong_autocrlf = b"[core]\n\tautocrlf = true\n\teol = lf\n[user]\n\tname = a\n\temail = b\n[commit]\n\tgpgsign = false\n";
        assert!(!git_config_is_prepared(wrong_autocrlf));
    }
}
