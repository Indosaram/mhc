//! The ulw-loop session hook (spec §3): steering reminder, automatic continuation of an open run,
//! the `ulw-loop` footer label, run-completion reports and `OMO_ULW_LOOP_STEER` directives.

use crate::footer::FooterAnimator;
use crate::plan_continuation::{has_continuable_work, plan_continuation_disabled};
use crate::plan_state::{
    PlanRead, is_active, is_complete, normalize_session_id, read_plan, session_dir, status_snapshot,
};
use crate::{log_info, log_warn};
use maho_ext_api::{
    CustomMessage, DeliverAs, EventKind, EventResult, Extension, ExtensionApi, ExtensionContext,
    ExtensionEvent, ExtensionHandler, ExtensionRuntime, FlagType, InputEventResult, InputSource,
    LifecycleApi, SendMessageOptions, ToolContent,
};
use maho_ultrawork::switches::component_disabled;
use maho_ultrawork::turn_outcome::{TurnPayload, check_turn_outcome};
use maho_ulw_loop::steer::directive::{self, Report};
use maho_ulw_loop::store::{LOCK_WAIT, SessionPaths};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

pub const CONTINUATION_TYPE: &str = "omo-senpi:ulw-continuation";
pub const DISABLE_FLAG: &str = "ulw-loop-disabled";
pub const LEGACY_DISABLE_FLAG: &str = "omo-senpi-ulw-loop-disabled";
pub const CONTINUATION_CAP: u32 = 10;
pub const IDLE_STOP: u32 = 3;
/// `eval` is here because in the default code mode `bash` only runs inside an eval cell, so an
/// `mhc ulw-loop` call comes back as an `eval` result.
const REFRESH_TOOLS: [&str; 5] = [
    "create_goal",
    "update_goal",
    "bash",
    "interactive_bash",
    "eval",
];
const EDIT_TOOLS: [&str; 3] = ["edit", "write", "apply_patch"];

/// The run as last read from disk.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunState {
    pub active: bool,
    pub snapshot: Option<String>,
}

/// True when a result of `tool` may have changed this session's ulw-loop state on disk.
pub fn refreshes_run_state(tool: &str) -> bool {
    REFRESH_TOOLS.contains(&tool)
}

