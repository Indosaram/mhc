//! The post-edit comment checker every mhc session gets (builtin factory `comment-checker`).
//!
//! It reuses the user port's request extraction ([`crate::core`]) and runner ([`crate::cli`]) and
//! finds or downloads the program through [`crate::checker::provision`]. When the user-installed
//! `pi-comment-checker` port is active the builtin registers nothing, so no file is checked twice.

use crate::checker::HookInput;
use crate::checker::provision::hex_digest;
use crate::cli::{RunResult, RunStatus, run_checker};
use crate::core::{extract_comment_check_requests, to_hook_input};
use futures::stream::{self, StreamExt};
use maho_ext_api::{
    EventKind, EventResult, Extension, ExtensionApi, ExtensionEvent, NotificationType, ToolContent,
    ToolResultEventResult,
};
use serde_json::Value;
use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Tool-hook status shown while the checker runs.
pub const HOOK_STATUS: &str = "Checking new comments";
/// Checker runs one tool result keeps in flight at once.
const CHECK_CONCURRENCY: usize = 4;

pub type LocateFuture = Pin<Box<dyn Future<Output = Option<PathBuf>> + Send>>;
/// Finds (or downloads) the program; `None` leaves the checker inert for the session.
pub type Locate = Arc<dyn Fn() -> LocateFuture + Send + Sync>;
pub type RunFuture = Pin<Box<dyn Future<Output = RunResult> + Send>>;
/// Runs the program on one hook payload.
pub type Run = Arc<dyn Fn(HookInput, PathBuf) -> RunFuture + Send + Sync>;
/// Whether `comment_checker.enabled` allows the checker for a working directory.
pub type Enabled = Arc<dyn Fn(&Path) -> bool + Send + Sync>;

