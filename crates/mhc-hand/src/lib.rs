//! Loop-less filesystem and shell executor (`mhc-hand`) speaking `machine_op_v1` JSONL.
//!
//! Designed for cloud lane workers where `mhc-fx-wasm` runs the stateless/durable agent brain on
//! an edge/WASM worker and delegates the effects `fs.read`, `fs.write`, `fs.edit` and `bash.exec`
//! to a machine it can reach.
//!
//! # Not a sandbox
//!
//! `mhc-hand` only confines the `fs.*` paths to the workspace root and starts `bash.exec` with a
//! working directory inside it. The shell command itself is not confined: it can read and write
//! anything the hand's OS user can, use the network and start any program. Run the hand inside an
//! OS-level sandbox or container (a VM, namespaces with seccomp, an unprivileged user on a
//! locked-down filesystem) that provides the isolation, and treat anyone who can send it
//! `machine_op` records as able to run code as that user.
//!
//! Commands start from an empty environment: only the hand's own `PATH`, `HOME`, `USER`, `LANG`,
//! `LC_*`, `TERM`, `TMPDIR` and `SHELL`, the variables named in
//! [`HandConfig::env_passthrough`] (`--allow-env`) and the request's `env_overlay` reach them, and
//! secret-looking names are scrubbed unless they were named explicitly.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use maho_rpc_proto::machine_op::wire::{
    MACHINE_OP_CAPABILITY, MachineOpCommand, MachineOpRequest, OpOutcome, machine_op_answer,
    machine_op_conflict, machine_op_malformed, parse_machine_op, parse_owned_op_lookup,
};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

#[cfg(unix)]
mod bash;

/// Maximum captured stdout/stderr bytes per stream for one `bash.exec` invocation (512 KiB).
pub const MAX_OUTPUT_BYTES: usize = 512 * 1024;
/// Default operation timeout when `deadline_ms` is omitted (30s).
pub const DEFAULT_OP_TIMEOUT: Duration = Duration::from_secs(30);
/// Largest file `fs.read` returns and `fs.edit` modifies (4 MiB); a bigger one is refused instead of
/// read into memory.
const MAX_READ_BYTES: u64 = 4 * 1024 * 1024;
/// How many settled ops a hand remembers for retries and `machine_op_result` lookups; past it the
/// oldest outcome is forgotten, and its op id would run again if a request repeated it.
const MAX_SETTLED_OPS: usize = 256;

#[derive(Debug, thiserror::Error)]
pub enum HandError {
    #[error("workspace root cannot be canonicalized: {0}")]
    InvalidRoot(#[from] std::io::Error),
}

#[derive(Clone)]
struct TrackedOp {
    sender: String,
    cancel_tx: watch::Sender<bool>,
    /// `None` while the op runs, then its outcome. Requests that repeat the op id wait on it.
    outcome: watch::Sender<Option<OpOutcome>>,
}

/// Every op the hand has accepted and not yet forgotten, by op id.
#[derive(Default)]
struct OpTable {
    entries: HashMap<String, TrackedOp>,
    /// Op ids in the order they settled, oldest first. Running ops are not listed, so they are
    /// never forgotten.
    settled: VecDeque<String>,
}

/// What a `machine_op` request found when it claimed its op id.
enum OpClaim {
    /// A new op: this request runs it, and is cancelled through the receiver.
    Run(watch::Receiver<bool>),
    /// The op is running or already settled: this request returns its outcome.
    Attach(watch::Receiver<Option<OpOutcome>>),
    /// The op id belongs to another sender.
    Conflict,
}

/// Settles a claimed op as abandoned if its request is dropped before it finishes, so requests
/// attached to it are released instead of waiting for an outcome nobody will produce.
struct OpRun<'a> {
    hand: &'a HandExecutor,
    op_id: &'a str,
    settled: bool,
}

impl OpRun<'_> {
    fn settle(mut self, outcome: OpOutcome) -> OpOutcome {
        self.settled = true;
        self.hand.finish_op(self.op_id, outcome.clone());
        outcome
    }
}

impl Drop for OpRun<'_> {
    fn drop(&mut self) {
        if !self.settled {
            self.hand.finish_op(self.op_id, abandoned());
        }
    }
}

fn abandoned() -> OpOutcome {
    OpOutcome::cancelled("abandoned", "operation was dropped before it finished")
}

/// Waits for the op behind `settled` to settle and returns its outcome.
async fn settled_outcome(settled: &mut watch::Receiver<Option<OpOutcome>>) -> OpOutcome {
    settled
        .wait_for(Option::is_some)
        .await
        .ok()
        .and_then(|state| state.clone())
        .unwrap_or_else(abandoned)
}

#[derive(Clone, Debug)]
pub struct HandConfig {
    pub workspace_root: PathBuf,
    pub default_timeout: Duration,
    /// Names of the hand's own environment variables that commands inherit on top of the built-in
    /// allowlist, and that are kept even when they look like secrets (`--allow-env`).
    pub env_passthrough: Vec<String>,
}

impl HandConfig {
    pub fn new(workspace_root: impl Into<PathBuf>) -> Self {
        Self {
            workspace_root: workspace_root.into(),
            default_timeout: DEFAULT_OP_TIMEOUT,
            env_passthrough: Vec::new(),
        }
    }
}

pub struct HandExecutor {
    canonical_root: PathBuf,
    default_timeout: Duration,
    #[cfg_attr(not(unix), allow(dead_code))]
    env_passthrough: Vec<String>,
    ops: Mutex<OpTable>,
}

impl HandExecutor {
    pub fn new(config: HandConfig) -> Result<Self, HandError> {
        std::fs::create_dir_all(&config.workspace_root)?;
        let canonical_root = std::fs::canonicalize(&config.workspace_root)?;
        Ok(Self {
            canonical_root,
            default_timeout: config.default_timeout,
            env_passthrough: config.env_passthrough,
            ops: Mutex::new(OpTable::default()),
        })
    }

    pub fn canonical_root(&self) -> &Path {
        &self.canonical_root
    }