impl RunState {
    pub fn from_read(read: &PlanRead) -> Self {
        match read {
            PlanRead::Plan(plan) => Self {
                active: is_active(plan),
                snapshot: Some(status_snapshot(plan)),
            },
            PlanRead::Missing | PlanRead::Invalid => Self::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndDecision {
    /// The cap of automatic continuations since the last user input is reached.
    SkipCap,
    /// Plan continuation owns this session's next turn.
    SkipPlanPrecedence,
    /// A decision waits for `agent_settled`.
    Pending,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoopSkip {
    NoPendingDecision,
    TurnOutcome,
    Inactive,
    Idle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettleDecision {
    Continue,
    Skip(LoopSkip),
}

struct PendingDecision {
    turn: TurnPayload,
    run: RunState,
}

#[derive(Default)]
struct LoopSessionState {
    consecutive: u32,
    idle: u32,
    snapshot: Option<String>,
    fingerprint: Option<u64>,
    edited: bool,
    pending: Option<PendingDecision>,
}

/// Continuation bookkeeping for every session of this process.
#[derive(Clone, Default)]
pub struct LoopEngine {
    sessions: Arc<Mutex<HashMap<String, LoopSessionState>>>,
}

impl LoopEngine {
    fn with<R>(&self, session: &str, apply: impl FnOnce(&mut LoopSessionState) -> R) -> R {
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        apply(sessions.entry(session.to_owned()).or_default())
    }

    /// A user message resets every per-session counter.
    pub fn on_user_input(&self, session: &str) {
        self.with(session, |state| *state = LoopSessionState::default());
    }

    /// Drops everything kept for `session` (on session shutdown).
    pub fn forget(&self, session: &str) {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(session);
    }

    /// True while any state is kept for `session`.
    pub fn tracks(&self, session: &str) -> bool {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(session)
    }

    /// True when the next `on_settled` would weigh progress, so a worktree fingerprint is worth
    /// computing: a decision is pending, its turn ended cleanly and the run is active.
    pub fn needs_fingerprint(&self, session: &str) -> bool {
        self.with(session, |state| {
            state.pending.as_ref().is_some_and(|pending| {
                pending.run.active && check_turn_outcome(&pending.turn).is_ok()
            })
        })
    }

    /// A successful edit happened in the current turn.
    pub fn note_edit(&self, session: &str) {
        self.with(session, |state| state.edited = true);
    }

    pub fn consecutive(&self, session: &str) -> u32 {
        self.with(session, |state| state.consecutive)
    }

    /// `agent_end`: decide whether a continuation may be considered once the session settles.
    pub fn on_agent_end(
        &self,
        session: &str,
        turn: TurnPayload,
        plan_precedence: bool,
        run: impl FnOnce() -> RunState,
    ) -> EndDecision {
        self.with(session, |state| state.pending = None);
        if self.consecutive(session) >= CONTINUATION_CAP {
            return EndDecision::SkipCap;
        }
        if plan_precedence {
            return EndDecision::SkipPlanPrecedence;
        }
        let run = run();
        self.with(session, |state| {
            state.pending = Some(PendingDecision { turn, run });
        });
        EndDecision::Pending
    }

    /// `agent_settled`: apply the stop rules to the pending decision.
    pub fn on_settled(&self, session: &str, fingerprint: Option<u64>) -> SettleDecision {
        self.with(session, |state| {
            let Some(pending) = state.pending.take() else {
                return SettleDecision::Skip(LoopSkip::NoPendingDecision);
            };
            if check_turn_outcome(&pending.turn).is_err() {
                return SettleDecision::Skip(LoopSkip::TurnOutcome);
            }
            if !pending.run.active {
                state.snapshot = None;
                state.idle = 0;
                return SettleDecision::Skip(LoopSkip::Inactive);
            }
            let snapshot_changed =
                state.snapshot.is_some() && state.snapshot != pending.run.snapshot;
            let tree_changed = matches!(
                (state.fingerprint, fingerprint),
                (Some(before), Some(after)) if before != after
            );
            let progress = snapshot_changed || state.edited || tree_changed;
            state.snapshot = pending.run.snapshot;
            state.fingerprint = fingerprint;
            state.edited = false;
            state.idle = if progress { 0 } else { state.idle + 1 };
            if state.idle >= IDLE_STOP {
                return SettleDecision::Skip(LoopSkip::Idle);
            }
            state.consecutive += 1;
            SettleDecision::Continue
        })
    }
}

/// Tracks plan `createdAt` ids and reports a run once when it turns complete in this process.
#[derive(Clone, Default)]
pub struct RunCompletion {
    seen: Arc<Mutex<RunSeen>>,
}

#[derive(Default)]
struct RunSeen {
    seen_without_plan: bool,
    runs: HashMap<String, (bool, bool)>,
}

impl RunCompletion {
    /// Offers `report` `ulw-loop:<createdAt>` when this read shows a run seen incomplete earlier in
    /// this process complete, and keeps offering it on later reads until `report` returns true (the
    /// lifecycle recorded it): a report that fails is retried, not lost.
    pub fn observe(&self, read: &PlanRead, report: impl FnOnce(&str) -> bool) {
        let Some(created) = self.unreported(read) else {
            return;
        };
        if report(&format!("ulw-loop:{created}")) {
            let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some((_, reported)) = seen.runs.get_mut(&created) {
                *reported = true;
            }
        }
    }

    /// The `createdAt` of a run this read shows complete after it was seen incomplete, until its
    /// completion is reported.
    fn unreported(&self, read: &PlanRead) -> Option<String> {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        let plan = match read {
            PlanRead::Plan(plan) => plan,
            PlanRead::Missing => {
                seen.seen_without_plan = true;
                return None;
            }
            PlanRead::Invalid => return None,
        };
        let created = plan.created_at.clone();
        if created.is_empty() {
            return None;
        }
        let complete = is_complete(plan);
        let seen_before = seen.seen_without_plan;
        let entry = seen
            .runs
            .entry(created.clone())
            .or_insert((seen_before && complete, false));
        let (open, reported) = entry;
        if !complete {
            *open = true;
            return None;
        }
        (*open && !*reported).then_some(created)
    }
}

/// The hidden continuation prompt.
pub fn continuation_text() -> String {
    "This session's ulw-loop run still has unfinished stories. Run `mhc ulw-loop status --json` in this working directory to see them, then keep advancing them in this turn. Stop only when the run is complete or you reach a checkpoint.".to_owned()
}

/// The block appended to a user steer while a run is open.
pub fn steering_reminder() -> String {
    "<omo-senpi-ulw-loop>\nA ulw-loop run is open in this directory. Its CLI status and ledger are the source of truth; fold this message into that run instead of starting separate work.\n</omo-senpi-ulw-loop>".to_owned()
}

fn shorten(text: &str) -> String {
    const LIMIT: usize = 120;
    if text.chars().count() <= LIMIT {
        return text.to_owned();
    }
    let head: String = text.chars().take(LIMIT).collect();
    format!("{head}…")
}

fn directive_block(lines: &[String]) -> String {
    format!(
        "<omo-senpi-ulw-loop>\nSteering directives in this message, as applied to this session's ulw-loop plan (`mhc ulw-loop status --json` shows the plan now):\n{}\n</omo-senpi-ulw-loop>",
        lines.join("\n")
    )
}

/// The note appended to a prompt after its steering directives were applied, one line per
/// directive: applied, already applied earlier, or not applied with the reasons.
pub fn directive_note(reports: &[Report]) -> String {
    let lines: Vec<String> = reports
        .iter()
        .map(|report| {
            let text = shorten(&report.directive_text);
            match (report.accepted, report.deduped) {
                (true, true) => format!("- {text}: already applied earlier; nothing changed."),
                (true, false) => format!("- {text}: applied."),
                (false, _) => format!(
                    "- {text}: not applied ({}).",
                    report.rejected_reasons.join("; ")
                ),
            }
        })
        .collect();
    directive_block(&lines)
}

/// The note appended when a prompt's steering directives could not be applied at all.
pub fn directive_failure_note(reason: &str) -> String {
    directive_block(&[format!(
        "- none of them were applied: {reason}. The plan is unchanged."
    )])
}

type Fingerprint = Arc<dyn Fn(&Path) -> Option<u64> + Send + Sync>;

/// Hash of `git status --porcelain=v1 -z` plus `git diff --stat`; `None` when git fails.
pub fn git_fingerprint(cwd: &Path) -> Option<u64> {
    let run = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(cwd)
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .ok()?;
        output.status.success().then_some(output.stdout)
    };
    let mut bytes = run(&["status", "--porcelain=v1", "-z"])?;
    bytes.extend(run(&["diff", "--stat"])?);
    Some(bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    }))
}

#[derive(Clone, Default)]
struct StateCache {
    stamp: Option<(Option<SystemTime>, Option<SystemTime>)>,
    run: RunState,
}

#[derive(Clone, Default)]
struct GoalCache {
    key: Option<(PathBuf, Option<SystemTime>, u64)>,
    active: bool,
}

/// The ulw-loop session hook (factory `ulw-loop`).
#[derive(Clone)]
pub struct UlwLoopExtension {
    engine: LoopEngine,
    completion: RunCompletion,
    footer: FooterAnimator,
    cache: Arc<Mutex<StateCache>>,
    goal: Arc<Mutex<GoalCache>>,
    fingerprint: Fingerprint,
}

impl Default for UlwLoopExtension {
    fn default() -> Self {
        Self {
            engine: LoopEngine::default(),
            completion: RunCompletion::default(),
            footer: FooterAnimator::default(),
            cache: Arc::default(),
            goal: Arc::default(),
            fingerprint: Arc::new(git_fingerprint),
        }
    }
}

fn session_of(ctx: &ExtensionContext) -> String {
    ctx.session_manager.session_id().to_owned()
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
}

impl UlwLoopExtension {
    /// Replaces the worktree fingerprint source.
    #[must_use]
    pub fn with_fingerprint(mut self, fingerprint: Fingerprint) -> Self {
        self.fingerprint = fingerprint;
        self
    }

    pub fn engine(&self) -> &LoopEngine {
        &self.engine
    }

    fn read(&self, ctx: &ExtensionContext, lifecycle: &dyn LifecycleApi) -> RunState {
        let session = session_of(ctx);
        let Some(dir) = session_dir(&ctx.cwd, &session) else {
            return RunState::default();
        };
        let read = read_plan(&ctx.cwd, &session);
        self.completion
            .observe(&read, |run_id| match lifecycle.mark_run_completed(run_id) {
                Ok(()) => true,
                Err(error) => {
                    log_warn(
                        ctx,
                        &format!("ulw-loop: could not report {run_id} as completed: {error:?}"),
                    );
                    false
                }
            });
        let run = RunState::from_read(&read);
        let stamp = (
            modified(&dir.join("goals.json")),
            modified(&dir.join("revisions")),
        );
        *self.cache.lock().unwrap_or_else(PoisonError::into_inner) = StateCache {
            stamp: Some(stamp),
            run: run.clone(),
        };
        run
    }

    fn refresh_after_tool(&self, ctx: &ExtensionContext, lifecycle: &dyn LifecycleApi) -> RunState {
        let Some(dir) = session_dir(&ctx.cwd, &session_of(ctx)) else {
            return RunState::default();
        };
        let stamp = (
            modified(&dir.join("goals.json")),
            modified(&dir.join("revisions")),
        );
        if stamp == (None, None) {
            return self.cached_run();
        }
        let cached = self
            .cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if cached.stamp == Some(stamp) {
            return cached.run;
        }
        self.read(ctx, lifecycle)
    }

    fn cached_run(&self) -> RunState {
        self.cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .run
            .clone()
    }

    fn driver_goal_active(&self, ctx: &ExtensionContext) -> bool {
        let path = ctx.goal_store_file.clone().unwrap_or_else(|| {
            maho_ext_goal::persistence::goal_file_path(
                &maho_ext_goal::store_ref::context_goal_store_ref(ctx),
            )
        });
        let meta = std::fs::metadata(&path).ok();
        let key = (
            path.clone(),
            meta.as_ref().and_then(|meta| meta.modified().ok()),
            meta.as_ref().map_or(0, std::fs::Metadata::len),
        );
        let mut cache = self.goal.lock().unwrap_or_else(PoisonError::into_inner);
        if cache.key.as_ref() == Some(&key) {
            return cache.active;
        }
        let active = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| maho_ext_goal::persistence::parse_goal_file(&raw, false).ok())
            .and_then(|file| file.goal)
            .is_some_and(|goal| goal.status == maho_ext_goal::GoalStatus::Active);
        *cache = GoalCache {
            key: Some(key),
            active,
        };
        active
    }

    fn update_footer(&self, ctx: &ExtensionContext, run: &RunState) {
        let show = ctx.has_ui && run.active && self.driver_goal_active(ctx);
        self.footer.update(&ctx.ui, show);
    }

    fn stop(&self, ctx: &ExtensionContext) {
        self.footer.update(&ctx.ui, false);
        *self.cache.lock().unwrap_or_else(PoisonError::into_inner) = StateCache::default();
        *self.goal.lock().unwrap_or_else(PoisonError::into_inner) = GoalCache::default();
    }

    /// The rewritten user input, if any: steering directives are applied to the session's plan in
    /// process and the outcome is noted, and a steer sent while a turn runs gets the reminder when
    /// the run is open. The second value is a warning to log when directives could not be applied.
    /// It blocks on the plan's state lock; the input hook runs it on the blocking pool.
    pub fn transform_user_input(
        &self,
        cwd: &Path,
        session: &str,
        text: &str,
        streaming: bool,
    ) -> (Option<String>, Option<String>) {
        let mut transformed = text.to_owned();
        let (note, warning) = apply_directives(cwd, session, text);
        if let Some(note) = note {
            transformed = format!("{transformed}\n\n{note}");
        }
        let run_open = matches!(read_plan(cwd, session), PlanRead::Plan(plan) if is_active(&plan));
        if streaming && run_open {
            transformed = format!("{transformed}\n\n{}", steering_reminder());
        }
        ((transformed != text).then_some(transformed), warning)
    }
}

/// True when plan continuation takes this session's next turn, so ulw-loop stays out of its way:
/// plan continuation is switched on and has continuable work for the session.
pub fn yields_to_plan_continuation(runtime: &ExtensionRuntime, cwd: &Path, session: &str) -> bool {
    !plan_continuation_disabled(runtime) && has_continuable_work(cwd, session)
}

/// Applies the steering directives of `text` to the plan of `session` under `cwd`. Returns the
/// note for the prompt (none when the text holds no directive) and a warning to log when nothing
/// could be applied.
fn apply_directives(cwd: &Path, session: &str, text: &str) -> (Option<String>, Option<String>) {
    let Some(sid) = normalize_session_id(session) else {
        let found = directive::scan(text);
        if found.directives.is_empty() && found.malformed.is_empty() {
            return (None, None);
        }
        let reason = "this session has no id a ulw-loop plan can belong to";
        return (
            Some(directive_failure_note(reason)),
            Some(format!(
                "ulw-loop: steering directives were not applied: {reason}"
            )),
        );
    };
    match directive::apply_prompt(&SessionPaths::new(cwd, &sid), text, LOCK_WAIT) {
        Ok(reports) if reports.is_empty() => (None, None),
        Ok(reports) => (Some(directive_note(&reports)), None),
        Err(error) => (
            Some(directive_failure_note(&format!(
                "{} ({})",
                error.message, error.code
            ))),
            Some(format!(
                "ulw-loop: steering directives for session {session} were not applied: {error}"
            )),
        ),
    }
}

impl Extension for UlwLoopExtension {
    fn register(&self, api: &mut ExtensionApi) {
        api.register_flag(
            DISABLE_FLAG,
            FlagType::Boolean {
                default: Some(false),
            },
            Some("Stop continuing open ulw-loop runs automatically".into()),
        );
        let runtime = api.runtime.clone();
        let off =
            Arc::new(move || component_disabled(&runtime, &[DISABLE_FLAG, LEGACY_DISABLE_FLAG]));
        if off() {
            return;
        }
        crate::evidence::register(api);
        let lifecycle: Arc<dyn LifecycleApi> = Arc::new(api.lifecycle());
        let sender = crate::sender(api);

        let (this, disabled, life) = (self.clone(), Arc::clone(&off), Arc::clone(&lifecycle));
        let on_start: ExtensionHandler = Arc::new(move |_event, ctx| {
            let (this, disabled, life) = (this.clone(), Arc::clone(&disabled), Arc::clone(&life));
            Box::pin(async move {
                if !disabled() {
                    let run = this.read(ctx, life.as_ref());
                    this.update_footer(ctx, &run);
                }
                Ok(EventResult::None)
            })
        });
        api.on(EventKind::SessionStart, on_start);

        let (this, disabled, life) = (self.clone(), Arc::clone(&off), Arc::clone(&lifecycle));
        let on_tool_result: ExtensionHandler = Arc::new(move |event, ctx| {
            let (this, disabled, life) = (this.clone(), Arc::clone(&disabled), Arc::clone(&life));
            Box::pin(async move {
                let ExtensionEvent::ToolResult(result) = event else {
                    return Ok(EventResult::None);
                };
                if disabled() {
                    return Ok(EventResult::None);
                }
                let tool = result.tool_name.as_str();
                if EDIT_TOOLS.contains(&tool) && !result.is_error {
                    this.engine.note_edit(&session_of(ctx));
                }
                if refreshes_run_state(tool) {
                    let run = this.refresh_after_tool(ctx, life.as_ref());
                    this.update_footer(ctx, &run);
                }
                Ok(EventResult::None)
            })
        });
        api.on(EventKind::ToolResult, on_tool_result);

        let (this, disabled) = (self.clone(), Arc::clone(&off));
        let on_input: ExtensionHandler = Arc::new(move |event, ctx| {
            let (this, disabled) = (this.clone(), Arc::clone(&disabled));
            Box::pin(async move {
                let ExtensionEvent::Input(input) = event else {
                    return Ok(EventResult::None);
                };
                if input.source == InputSource::Extension || disabled() {
                    return Ok(EventResult::Input(InputEventResult::Continue));
                }
                let session = session_of(ctx);
                this.engine.on_user_input(&session);
                *this.cache.lock().unwrap_or_else(PoisonError::into_inner) = StateCache::default();
                let (worker, cwd, text) = (this.clone(), ctx.cwd.clone(), input.text.clone());
                let streaming = input.streaming_behavior.is_some();
                let session_id = session.clone();
                let transformed = tokio::task::spawn_blocking(move || {
                    worker.transform_user_input(&cwd, &session_id, &text, streaming)
                })
                .await;
                let (text, warning) = match transformed {
                    Ok(result) => result,
                    Err(error) => (
                        None,
                        Some(format!(
                            "ulw-loop: reading the prompt of session {session} failed: {error}"
                        )),
                    ),
                };
                if let Some(warning) = warning {
                    log_warn(ctx, &warning);
                }
                Ok(EventResult::Input(match text {
                    Some(text) => InputEventResult::Transform {
                        text,
                        images: input.images.clone(),
                    },
                    None => InputEventResult::Continue,
                }))
            })
        });
        api.on(EventKind::Input, on_input);

        let (this, disabled, life) = (self.clone(), Arc::clone(&off), Arc::clone(&lifecycle));
        let runtime = api.runtime.clone();
        let on_end: ExtensionHandler = Arc::new(move |event, ctx| {
            let (this, disabled, life, runtime) = (
                this.clone(),
                Arc::clone(&disabled),
                Arc::clone(&life),
                runtime.clone(),
            );
            Box::pin(async move {
                let ExtensionEvent::AgentEnd {
                    messages,
                    aborted,
                    will_retry,
                    ..
                } = event
                else {
                    return Ok(EventResult::None);
                };
                if disabled() {
                    return Ok(EventResult::None);
                }
                let session = session_of(ctx);
                let turn = TurnPayload::from_agent_end(messages, *aborted, *will_retry);
                let precedence = yields_to_plan_continuation(&runtime, &ctx.cwd, &session);
                let decision = this.engine.on_agent_end(&session, turn, precedence, || {
                    let run = this.read(ctx, life.as_ref());
                    this.update_footer(ctx, &run);
                    run
                });
                match decision {
                    EndDecision::SkipCap => {
                        log_info(ctx, "ulw-loop continuation skipped: cap reached")
                    }
                    EndDecision::SkipPlanPrecedence => {
                        log_info(
                            ctx,
                            "ulw-loop continuation skipped: plan continuation owns the turn",
                        );
                    }
                    EndDecision::Pending => {}
                }
                Ok(EventResult::None)
            })
        });
        api.on(EventKind::AgentEnd, on_end);

        let (this, disabled) = (self.clone(), Arc::clone(&off));
        let on_settled: ExtensionHandler = Arc::new(move |event, ctx| {
            let (this, disabled, sender) =
                (this.clone(), Arc::clone(&disabled), Arc::clone(&sender));
            Box::pin(async move {
                if !matches!(event, ExtensionEvent::AgentSettled { .. }) || disabled() {
                    return Ok(EventResult::None);
                }
                let session = session_of(ctx);
                let fingerprint = if this.engine.needs_fingerprint(&session) {
                    let (fingerprint, cwd) = (Arc::clone(&this.fingerprint), ctx.cwd.clone());
                    match tokio::task::spawn_blocking(move || fingerprint(&cwd)).await {
                        Ok(value) => value,
                        Err(error) => {
                            log_warn(
                                ctx,
                                &format!("ulw-loop: worktree fingerprint failed: {error}"),
                            );
                            None
                        }
                    }
                } else {
                    None
                };
                match this.engine.on_settled(&session, fingerprint) {
                    SettleDecision::Skip(reason) => {
                        log_info(ctx, &format!("ulw-loop continuation skipped: {reason:?}"));
                    }
                    SettleDecision::Continue => {
                        let sent = sender.send_message(
                            CustomMessage {
                                custom_type: CONTINUATION_TYPE.into(),
                                content: vec![ToolContent::text(continuation_text())],
                                display: false,
                                details: None,
                            },
                            SendMessageOptions {
                                trigger_turn: true,
                                deliver_as: Some(DeliverAs::FollowUp),
                            },
                        );
                        if let Err(error) = sent {
                            log_warn(
                                ctx,
                                &format!(
                                    "ulw-loop continuation for session {session} was not delivered: {error:?}"
                                ),
                            );
                        }
                    }
                }
                Ok(EventResult::None)
            })
        });
        api.on(EventKind::AgentSettled, on_settled);

        let this = self.clone();
        let on_leave: ExtensionHandler = Arc::new(move |_event, ctx| {
            let this = this.clone();
            Box::pin(async move {
                this.stop(ctx);
                this.engine.forget(&session_of(ctx));
                Ok(EventResult::None)
            })
        });
        api.on(EventKind::SessionBeforeSwitch, Arc::clone(&on_leave));
        api.on(EventKind::SessionShutdown, on_leave);
    }
}
