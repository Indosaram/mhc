//! Loop-less sandbox executor (`mhc-hand`) speaking `machine_op_v1` JSONL.
//!
//! Designed for cloud lane workers where `mhc-fx-wasm` runs the stateless/durable
//! agent brain on an edge/WASM worker and delegates only workspace-confined filesystem
//! and shell effects (`fs.read`, `fs.write`, `fs.edit`, `bash.exec`) to an isolated sandbox.

use std::collections::{BTreeMap, HashMap};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use maho_process_env::env_scrub::scrub_secrets;
use maho_rpc_proto::machine_op::wire::{
    MACHINE_OP_CAPABILITY, MachineOpCommand, MachineOpRequest, OpOutcome, OpState,
    machine_op_answer, machine_op_conflict, machine_op_malformed, parse_machine_op,
    parse_owned_op_lookup,
};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

/// Maximum captured stdout/stderr bytes per `bash.exec` invocation (512 KiB).
pub const MAX_OUTPUT_BYTES: usize = 512 * 1024;
/// Default operation timeout when `deadline_ms` is omitted (30s).
pub const DEFAULT_OP_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, thiserror::Error)]
pub enum HandError {
    #[error("workspace root cannot be canonicalized: {0}")]
    InvalidRoot(#[from] std::io::Error),
}

#[derive(Clone)]
struct TrackedOp {
    sender: String,
    cancel_tx: watch::Sender<bool>,
    outcome: Option<OpOutcome>,
}

/// Ensures an aborted or timed-out `bash.exec` tears down its entire Unix process group
/// (including grandchild processes holding stdout/stderr pipes) without `unsafe`.
struct ProcessGroupGuard {
    #[cfg(unix)]
    pgid: Option<u32>,
    disarmed: bool,
}

impl ProcessGroupGuard {
    fn new(pid: Option<u32>) -> Self {
        #[cfg(not(unix))]
        let _ = pid;
        Self {
            #[cfg(unix)]
            pgid: pid,
            disarmed: false,
        }
    }

    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        #[cfg(unix)]
        if let Some(pgid) = self.pgid {
            let _ = std::process::Command::new("kill")
                .args(["-KILL", "--", &format!("-{pgid}")])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

#[derive(Clone, Debug)]
pub struct HandConfig {
    pub workspace_root: PathBuf,
    pub default_timeout: Duration,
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
    env_passthrough: Vec<String>,
    ops: Mutex<HashMap<String, TrackedOp>>,
}

impl HandExecutor {
    pub fn new(config: HandConfig) -> Result<Self, HandError> {
        std::fs::create_dir_all(&config.workspace_root)?;
        let canonical_root = std::fs::canonicalize(&config.workspace_root)?;
        Ok(Self {
            canonical_root,
            default_timeout: config.default_timeout,
            env_passthrough: config.env_passthrough,
            ops: Mutex::new(HashMap::new()),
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
                let Some(entry) = guard.get(&lookup.op_id) else {
                    return to_json_response(machine_op_answer(
                        id,
                        command,
                        json!({ "known": false }),
                    ));
                };
                if entry.sender != lookup.sender && !lookup.cross_owner {
                    return to_json_response(machine_op_conflict(id, command));
                }
                match &entry.outcome {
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
                let Some(entry) = guard.get(&lookup.op_id) else {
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
    pub async fn execute_op(&self, req: MachineOpRequest) -> OpOutcome {
        let cancel_rx = {
            let mut guard = self.ops.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(existing) = guard.get(&req.op_id) {
                if existing.sender != req.sender && !req.cross_owner {
                    return OpOutcome::refused(
                        "machine_op_conflict",
                        "op_id is bound to another sender",
                    );
                }
                if let Some(done) = &existing.outcome {
                    return done.clone();
                }
            }
            let (cancel_tx, cancel_rx) = watch::channel(false);
            guard.insert(
                req.op_id.clone(),
                TrackedOp {
                    sender: req.sender.clone(),
                    cancel_tx,
                    outcome: None,
                },
            );
            cancel_rx
        };

        let Some(timeout) = self.compute_timeout(req.deadline_ms) else {
            let expired =
                OpOutcome::timed_out("deadline_exceeded", "operation deadline already elapsed");
            self.finish_op(&req.op_id, expired.clone());
            return expired;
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

        self.finish_op(&req.op_id, outcome.clone());
        outcome
    }

    fn finish_op(&self, op_id: &str, outcome: OpOutcome) {
        let mut guard = self.ops.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = guard.get_mut(op_id) {
            entry.outcome = Some(outcome);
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
                    "scope.root '{}' escapes sandbox root '{}'",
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
        let content = match tokio::fs::read_to_string(&target).await {
            Ok(text) => text,
            Err(err) => {
                return OpOutcome::failed(
                    "io_error",
                    format!("failed reading '{raw_path}': {err}"),
                );
            }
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
        let original = match tokio::fs::read_to_string(&target).await {
            Ok(text) => text,
            Err(err) => {
                return OpOutcome::failed(
                    "io_error",
                    format!("failed reading '{raw_path}': {err}"),
                );
            }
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

        let mut scrubbed_env: BTreeMap<String, String> = std::env::vars().collect();
        for (k, v) in env_overlay {
            scrubbed_env.insert(k.clone(), v.clone());
        }
        scrub_secrets(&mut scrubbed_env, &self.env_passthrough);

        let mut cmd = Command::new("bash");
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.as_std_mut().process_group(0);
        }
        cmd.arg("-c")
            .arg(command_str)
            .current_dir(&cwd)
            .env_clear()
            .envs(&scrubbed_env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                return OpOutcome::failed(
                    "spawn_failed",
                    format!("failed spawning bash in sandbox: {err}"),
                );
            }
        };
        let mut pg_guard = ProcessGroupGuard::new(child.id());

        let output = match child.wait_with_output().await {
            Ok(output) => {
                pg_guard.disarm();
                output
            }
            Err(err) => {
                return OpOutcome::failed(
                    "spawn_failed",
                    format!("failed waiting on bash in sandbox: {err}"),
                );
            }
        };

        let stdout = truncate_utf8(&output.stdout, MAX_OUTPUT_BYTES);
        let stderr = truncate_utf8(&output.stderr, MAX_OUTPUT_BYTES);
        let exit_code = output.status.code().unwrap_or(-1);

        let mut resp = Map::new();
        resp.insert("stdout".to_owned(), Value::String(stdout));
        resp.insert("stderr".to_owned(), Value::String(stderr));
        resp.insert("exitCode".to_owned(), json!(exit_code));
        resp.insert(
            "truncated".to_owned(),
            json!(output.stdout.len() > MAX_OUTPUT_BYTES || output.stderr.len() > MAX_OUTPUT_BYTES),
        );
        OpOutcome {
            state: OpState::Applied,
            response: Some(resp),
            error: None,
        }
    }
}

fn truncate_utf8(bytes: &[u8], limit: usize) -> String {
    let slice = if bytes.len() > limit {
        &bytes[..limit]
    } else {
        bytes
    };
    String::from_utf8_lossy(slice).into_owned()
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

#[cfg(test)]
mod tests {
    use super::*;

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

        #[cfg(unix)]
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
    async fn serve_jsonl_cancels_in_flight_bash_and_answers_health_concurrently() {
        let dir = tempfile::tempdir().expect("tempdir");
        let hand = Arc::new(HandExecutor::new(HandConfig::new(dir.path())).expect("hand"));

        let (mut client_write, server_read) = tokio::io::duplex(64 * 1024);
        let (server_write, client_read) = tokio::io::duplex(64 * 1024);

        let server_task = tokio::spawn(serve_jsonl(hand, server_read, server_write));
        let mut reader = BufReader::new(client_read).lines();

        // Start a slow bash command with a grandchild sleep holding stdout.
        let started_line = json!({
            "id": "slow-1",
            "type": "machine_op",
            "op": "bash.exec",
            "args": { "command": "echo ready; sleep 30" },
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

        // Poll machine_op_result until the op is registered (`known == true`), proving it is in flight.
        loop {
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

            let line = tokio::time::timeout(Duration::from_secs(5), reader.next_line())
                .await
                .expect("probe response within 5s")
                .expect("io")
                .expect("line");
            let val: Value = serde_json::from_str(&line).expect("json");
            if val["id"] == "probe" && val["data"]["known"] == true {
                assert_eq!(val["data"]["settled"], false);
                break;
            }
        }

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

        drop(client_write);
        server_task
            .await
            .expect("join")
            .expect("serve_jsonl clean exit");
    }
}