    /// Processes a single `machine_op_v1` JSONL command object and returns its JSON response.
    pub async fn handle_record(&self, record: &Value) -> Value {
        let Some(obj) = record.as_object() else {
            return to_json_response(machine_op_malformed(
                None,
                MachineOpCommand::MachineOp,
                "record must be a JSON object",
            ));
        };
        let id = obj.get("id").and_then(Value::as_str);
        let Some(cmd_name) = obj.get("type").and_then(Value::as_str) else {
            return to_json_response(machine_op_malformed(
                id,
                MachineOpCommand::MachineOp,
                "record missing string type",
            ));
        };
        let Some(command) = MachineOpCommand::from_str_name(cmd_name) else {
            return json!({
                "id": id,
                "type": "response",
                "command": cmd_name,
                "success": false,
                "error": format!("unsupported command '{cmd_name}'; expected machine_op_v1 family"),
                "code": "unsupported_command",
            });
        };

        match command {
            MachineOpCommand::MachineOpHealth => to_json_response(machine_op_answer(
                id,
                command,
                json!({
                    "status": "ready",
                    "capability": MACHINE_OP_CAPABILITY,
                    "root": self.canonical_root.to_string_lossy(),
                }),
            )),
            MachineOpCommand::MachineOpOwner => to_json_response(machine_op_answer(
                id,
                command,
                json!({
                    "owner": "mhc-hand",
                    "root": self.canonical_root.to_string_lossy(),
                }),
            )),
            MachineOpCommand::MachineOpResult => {
                let lookup = match parse_owned_op_lookup(obj) {
                    Ok(lookup) => lookup,
                    Err(problem) => {
                        return to_json_response(machine_op_malformed(id, command, &problem));
                    }
                };
                let guard = self.ops.lock().unwrap_or_else(PoisonError::into_inner);
                let Some(entry) = guard.entries.get(&lookup.op_id) else {
                    return to_json_response(machine_op_answer(
                        id,
                        command,
                        json!({ "known": false }),
                    ));
                };
                if entry.sender != lookup.sender && !lookup.cross_owner {
                    return to_json_response(machine_op_conflict(id, command));
                }
                let settled = entry.outcome.borrow();
                match &*settled {
                    Some(outcome) => to_json_response(machine_op_answer(
                        id,
                        command,
                        json!({ "known": true, "settled": true, "outcome": outcome }),
                    )),
                    None => to_json_response(machine_op_answer(
                        id,
                        command,
                        json!({ "known": true, "settled": false }),
                    )),
                }
            }
            MachineOpCommand::MachineOpCancel => {
                let lookup = match parse_owned_op_lookup(obj) {
                    Ok(lookup) => lookup,
                    Err(problem) => {
                        return to_json_response(machine_op_malformed(id, command, &problem));
                    }
                };
                let guard = self.ops.lock().unwrap_or_else(PoisonError::into_inner);
                let Some(entry) = guard.entries.get(&lookup.op_id) else {
                    return to_json_response(machine_op_answer(
                        id,
                        command,
                        json!({ "cancelled": false, "known": false }),
                    ));
                };
                if entry.sender != lookup.sender && !lookup.cross_owner {
                    return to_json_response(machine_op_conflict(id, command));
                }
                let _ = entry.cancel_tx.send(true);
                to_json_response(machine_op_answer(
                    id,
                    command,
                    json!({ "cancelled": true, "known": true }),
                ))
            }
            MachineOpCommand::MachineOp => {
                let req = match parse_machine_op(obj) {
                    Ok(req) => req,
                    Err(problem) => {
                        return to_json_response(machine_op_malformed(id, command, &problem));
                    }
                };
                let outcome = self.execute_op(req).await;
                let data = serde_json::to_value(&outcome).unwrap_or_else(|_| {
                    json!({
                        "state": "failed",
                        "error": { "code": "serialize_error", "message": "failed to serialize OpOutcome" }
                    })
                });
                to_json_response(machine_op_answer(id, command, data))
            }
        }
    }

    /// Executes a validated [`MachineOpRequest`] directly, enforcing sender idempotency,
    /// workspace path confinement, secret scrubbing, and bounded timeouts.
    ///
    /// A request that repeats the `op_id` of an op that is still running does not start it again:
    /// it waits for that op and returns its outcome, as it does for an op that already settled.
    pub async fn execute_op(&self, req: MachineOpRequest) -> OpOutcome {
        let cancel_rx = match self.claim_op(&req) {
            OpClaim::Run(cancel_rx) => cancel_rx,
            OpClaim::Attach(mut settled) => return settled_outcome(&mut settled).await,
            OpClaim::Conflict => {
                return OpOutcome::refused(
                    "machine_op_conflict",
                    "op_id is bound to another sender",
                );
            }
        };
        let run = OpRun {
            hand: self,
            op_id: &req.op_id,
            settled: false,
        };

        let Some(timeout) = self.compute_timeout(req.deadline_ms) else {
            return run.settle(OpOutcome::timed_out(
                "deadline_exceeded",
                "operation deadline already elapsed",
            ));
        };

        let mut cancel_wait = cancel_rx.clone();
        let outcome = tokio::select! {
            biased;
            _ = cancel_wait.wait_for(|flag| *flag) => {
                OpOutcome::cancelled("cancelled", "operation cancelled by caller")
            }
            timed = tokio::time::timeout(timeout, self.dispatch_inner(&req)) => {
                match timed {
                    Ok(result) => result,
                    Err(_) => OpOutcome::timed_out(
                        "deadline_exceeded",
                        format!("operation '{}' exceeded {}ms deadline", req.op, timeout.as_millis()),
                    ),
                }
            }
        };

        run.settle(outcome)
    }

    /// Registers `req.op_id` for the caller to run, unless it is already known (running or
    /// settled) or belongs to another sender.
    fn claim_op(&self, req: &MachineOpRequest) -> OpClaim {
        let mut table = self.ops.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(existing) = table.entries.get(&req.op_id) {
            if existing.sender != req.sender && !req.cross_owner {
                return OpClaim::Conflict;
            }
            return OpClaim::Attach(existing.outcome.subscribe());
        }
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (outcome, _) = watch::channel(None);
        table.entries.insert(
            req.op_id.clone(),
            TrackedOp {
                sender: req.sender.clone(),
                cancel_tx,
                outcome,
            },
        );
        OpClaim::Run(cancel_rx)
    }