/// `comment_checker.enabled` of a merged config view; on unless explicitly `false`.
pub fn enabled_in(view: &Value) -> bool {
    view.get("comment_checker")
        .and_then(|section| section.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

pub struct BuiltinCommentChecker {
    pub user_port_installed: bool,
    pub enabled: Enabled,
    pub locate: Locate,
    pub run: Run,
}

impl BuiltinCommentChecker {
    /// The process environment's lookup and download, with the stderr diagnostic sink.
    pub fn from_env(user_port_installed: bool, enabled: Enabled) -> Self {
        Self {
            user_port_installed,
            enabled,
            locate: Arc::new(|| -> LocateFuture {
                Box::pin(async {
                    let mut locator = crate::checker::provision::Locator::from_env();
                    locator.report = Arc::new(|line: &str| maho_ext_api::diagnostic(line));
                    locator.locate().await
                })
            }),
            run: Arc::new(|input: HookInput, binary: PathBuf| -> RunFuture {
                Box::pin(async move { run_checker(&input, Some(&binary)).await })
            }),
        }
    }
}

#[derive(Default)]
struct SessionState {
    /// Resolved once per session; concurrent results wait for the single attempt.
    binary: tokio::sync::OnceCell<Option<PathBuf>>,
    /// Set after a checker failure: no more runs this session.
    failed: AtomicBool,
    /// Files that received feedback in the current turn.
    reported: Mutex<HashSet<PathBuf>>,
    /// SHA-256 of every stdin payload the checker passed this session.
    passed: Mutex<HashSet<String>>,
}

/// SHA-256 of the exact bytes [`run_checker`] writes to the checker's stdin.
fn payload_digest(input: &HookInput) -> Option<String> {
    serde_json::to_vec(input)
        .ok()
        .map(|payload| hex_digest(&payload))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Starts the session's single locate attempt in the background unless it already ran; a tool
/// result that needs the program meanwhile awaits that same attempt.
fn prefetch(state: &Arc<SessionState>, locate: &Locate) {
    // Outside a runtime nothing starts here; the first edit result then locates as before.
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    if state.binary.initialized() {
        return;
    }
    let state = Arc::clone(state);
    let locate = Arc::clone(locate);
    runtime.spawn(async move {
        state.binary.get_or_init(|| locate()).await;
    });
}

fn normalize(message: &str) -> String {
    message
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim()
        .to_owned()
}

fn failure_notice(result: &RunResult, binary: &Path) -> String {
    let cause = result.exit_code.map_or_else(
        || "it did not start".to_owned(),
        |code| format!("it exited with code {code}"),
    );
    let first_line = result
        .stderr
        .as_deref()
        .and_then(|stderr| stderr.lines().map(str::trim).find(|line| !line.is_empty()))
        .map(|line| format!(" ({line})"))
        .unwrap_or_default();
    format!(
        "Comment checking is off for the rest of this session: {cause}{first_line}. Program: {}",
        binary.display()
    )
}

impl Extension for BuiltinCommentChecker {
    fn register(&self, api: &mut ExtensionApi) {
        if self.user_port_installed || !(self.enabled)(&api.cwd) {
            return;
        }
        let state = Arc::new(SessionState::default());
        // PERF-DIVERGENCE(pi-comment-checker src/index.ts): upstream looks the program up when an
        // edit result arrives; the builtin starts its one locate (and the first-use download) at
        // session start and again at each turn start until it ran, so the first edit result
        // usually finds it done. An edit result that arrives first awaits the same attempt.
        let start_state = Arc::clone(&state);
        let start_locate = Arc::clone(&self.locate);
        api.on(
            EventKind::SessionStart,
            Arc::new(move |event, _ctx| {
                if !matches!(&*event, ExtensionEvent::SessionStart(start) if start.sizes_only) {
                    prefetch(&start_state, &start_locate);
                }
                Box::pin(async { Ok(EventResult::None) })
            }),
        );
        let turn_state = Arc::clone(&state);
        let turn_locate = Arc::clone(&self.locate);
        api.on(
            EventKind::TurnStart,
            Arc::new(move |_event, _ctx| {
                lock(&turn_state.reported).clear();
                prefetch(&turn_state, &turn_locate);
                Box::pin(async { Ok(EventResult::None) })
            }),
        );
        let locate = Arc::clone(&self.locate);
        let run = Arc::clone(&self.run);
        api.on(
            EventKind::ToolResult,
            Arc::new(move |event, ctx| {
                let state = Arc::clone(&state);
                let locate = Arc::clone(&locate);
                let run = Arc::clone(&run);
                Box::pin(async move {
                    let ExtensionEvent::ToolResult(event) = event else {
                        return Ok(EventResult::None);
                    };
                    if state.failed.load(Ordering::SeqCst) {
                        return Ok(EventResult::None);
                    }
                    let session_id = ctx.session_manager.session_id().to_owned();
                    let cwd = ctx.cwd.to_string_lossy().into_owned();
                    // PERF-DIVERGENCE(pi-comment-checker src/index.ts): upstream starts the checker
                    // for every edited file on every tool result; a payload the checker already
                    // passed this session is skipped. The checker reads only its argv and stdin and
                    // the program is fixed for the session, so the same bytes pass again.
                    let pending: Vec<_> = {
                        let reported = lock(&state.reported);
                        let passed = lock(&state.passed);
                        extract_comment_check_requests(event)
                            .into_iter()
                            .map(|request| {
                                let input = to_hook_input(&request, &session_id, &cwd);
                                let digest = payload_digest(&input);
                                (ctx.cwd.join(&request.file_path), input, digest)
                            })
                            .filter(|(path, _, digest)| {
                                !reported.contains(path)
                                    && !digest
                                        .as_ref()
                                        .is_some_and(|digest| passed.contains(digest))
                            })
                            .collect()
                    };
                    if pending.is_empty() {
                        return Ok(EventResult::None);
                    }
                    if let Some(update) = ctx.update_tool_hook_status.as_ref() {
                        update(HOOK_STATUS);
                    }
                    let Some(binary) = state.binary.get_or_init(|| locate()).await.clone() else {
                        return Ok(EventResult::None);
                    };
                    let mut blocks = Vec::new();
                    // PERF-DIVERGENCE(pi-comment-checker src/index.ts): upstream awaits one checker
                    // run per file before starting the next; up to CHECK_CONCURRENCY runs are in
                    // flight and their results are read in file order, so the same blocks, the same
                    // failure notice and the same stop at the first failure come out. A run is
                    // skipped when its file was reported before its result is read.
                    let mut results = stream::iter(pending)
                        .map(|(path, input, digest)| {
                            let result = run(input, binary.clone());
                            async move { (path, digest, result.await) }
                        })
                        .buffered(CHECK_CONCURRENCY);
                    while let Some((path, digest, result)) = results.next().await {
                        if lock(&state.reported).contains(&path) {
                            continue;
                        }
                        if result.timed_out() {
                            continue;
                        }
                        match result.status {
                            RunStatus::Pass => {
                                if let Some(digest) = digest {
                                    lock(&state.passed).insert(digest);
                                }
                            }
                            RunStatus::Warning => {
                                let message = normalize(&result.message);
                                if !message.is_empty() {
                                    blocks.push(ToolContent::text(format!(
                                        "Comments added in {}:\n{message}",
                                        path.display()
                                    )));
                                    lock(&state.reported).insert(path);
                                }
                            }
                            RunStatus::Error | RunStatus::Missing => {
                                if !state.failed.swap(true, Ordering::SeqCst) {
                                    ctx.ui.notify(
                                        &failure_notice(&result, &binary),
                                        NotificationType::Warning,
                                    );
                                }
                                break;
                            }
                        }
                    }
                    if blocks.is_empty() {
                        return Ok(EventResult::None);
                    }
                    let mut content = event.content.clone();
                    content.extend(blocks);
                    Ok(EventResult::ToolResult(ToolResultEventResult {
                        content: Some(content),
                        details: None,
                        is_error: None,
                        usage: None,
                    }))
                })
            }),
        );
    }
}