    /// Records the outcome of a running op, which releases every request attached to it, and
    /// forgets the oldest settled op beyond [`MAX_SETTLED_OPS`].
    fn finish_op(&self, op_id: &str, outcome: OpOutcome) {
        let mut guard = self.ops.lock().unwrap_or_else(PoisonError::into_inner);
        let table = &mut *guard;
        let Some(entry) = table.entries.get(op_id) else {
            return;
        };
        entry.outcome.send_replace(Some(outcome));
        table.settled.push_back(op_id.to_owned());
        if table.settled.len() > MAX_SETTLED_OPS
            && let Some(oldest) = table.settled.pop_front()
        {
            table.entries.remove(&oldest);
        }
    }

    fn compute_timeout(&self, deadline_ms: Option<u64>) -> Option<Duration> {
        let Some(deadline_ms) = deadline_ms else {
            return Some(self.default_timeout);
        };
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|d| u64::try_from(d.as_millis()).ok())
            .unwrap_or(0);
        if deadline_ms <= now_ms {
            return None;
        }
        Some(Duration::from_millis(deadline_ms - now_ms).min(self.default_timeout))
    }

    async fn dispatch_inner(&self, req: &MachineOpRequest) -> OpOutcome {
        if !req.scope.confined {
            return OpOutcome::refused(
                "scope_violation",
                "mhc-hand has no unconfined mode; scope.confined must be true",
            );
        }
        let scope_root = match self.validate_scope_root(&req.scope.root) {
            Ok(root) => root,
            Err(outcome) => return outcome,
        };

        match req.op.as_str() {
            "fs.read" | "read" => self.op_fs_read(&scope_root, &req.args).await,
            "fs.write" | "write" => self.op_fs_write(&scope_root, &req.args).await,
            "fs.edit" | "edit" => self.op_fs_edit(&scope_root, &req.args).await,
            "bash.exec" | "bash" | "shell" => {
                self.op_bash(&scope_root, &req.args, &req.env_overlay).await
            }
            other => OpOutcome::refused(
                "unsupported_op",
                format!("mhc-hand does not implement op '{other}'"),
            ),
        }
    }

    #[allow(clippy::result_large_err)]
    fn validate_scope_root(&self, requested_root: &str) -> Result<PathBuf, OpOutcome> {
        let candidate = Path::new(requested_root);
        if !candidate.is_absolute() {
            return Err(OpOutcome::refused(
                "scope_violation",
                "scope.root must be an absolute path",
            ));
        }
        if candidate == Path::new("/workspace") {
            return Ok(self.canonical_root.clone());
        }
        let canonical = std::fs::canonicalize(candidate).map_err(|err| {
            OpOutcome::refused(
                "scope_violation",
                format!("scope.root '{requested_root}' cannot be resolved: {err}"),
            )
        })?;
        if !canonical.starts_with(&self.canonical_root) {
            return Err(OpOutcome::refused(
                "scope_violation",
                format!(
                    "scope.root '{}' escapes workspace root '{}'",
                    canonical.display(),
                    self.canonical_root.display()
                ),
            ));
        }
        Ok(canonical)
    }

    #[allow(clippy::result_large_err)]
    fn resolve_confined_path(
        &self,
        scope_root: &Path,
        raw_path: &str,
        allow_missing_leaf: bool,
    ) -> Result<PathBuf, OpOutcome> {
        if raw_path.trim().is_empty() {
            return Err(OpOutcome::refused("invalid_args", "path must not be empty"));
        }
        let input = Path::new(raw_path);
        let joined = if let Ok(rel) = input.strip_prefix("/workspace") {
            scope_root.join(rel)
        } else if input.is_absolute() {
            input.to_path_buf()
        } else {
            scope_root.join(input)
        };

        let mut normalized = PathBuf::new();
        for comp in joined.components() {
            match comp {
                Component::Prefix(p) => normalized.push(p.as_os_str()),
                Component::RootDir => normalized.push(comp.as_os_str()),
                Component::CurDir => {}
                Component::Normal(seg) => normalized.push(seg),
                Component::ParentDir => {
                    if !normalized.pop() {
                        return Err(OpOutcome::refused(
                            "scope_violation",
                            "path traverses above filesystem root",
                        ));
                    }
                }
            }
        }

        if !normalized.starts_with(scope_root) || !normalized.starts_with(&self.canonical_root) {
            return Err(OpOutcome::refused(
                "scope_violation",
                format!("path '{raw_path}' escapes confined workspace root"),
            ));
        }

        if let Ok(meta) = std::fs::symlink_metadata(&normalized)
            && (meta.file_type().is_symlink() || normalized.exists())
        {
            let real = std::fs::canonicalize(&normalized).map_err(|_| {
                OpOutcome::refused(
                    "scope_violation",
                    format!("dangling or unreadable symlink for '{raw_path}'"),
                )
            })?;
            if !real.starts_with(scope_root) || !real.starts_with(&self.canonical_root) {
                return Err(OpOutcome::refused(
                    "scope_violation",
                    format!("symlink target for '{raw_path}' escapes confined workspace root"),
                ));
            }
            return Ok(real);
        }

        if !allow_missing_leaf {
            return Err(OpOutcome::failed(
                "not_found",
                format!("file not found: '{raw_path}'"),
            ));
        }

        let mut ancestor = normalized.as_path();
        while std::fs::symlink_metadata(ancestor).is_err() {
            let Some(parent) = ancestor.parent() else {
                break;
            };
            ancestor = parent;
        }
        let canonical_ancestor = std::fs::canonicalize(ancestor).map_err(|err| {
            OpOutcome::refused(
                "scope_violation",
                format!("failed to verify parent directory for '{raw_path}': {err}"),
            )
        })?;
        if !canonical_ancestor.starts_with(scope_root)
            || !canonical_ancestor.starts_with(&self.canonical_root)
        {
            return Err(OpOutcome::refused(
                "scope_violation",
                format!("parent directory of '{raw_path}' escapes confined workspace root"),
            ));
        }
        let suffix = normalized.strip_prefix(ancestor).map_err(|_| {
            OpOutcome::refused(
                "scope_violation",
                format!("failed re-anchoring '{raw_path}' inside workspace"),
            )
        })?;
        Ok(canonical_ancestor.join(suffix))
    }

    async fn op_fs_read(&self, scope_root: &Path, args: &Map<String, Value>) -> OpOutcome {
        let Some(raw_path) = args.get("path").and_then(Value::as_str) else {
            return OpOutcome::refused("invalid_args", "fs.read requires string 'path'");
        };
        let target = match self.resolve_confined_path(scope_root, raw_path, false) {
            Ok(p) => p,
            Err(err) => return err,
        };
        let content = match read_text_capped(&target, raw_path).await {
            Ok(text) => text,
            Err(err) => return err,
        };
        let offset = args
            .get("offset")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(1)
            .max(1);
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok());

        let lines: Vec<&str> = content.lines().collect();
        let total_lines = lines.len();
        let start = (offset - 1).min(total_lines);
        let end = match limit {
            Some(max) => start.saturating_add(max).min(total_lines),
            None => total_lines,
        };
        let selected = lines[start..end].join("\n");

        let mut resp = Map::new();
        resp.insert("content".to_owned(), Value::String(selected));
        resp.insert("totalLines".to_owned(), json!(total_lines));
        resp.insert(
            "startLine".to_owned(),
            json!(if total_lines == 0 { 0 } else { start + 1 }),
        );
        resp.insert("endLine".to_owned(), json!(end));
        OpOutcome::applied(resp)
    }

    async fn op_fs_write(&self, scope_root: &Path, args: &Map<String, Value>) -> OpOutcome {
        let Some(raw_path) = args
            .get("path")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        else {
            return OpOutcome::refused("invalid_args", "fs.write requires non-empty string 'path'");
        };
        let Some(content) = args.get("content").and_then(Value::as_str) else {
            return OpOutcome::refused("invalid_args", "fs.write requires string 'content'");
        };
        let target = match self.resolve_confined_path(scope_root, raw_path, true) {
            Ok(p) => p,
            Err(err) => return err,
        };
        let Some(file_name) = target.file_name().map(std::ffi::OsStr::to_os_string) else {
            return OpOutcome::refused("invalid_args", "fs.write target must name a file");
        };
        let final_target = if let Some(parent) = target.parent() {
            if let Err(err) = tokio::fs::create_dir_all(parent).await {
                return OpOutcome::failed(
                    "io_error",
                    format!("failed creating parent directory for '{raw_path}': {err}"),
                );
            }
            let canonical_parent = match std::fs::canonicalize(parent) {
                Ok(dir) => dir,
                Err(err) => {
                    return OpOutcome::failed(
                        "io_error",
                        format!("failed verifying parent directory for '{raw_path}': {err}"),
                    );
                }
            };
            if !canonical_parent.starts_with(scope_root)
                || !canonical_parent.starts_with(&self.canonical_root)
            {
                return OpOutcome::refused(
                    "scope_violation",
                    format!("parent directory of '{raw_path}' escapes confined workspace root"),
                );
            }
            let candidate = canonical_parent.join(file_name);
            if let Ok(meta) = std::fs::symlink_metadata(&candidate)
                && meta.file_type().is_symlink()
            {
                let real = match std::fs::canonicalize(&candidate) {
                    Ok(real) => real,
                    Err(_) => {
                        return OpOutcome::refused(
                            "scope_violation",
                            format!(
                                "symlink target for '{raw_path}' escapes confined workspace root"
                            ),
                        );
                    }
                };
                if !real.starts_with(scope_root) || !real.starts_with(&self.canonical_root) {
                    return OpOutcome::refused(
                        "scope_violation",
                        format!("symlink target for '{raw_path}' escapes confined workspace root"),
                    );
                }
            }
            candidate
        } else {
            target
        };

        if let Err(err) = tokio::fs::write(&final_target, content.as_bytes()).await {
            return OpOutcome::failed("io_error", format!("failed writing '{raw_path}': {err}"));
        }
        let mut resp = Map::new();
        resp.insert("bytesWritten".to_owned(), json!(content.len()));
        resp.insert("path".to_owned(), json!(raw_path));
        OpOutcome::applied(resp)
    }

    async fn op_fs_edit(&self, scope_root: &Path, args: &Map<String, Value>) -> OpOutcome {
        let Some(raw_path) = args.get("path").and_then(Value::as_str) else {
            return OpOutcome::refused("invalid_args", "fs.edit requires string 'path'");
        };
        let old_text = args
            .get("oldText")
            .or_else(|| args.get("old_text"))
            .and_then(Value::as_str);
        let new_text = args
            .get("newText")
            .or_else(|| args.get("new_text"))
            .and_then(Value::as_str);
        let (Some(old_text), Some(new_text)) = (old_text, new_text) else {
            return OpOutcome::refused(
                "invalid_args",
                "fs.edit requires string 'oldText' and 'newText'",
            );
        };
        if old_text.is_empty() {
            return OpOutcome::refused("invalid_args", "fs.edit 'oldText' must not be empty");
        }
        let replace_all = args
            .get("replaceAll")
            .or_else(|| args.get("replace_all"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let target = match self.resolve_confined_path(scope_root, raw_path, false) {
            Ok(p) => p,
            Err(err) => return err,
        };
        let original = match read_text_capped(&target, raw_path).await {
            Ok(text) => text,
            Err(err) => return err,
        };
        let count = original.matches(old_text).count();
        if count == 0 {
            return OpOutcome::failed(
                "old_text_not_found",
                format!("oldText not found in '{raw_path}'"),
            );
        }
        if count > 1 && !replace_all {
            return OpOutcome::failed(
                "ambiguous_match",
                format!(
                    "oldText matched {count} locations in '{raw_path}'; set replaceAll=true or provide more context"
                ),
            );
        }
        let updated = if replace_all {
            original.replace(old_text, new_text)
        } else {
            original.replacen(old_text, new_text, 1)
        };
        if let Err(err) = tokio::fs::write(&target, updated.as_bytes()).await {
            return OpOutcome::failed("io_error", format!("failed writing '{raw_path}': {err}"));
        }

        let mut resp = Map::new();
        resp.insert(
            "replacements".to_owned(),
            json!(if replace_all { count } else { 1 }),
        );
        resp.insert("path".to_owned(), json!(raw_path));
        OpOutcome::applied(resp)
    }

    #[cfg(unix)]
    async fn op_bash(
        &self,
        scope_root: &Path,
        args: &Map<String, Value>,
        env_overlay: &BTreeMap<String, String>,
    ) -> OpOutcome {
        let Some(command_str) = args
            .get("command")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        else {
            return OpOutcome::refused("invalid_args", "bash.exec requires non-empty 'command'");
        };

        let cwd = match args.get("cwd").and_then(Value::as_str) {
            Some(raw_cwd) => match self.resolve_confined_path(scope_root, raw_cwd, false) {
                Ok(dir) => dir,
                Err(err) => return err,
            },
            None => scope_root.to_path_buf(),
        };

        bash::run(command_str, &cwd, env_overlay, &self.env_passthrough).await
    }

    #[cfg(not(unix))]
    async fn op_bash(
        &self,
        _scope_root: &Path,
        _args: &Map<String, Value>,
        _env_overlay: &BTreeMap<String, String>,
    ) -> OpOutcome {
        OpOutcome::refused(
            "unsupported_op",
            "bash.exec is only supported on unix hosts",
        )
    }
}

/// Reads the file at `target` as UTF-8 text. A file larger than [`MAX_READ_BYTES`] is refused with
/// `file_too_large`, and at most one byte past the limit is ever read into memory.
#[allow(clippy::result_large_err)]
async fn read_text_capped(target: &Path, raw_path: &str) -> Result<String, OpOutcome> {
    let mut bytes = Vec::new();
    let read = async {
        let file = tokio::fs::File::open(target).await?;
        file.take(MAX_READ_BYTES + 1).read_to_end(&mut bytes).await
    };
    if let Err(err) = read.await {
        return Err(OpOutcome::failed(
            "io_error",
            format!("failed reading '{raw_path}': {err}"),
        ));
    }
    if bytes.len() as u64 > MAX_READ_BYTES {
        return Err(OpOutcome::refused(
            "file_too_large",
            format!("'{raw_path}' is larger than the {MAX_READ_BYTES}-byte file size limit"),
        ));
    }
    String::from_utf8(bytes)
        .map_err(|err| OpOutcome::failed("io_error", format!("failed reading '{raw_path}': {err}")))
}

fn to_json_response(resp: maho_rpc_proto::delegation_wire::DelegationResponse) -> Value {
    serde_json::to_value(resp).unwrap_or_else(|_| {
        json!({
            "type": "response",
            "command": "machine_op",
            "success": false,
            "error": "failed to serialize response"
        })
    })
}

/// Serves `machine_op_v1` JSONL lines concurrently from `reader` and writes JSONL responses to `writer`.
///
/// Each parsed record runs on its own task so in-flight `bash.exec` commands never block
/// `machine_op_cancel`, `machine_op_health`, `machine_op_result`, or parallel lane operations.
pub async fn serve_jsonl<R, W>(
    executor: Arc<HandExecutor>,
    reader: R,
    mut writer: W,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let writer_task = tokio::spawn(async move {
        while let Some(mut encoded) = out_rx.recv().await {
            encoded.push('\n');
            writer.write_all(encoded.as_bytes()).await?;
            writer.flush().await?;
        }
        Ok::<(), std::io::Error>(())
    });

    let mut in_flight = JoinSet::new();
    let mut lines = BufReader::new(reader).lines();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(&line) {
            Ok(record) => {
                let exec = Arc::clone(&executor);
                let tx = out_tx.clone();
                in_flight.spawn(async move {
                    let response = exec.handle_record(&record).await;
                    let _ = tx.send(response.to_string());
                });
            }
            Err(err) => {
                let response = to_json_response(machine_op_malformed(
                    None,
                    MachineOpCommand::MachineOp,
                    &format!("invalid JSON line: {err}"),
                ));
                let _ = out_tx.send(response.to_string());
            }
        }
    }

    while in_flight.join_next().await.is_some() {}
    drop(out_tx);
    writer_task.await.map_err(std::io::Error::other)?
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::Read;

    use maho_rpc_proto::machine_op::wire::{OpScope, OpState};
    use tokio::sync::oneshot;

    use super::*;

    const EVENT_TIMEOUT: Duration = Duration::from_secs(10);

    fn make_fifo(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        let status = std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo {} failed", path.display());
        path
    }

    // A test command and the test meet in a named pipe, so the test awaits the exact moment the
    // command has reached a point instead of sleeping or polling for it.

    /// Fires once the command under test has written to the pipe `name` in `dir`.
    fn fifo_written(dir: &Path, name: &str) -> oneshot::Receiver<()> {
        let path = make_fifo(dir, name);
        let (tx, rx) = oneshot::channel();
        std::thread::spawn(move || {
            // Opening a pipe for reading blocks until the command opens it for writing.
            let mut pipe = std::fs::File::open(&path).expect("open fifo");
            let mut marker = [0u8; 1];
            pipe.read_exact(&mut marker).expect("read marker");
            let _ = tx.send(());
        });
        rx
    }

    /// Fires once every process that held the pipe `name` in `dir` open for writing has exited.
    fn fifo_closed(dir: &Path, name: &str) -> oneshot::Receiver<()> {
        let path = make_fifo(dir, name);
        let (tx, rx) = oneshot::channel();
        std::thread::spawn(move || {
            let mut pipe = std::fs::File::open(&path).expect("open fifo");
            pipe.read_to_end(&mut Vec::new()).expect("read to end");
            let _ = tx.send(());
        });
        rx
    }

    /// Lets the command that is blocked reading the pipe at `path` continue.
    fn open_gate(path: PathBuf) {
        std::thread::spawn(move || std::fs::write(path, b"go\n").expect("open gate"));
    }

    async fn event(what: &str, signal: oneshot::Receiver<()>) {
        tokio::time::timeout(EVENT_TIMEOUT, signal)
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
            .unwrap_or_else(|_| panic!("the fifo reader ended before {what}"));
    }

    async fn is_known(hand: &HandExecutor, op_id: &str) -> bool {
        let lookup = json!({
            "id": "lookup",
            "type": "machine_op_result",
            "op_id": op_id,
            "sender": "lane-1",
        });
        let reply = hand.handle_record(&lookup).await;
        reply["data"]["known"].as_bool().expect("known flag")
    }

    fn op_request(op: &str, op_id: &str, args: Value) -> MachineOpRequest {
        MachineOpRequest {
            op: op.to_owned(),
            args: args
                .as_object()
                .cloned()
                .expect("args must be a JSON object"),
            op_id: op_id.to_owned(),
            deadline_ms: None,
            scope: OpScope {
                root: "/workspace".to_owned(),
                confined: true,
            },
            sender: "lane-1".to_owned(),
            env_overlay: BTreeMap::new(),
            cross_owner: false,
        }
    }

    #[tokio::test]
    async fn confines_paths_scrubs_secrets_and_applies_edits() {
        let dir = tempfile::tempdir().expect("tempdir");
        let hand = HandExecutor::new(HandConfig::new(dir.path())).expect("hand");
        let root_str = hand.canonical_root().to_string_lossy().into_owned();

        let escape_req = json!({
            "id": "1",
            "type": "machine_op",
            "op": "fs.write",
            "args": { "path": "../outside.txt", "content": "nope" },
            "op_id": "op-escape",
            "scope": { "root": root_str, "confined": true },
            "sender": "lane-1",
        });
        let escape_resp = hand.handle_record(&escape_req).await;
        assert_eq!(escape_resp["data"]["state"], "refused");
        assert_eq!(escape_resp["data"]["error"]["code"], "scope_violation");

        // Empty file creation (e.g. __init__.py / .gitkeep) must succeed.
        let empty_req = json!({
            "id": "1b",
            "type": "machine_op",
            "op": "fs.write",
            "args": { "path": "pkg/__init__.py", "content": "" },
            "op_id": "op-empty-write",
            "scope": { "root": "/workspace", "confined": true },
            "sender": "lane-1",
        });
        let empty_resp = hand.handle_record(&empty_req).await;
        assert_eq!(empty_resp["data"]["state"], "applied");
        assert_eq!(empty_resp["data"]["response"]["bytesWritten"], 0);

        {
            let outside_dir = tempfile::tempdir().expect("outside tempdir");
            let link_path = dir.path().join("escaped_link");
            std::os::unix::fs::symlink(outside_dir.path(), &link_path).expect("symlink");
            let symlink_escape = json!({
                "id": "1c",
                "type": "machine_op",
                "op": "fs.write",
                "args": { "path": "escaped_link/pwned.txt", "content": "nope" },
                "op_id": "op-symlink-escape",
                "scope": { "root": "/workspace", "confined": true },
                "sender": "lane-1",
            });
            let symlink_resp = hand.handle_record(&symlink_escape).await;
            assert_eq!(symlink_resp["data"]["state"], "refused");
            assert_eq!(symlink_resp["data"]["error"]["code"], "scope_violation");
        }

        let write_req = json!({
            "id": "2",
            "type": "machine_op",
            "op": "fs.write",
            "args": { "path": "src/lib.rs", "content": "pub fn answer() -> u32 { 41 }\n" },
            "op_id": "op-write",
            "scope": { "root": "/workspace", "confined": true },
            "sender": "lane-1",
        });
        assert_eq!(
            hand.handle_record(&write_req).await["data"]["state"],
            "applied"
        );

        let edit_req = json!({
            "id": "3",
            "type": "machine_op",
            "op": "fs.edit",
            "args": { "path": "src/lib.rs", "oldText": "41", "newText": "42" },
            "op_id": "op-edit",
            "scope": { "root": "/workspace", "confined": true },
            "sender": "lane-1",
        });
        assert_eq!(
            hand.handle_record(&edit_req).await["data"]["state"],
            "applied"
        );

        let bash_req = json!({
            "id": "4",
            "type": "machine_op",
            "op": "bash.exec",
            "args": { "command": "printf '%s|%s|' \"${OPENAI_API_KEY:-}\" \"${SAFE_LANE_TAG:-}\"; cat src/lib.rs" },
            "op_id": "op-bash",
            "scope": { "root": "/workspace", "confined": true },
            "sender": "lane-1",
            "env_overlay": {
                "OPENAI_API_KEY": "sk-super-secret",
                "SAFE_LANE_TAG": "lane-ok"
            }
        });
        let bash_resp = hand.handle_record(&bash_req).await;
        assert_eq!(bash_resp["data"]["state"], "applied");
        assert_eq!(
            bash_resp["data"]["response"]["stdout"],
            "|lane-ok|pub fn answer() -> u32 { 42 }\n"
        );

        let conflict_lookup = json!({
            "id": "5",
            "type": "machine_op_result",
            "op_id": "op-bash",
            "sender": "lane-2",
        });
        let conflict_resp = hand.handle_record(&conflict_lookup).await;
        assert_eq!(conflict_resp["success"], false);
        assert_eq!(conflict_resp["errorCode"], "machine_op_conflict");
    }

    #[tokio::test]
    async fn a_repeated_in_flight_op_id_attaches_to_the_running_op() {
        let dir = tempfile::tempdir().expect("tempdir");
        let hand = HandExecutor::new(HandConfig {
            default_timeout: Duration::from_secs(10),
            ..HandConfig::new(dir.path())
        })
        .expect("hand");
        let started = fifo_written(dir.path(), "started.fifo");
        let gate = make_fifo(dir.path(), "gate.fifo");

        // Records each execution, announces itself, then waits at the gate before it finishes.
        let request = op_request(
            "bash.exec",
            "op-repeat",
            json!({ "command": "echo ran >> runs.txt; echo started > started.fifo; read -r _ < gate.fifo; echo finished" }),
        );

        let first = hand.execute_op(request.clone());
        let second = async {
            event("the command to start", started).await;
            let mut duplicate = std::pin::pin!(hand.execute_op(request.clone()));
            // Poll the duplicate once, so it has met the running op before the gate opens.
            tokio::select! {
                biased;
                _ = &mut duplicate => panic!("a duplicate of a running op must wait for it"),
                () = std::future::ready(()) => {}
            }
            open_gate(gate);
            duplicate.await
        };
        let (first, second) = tokio::join!(first, second);

        assert_eq!(first.state, OpState::Applied);
        assert_eq!(
            first.response.as_ref().expect("response")["stdout"],
            "finished\n"
        );
        assert_eq!(
            second, first,
            "a repeated op id must return the outcome of the op it attached to"
        );
        let runs = std::fs::read_to_string(dir.path().join("runs.txt")).expect("runs.txt");
        assert_eq!(runs.lines().count(), 1, "the command must run once");
    }

    #[tokio::test]
    async fn a_repeated_settled_op_id_returns_the_stored_outcome_without_running_again() {
        let dir = tempfile::tempdir().expect("tempdir");
        let hand = HandExecutor::new(HandConfig::new(dir.path())).expect("hand");
        let request = op_request(
            "bash.exec",
            "op-once",
            json!({ "command": "echo ran >> runs.txt; echo done" }),
        );

        let first = hand.execute_op(request.clone()).await;
        let second = hand.execute_op(request).await;

        assert_eq!(first.state, OpState::Applied);
        assert_eq!(second, first);
        let runs = std::fs::read_to_string(dir.path().join("runs.txt")).expect("runs.txt");
        assert_eq!(runs.lines().count(), 1, "the command must run once");
    }

    #[tokio::test]
    async fn dropping_the_running_request_releases_the_requests_attached_to_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let hand = HandExecutor::new(HandConfig::new(dir.path())).expect("hand");
        let started = fifo_written(dir.path(), "started.fifo");
        let request = op_request(
            "bash.exec",
            "op-abandoned",
            json!({ "command": "echo started > started.fifo; sleep 30" }),
        );

        let mut owner = Box::pin(hand.execute_op(request.clone()));
        tokio::select! {
            biased;
            _ = &mut owner => panic!("the command runs until it is cancelled"),
            () = event("the command to start", started) => {}
        }
        let mut duplicate = std::pin::pin!(hand.execute_op(request));
        // Poll the duplicate once, so it has met the running op before the owner goes away.
        tokio::select! {
            biased;
            _ = &mut duplicate => panic!("a duplicate of a running op must wait for it"),
            () = std::future::ready(()) => {}
        }

        drop(owner);

        let released = tokio::time::timeout(EVENT_TIMEOUT, duplicate)
            .await
            .expect("the attached request must be released when the running one is dropped");
        assert_eq!(released.state, OpState::Cancelled);
        assert_eq!(released.error.expect("error").code, "abandoned");
    }

    #[tokio::test]
    async fn serve_jsonl_cancels_in_flight_bash_and_answers_health_concurrently() {
        let dir = tempfile::tempdir().expect("tempdir");
        let hand = Arc::new(HandExecutor::new(HandConfig::new(dir.path())).expect("hand"));
        let started = fifo_written(dir.path(), "started.fifo");
        let group_exited = fifo_closed(dir.path(), "group.fifo");

        let (mut client_write, server_read) = tokio::io::duplex(64 * 1024);
        let (server_write, client_read) = tokio::io::duplex(64 * 1024);

        let server_task = tokio::spawn(serve_jsonl(hand, server_read, server_write));
        let mut reader = BufReader::new(client_read).lines();

        // Start a slow bash command. The shell and its backgrounded grandchild both hold
        // `group.fifo` open, so that pipe only reaches end-of-file once the whole process group
        // is gone.
        let started_line = json!({
            "id": "slow-1",
            "type": "machine_op",
            "op": "bash.exec",
            "args": { "command": "exec 3> group.fifo; sleep 30 & echo started > started.fifo; wait" },
            "op_id": "op-slow-bash",
            "scope": { "root": "/workspace", "confined": true },
            "sender": "lane-1",
        })
        .to_string();
        client_write
            .write_all(format!("{started_line}\n").as_bytes())
            .await
            .expect("write slow op");
        client_write.flush().await.expect("flush");

        // The command announces itself once it runs, so the op is in flight and unsettled.
        event("the command to start", started).await;
        let probe = json!({
            "id": "probe",
            "type": "machine_op_result",
            "op_id": "op-slow-bash",
            "sender": "lane-1",
        })
        .to_string();
        client_write
            .write_all(format!("{probe}\n").as_bytes())
            .await
            .expect("write probe");
        client_write.flush().await.expect("flush");

        let probe_line = tokio::time::timeout(Duration::from_secs(5), reader.next_line())
            .await
            .expect("probe response within 5s")
            .expect("io")
            .expect("line");
        let probe_val: Value = serde_json::from_str(&probe_line).expect("json");
        assert_eq!(probe_val["id"], "probe");
        assert_eq!(probe_val["data"]["known"], true);
        assert_eq!(probe_val["data"]["settled"], false);

        // Health check must succeed immediately even while `sleep 30` is running.
        let health = json!({ "id": "health-1", "type": "machine_op_health" }).to_string();
        client_write
            .write_all(format!("{health}\n").as_bytes())
            .await
            .expect("write health");
        client_write.flush().await.expect("flush");

        let health_line = tokio::time::timeout(Duration::from_secs(5), reader.next_line())
            .await
            .expect("health response within 5s")
            .expect("io")
            .expect("line");
        let health_val: Value = serde_json::from_str(&health_line).expect("json");
        assert_eq!(health_val["id"], "health-1");
        assert_eq!(health_val["data"]["status"], "ready");

        // Cancel the in-flight bash command and verify both the cancel ack and cancelled outcome arrive promptly.
        let cancel = json!({
            "id": "cancel-1",
            "type": "machine_op_cancel",
            "op_id": "op-slow-bash",
            "sender": "lane-1",
        })
        .to_string();
        client_write
            .write_all(format!("{cancel}\n").as_bytes())
            .await
            .expect("write cancel");
        client_write.flush().await.expect("flush");

        let mut saw_cancel_ack = false;
        let mut saw_cancelled_op = false;
        while !(saw_cancel_ack && saw_cancelled_op) {
            let line = tokio::time::timeout(Duration::from_secs(5), reader.next_line())
                .await
                .expect("cancel settlement within 5s")
                .expect("io")
                .expect("line");
            let val: Value = serde_json::from_str(&line).expect("json");
            if val["id"] == "cancel-1" {
                assert_eq!(val["data"]["cancelled"], true);
                saw_cancel_ack = true;
            } else if val["id"] == "slow-1" {
                assert_eq!(val["data"]["state"], "cancelled");
                saw_cancelled_op = true;
            }
        }

        // Cancelling kills the whole process group, grandchild included.
        event("the process group to exit", group_exited).await;

        drop(client_write);
        server_task
            .await
            .expect("join")
            .expect("serve_jsonl clean exit");
    }

    #[tokio::test]
    async fn bash_output_past_the_cap_is_drained_but_not_kept() {
        let dir = tempfile::tempdir().expect("tempdir");
        let hand = HandExecutor::new(HandConfig::new(dir.path())).expect("hand");

        // Far more than the cap on both streams. The command can only finish, and exit 0, if
        // the hand keeps reading what it does not keep.
        let outcome = hand
            .execute_op(op_request(
                "bash.exec",
                "op-flood",
                json!({ "command": "head -c 50000000 /dev/zero; head -c 3000000 /dev/zero >&2" }),
            ))
            .await;

        assert_eq!(outcome.state, OpState::Applied);
        let response = outcome.response.expect("response");
        assert_eq!(response["exitCode"], 0);
        assert_eq!(response["truncated"], true);
        assert_eq!(
            response["stdout"].as_str().map(str::len),
            Some(MAX_OUTPUT_BYTES)
        );
        assert_eq!(
            response["stderr"].as_str().map(str::len),
            Some(MAX_OUTPUT_BYTES)
        );
    }

    #[tokio::test]
    async fn bash_starts_from_an_empty_environment_plus_the_allowlist() {
        let dir = tempfile::tempdir().expect("tempdir");
        let hand = HandExecutor::new(HandConfig::new(dir.path())).expect("hand");

        // `compgen -e` names the exported variables, whatever the hand's own environment holds.
        let outcome = hand
            .execute_op(op_request(
                "bash.exec",
                "op-env",
                json!({ "command": "compgen -e" }),
            ))
            .await;

        assert_eq!(outcome.state, OpState::Applied);
        let response = outcome.response.expect("response");
        let inherited = ["PATH", "HOME", "USER", "LANG", "TERM", "TMPDIR", "SHELL"];
        let exported_by_bash = ["PWD", "OLDPWD", "SHLVL", "_"];
        let strays: Vec<&str> = response["stdout"]
            .as_str()
            .expect("stdout")
            .lines()
            .filter(|name| {
                !inherited.contains(name)
                    && !exported_by_bash.contains(name)
                    && !name.starts_with("LC_")
            })
            .collect();
        assert!(
            strays.is_empty(),
            "variables outside the allowlist reached the command: {strays:?}"
        );
    }

    #[tokio::test]
    async fn fs_read_refuses_a_file_over_the_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let hand = HandExecutor::new(HandConfig::new(dir.path())).expect("hand");
        let cap = usize::try_from(MAX_READ_BYTES).expect("cap fits in usize");
        std::fs::write(dir.path().join("at_cap.txt"), vec![b'a'; cap]).expect("write");
        std::fs::write(dir.path().join("over_cap.txt"), vec![b'a'; cap + 1]).expect("write");

        let at_cap = hand
            .execute_op(op_request(
                "fs.read",
                "op-at-cap",
                json!({ "path": "at_cap.txt" }),
            ))
            .await;
        assert_eq!(at_cap.state, OpState::Applied);

        let over_cap = hand
            .execute_op(op_request(
                "fs.read",
                "op-over-cap",
                json!({ "path": "over_cap.txt" }),
            ))
            .await;
        assert_eq!(over_cap.state, OpState::Refused);
        assert_eq!(over_cap.error.expect("error").code, "file_too_large");
    }

    #[tokio::test]
    async fn fs_edit_refuses_a_file_over_the_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let hand = HandExecutor::new(HandConfig::new(dir.path())).expect("hand");
        let cap = usize::try_from(MAX_READ_BYTES).expect("cap fits in usize");
        let file_of = |len: usize| {
            let mut bytes = b"needle".to_vec();
            bytes.resize(len, b'a');
            bytes
        };
        let over_cap = file_of(cap + 1);
        std::fs::write(dir.path().join("at_cap.txt"), file_of(cap)).expect("write");
        std::fs::write(dir.path().join("over_cap.txt"), &over_cap).expect("write");
        let edit = |path: &str, op_id: &str| {
            op_request(
                "fs.edit",
                op_id,
                json!({ "path": path, "oldText": "needle", "newText": "pin" }),
            )
        };

        let at_cap = hand.execute_op(edit("at_cap.txt", "op-edit-at-cap")).await;
        assert_eq!(at_cap.state, OpState::Applied);
        let edited = std::fs::metadata(dir.path().join("at_cap.txt")).expect("metadata");
        assert_eq!(edited.len(), MAX_READ_BYTES - 3);

        let refused = hand
            .execute_op(edit("over_cap.txt", "op-edit-over-cap"))
            .await;
        assert_eq!(refused.state, OpState::Refused);
        assert_eq!(refused.error.expect("error").code, "file_too_large");
        assert_eq!(
            std::fs::read(dir.path().join("over_cap.txt")).expect("read"),
            over_cap,
            "a refused edit must leave the file untouched"
        );
    }

    #[tokio::test]
    async fn an_unconfined_scope_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let hand = HandExecutor::new(HandConfig::new(dir.path())).expect("hand");
        let mut request = op_request(
            "fs.write",
            "op-unconfined",
            json!({ "path": "unconfined.txt", "content": "x" }),
        );
        request.scope.confined = false;

        let outcome = hand.execute_op(request).await;

        assert_eq!(outcome.state, OpState::Refused);
        assert_eq!(outcome.error.expect("error").code, "scope_violation");
        assert!(!dir.path().join("unconfined.txt").exists());
    }

    #[tokio::test]
    async fn only_the_most_recent_settled_ops_are_remembered() {
        let dir = tempfile::tempdir().expect("tempdir");
        let hand = HandExecutor::new(HandConfig::new(dir.path())).expect("hand");
        for n in 0..=MAX_SETTLED_OPS {
            let outcome = hand
                .execute_op(op_request("no.such.op", &format!("op-{n}"), json!({})))
                .await;
            assert_eq!(outcome.state, OpState::Refused);
        }

        assert!(!is_known(&hand, "op-0").await);
        assert!(is_known(&hand, "op-1").await);
        assert!(is_known(&hand, &format!("op-{MAX_SETTLED_OPS}")).await);
    }
}
