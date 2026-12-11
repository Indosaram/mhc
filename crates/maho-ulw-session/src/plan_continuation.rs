//! ulw-execute plan continuation over `.omo/boulder.json` (spec §4).
//!
//! When a session's plan still has open checkboxes after a clean turn, a hidden follow-up turn is
//! started so the work keeps going without the user saying "continue".

use crate::boulder::{
    BOULDER_PATH, BoulderRead, Work, is_continuable, read_work, session_key, work_checklist,
};
use crate::checklist::Checklist;
use crate::log_info;
use maho_ext_api::{
    CustomMessage, DeliverAs, EventKind, EventResult, Extension, ExtensionApi, ExtensionContext,
    ExtensionEvent, ExtensionHandler, ExtensionRuntime, FlagType, InputEventResult, InputSource,
    LifecycleApi, SendMessageOptions, ToolContent,
};
use maho_ultrawork::switches::component_disabled;
use maho_ultrawork::turn_outcome::{TurnPayload, check_turn_outcome};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

pub const CONTINUATION_TYPE: &str = "omo-senpi:ulw-execute-continuation";
pub const DISABLE_FLAG: &str = "ulw-execute-continuation-disabled";
pub const LEGACY_DISABLE_FLAGS: [&str; 2] = [
    "omo-senpi-ulw-execute-continuation-disabled",
    "omo-senpi-start-work-continuation-disabled",
];
pub const CONTINUATION_CAP: u32 = 10;
pub const SAME_STATE_RETRIES: u32 = 2;
const LEDGER_PATH: &str = ".omo/ulw-execute/ledger.jsonl";

/// Why a settle did not continue the plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanSkip {
    TurnOutcome,
    Cap,
    NoSession,
    NothingContinuable,
    RetryBudgetSpent,
}

impl PlanSkip {
    pub fn token(self) -> &'static str {
        match self {
            Self::TurnOutcome => "turn-not-clean",
            Self::Cap => "continuation-cap",
            Self::NoSession => "no-session-id",
            Self::NothingContinuable => "no-open-plan",
            Self::RetryBudgetSpent => "unchanged-plan-retries-spent",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlanDecision {
    Continue(String),
    Skip(PlanSkip),
}

#[derive(Default)]
struct PlanSessionState {
    consecutive: u32,
    last_signature: Option<String>,
    retries: u32,
    turn: Option<TurnPayload>,
}

#[derive(Default)]
struct WorkSeen {
    open: bool,
    reported: bool,
}

/// Per-process plan continuation state, keyed by session id (works are tracked per session too, so
/// [`PlanContinuation::forget`] frees everything a session left behind).
#[derive(Clone, Default)]
pub struct PlanContinuation {
    sessions: Arc<Mutex<HashMap<String, PlanSessionState>>>,
    works: Arc<Mutex<HashMap<String, HashMap<String, WorkSeen>>>>,
}

/// True when plan continuation is switched off on `runtime`: its own flag, a legacy alias, or the
/// global switch. The ulw-loop hook only yields to plan continuation while this is false.
pub fn plan_continuation_disabled(runtime: &ExtensionRuntime) -> bool {
    let mut flags = vec![DISABLE_FLAG];
    flags.extend(LEGACY_DISABLE_FLAGS);
    component_disabled(runtime, &flags)
}

/// The open work of `session_id` under `cwd`, with its checklist, when it can be continued.
pub fn continuable_work(cwd: &Path, session_id: &str) -> Option<(Work, Checklist)> {
    if session_id.is_empty() {
        return None;
    }
    match read_work(cwd, session_id) {
        BoulderRead::Work(work) => {
            let checklist = work_checklist(cwd, &work);
            is_continuable(&work, &checklist).then_some((work, checklist))
        }
        BoulderRead::NoState | BoulderRead::NoWork => None,
    }
}

/// True when plan continuation would act for this session (it takes precedence over ulw-loop).
pub fn has_continuable_work(cwd: &Path, session_id: &str) -> bool {
    continuable_work(cwd, session_id).is_some()
}

/// The hidden continuation prompt.
pub fn continuation_text(
    work: &Work,
    checklist: &Checklist,
    cwd: &Path,
    session_id: &str,
) -> String {
    let plan = crate::boulder::plan_path(cwd, work);
    let next = match (&checklist.next, checklist.next_is_final_wave) {
        (Some(row), false) => format!("Next open row: {row}"),
        (Some(row), true) => {
            format!("Only the final verification section is left; its next open row: {row}")
        }
        (None, _) => "Only the final verification section is left.".to_owned(),
    };
    let worktree = work.worktree_path.as_deref().map_or(String::new(), |path| {
        format!("Worktree: {path} (do all of the work there)\n")
    });
    format!(
        "<omo-senpi-ulw-execute-continuation>\n\
This turn was started automatically: the ulw-execute plan of this session still has open checkboxes, so carry on without asking the user to confirm.\n\
Plan: {name} ({plan})\n\
State file: {BOULDER_PATH}\n\
Progress: {remaining} of {total} rows still open ({completed} checked)\n\
{next}\n\
Ledger: {LEDGER_PATH}\n\
Session key: {key}\n\
{worktree}\
Work on that row now (or on the final verification section once nothing else is open). Check a row off only after verifying it, record each verified row in the ledger, and keep the delivery mode chosen when the work started (--make-pr or --ship).\n\
</omo-senpi-ulw-execute-continuation>",
        name = work.plan_name,
        plan = plan.display(),
        completed = checklist.completed,
        total = checklist.total,
        remaining = checklist.remaining,
        key = session_key(session_id),
    )
}

/// The block appended to a user steer while a plan is open.
pub fn steering_reminder() -> String {
    format!(
        "<omo-senpi-ulw-execute>\nA ulw-execute plan is still open in this directory; {BOULDER_PATH} and the plan file show what remains. Until every top-level row of that plan is checked, it comes before unrelated work.\n</omo-senpi-ulw-execute>"
    )
}

impl PlanContinuation {
    fn with_session<R>(&self, session: &str, apply: impl FnOnce(&mut PlanSessionState) -> R) -> R {
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        apply(sessions.entry(session.to_owned()).or_default())
    }

    /// A user message resets the session's continuation counters.
    pub fn on_user_input(&self, session: &str) {
        self.with_session(session, |state| {
            state.consecutive = 0;
            state.last_signature = None;
            state.retries = 0;
        });
    }

    /// Records the finished turn (from `agent_end`).
    pub fn record_turn(&self, session: &str, turn: TurnPayload) {
        self.with_session(session, |state| state.turn = Some(turn));
    }

    /// Decides whether the settled turn is followed by a plan continuation.
    pub fn on_settled(&self, cwd: &Path, session: &str) -> PlanDecision {
        let turn = self.with_session(session, |state| state.turn.take());
        if turn
            .as_ref()
            .is_none_or(|turn| check_turn_outcome(turn).is_err())
        {
            return PlanDecision::Skip(PlanSkip::TurnOutcome);
        }
        if self.with_session(session, |state| state.consecutive) >= CONTINUATION_CAP {
            return PlanDecision::Skip(PlanSkip::Cap);
        }
        if session.is_empty() {
            return PlanDecision::Skip(PlanSkip::NoSession);
        }
        let Some((work, checklist)) = continuable_work(cwd, session) else {
            self.with_session(session, |state| {
                state.last_signature = None;
                state.retries = 0;
            });
            return PlanDecision::Skip(PlanSkip::NothingContinuable);
        };
        let stamp = work
            .updated_at
            .as_deref()
            .or(work.started_at.as_deref())
            .unwrap_or("");
        let signature = format!(
            "{}:{stamp}:{}/{}",
            work.work_id, checklist.completed, checklist.total
        );
        let allowed = self.with_session(session, |state| {
            if state.last_signature.as_deref() == Some(signature.as_str()) {
                if state.retries >= SAME_STATE_RETRIES {
                    return false;
                }
                state.retries += 1;
            } else {
                state.last_signature = Some(signature);
                state.retries = 0;
            }
            state.consecutive += 1;
            true
        });
        if !allowed {
            return PlanDecision::Skip(PlanSkip::RetryBudgetSpent);
        }
        PlanDecision::Continue(continuation_text(&work, &checklist, cwd, session))
    }

    /// Drops everything kept for `session` (on session shutdown).
    pub fn forget(&self, session: &str) {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(session);
        self.works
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
            || self
                .works
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains_key(session)
    }

    /// Returns the run id to report when this session's work just turned `completed`.
    pub fn observe_completion(&self, cwd: &Path, session: &str) -> Option<String> {
        let BoulderRead::Work(work) = read_work(cwd, session) else {
            return None;
        };
        let mut all = self.works.lock().unwrap_or_else(PoisonError::into_inner);
        let works = all.entry(session.to_owned()).or_default();
        let first_sight = !works.contains_key(&work.work_id);
        let seen = works.entry(work.work_id.clone()).or_default();
        match work.status.as_deref() {
            Some("active" | "paused") => {
                seen.open = true;
                None
            }
            Some("completed") if !first_sight && seen.open && !seen.reported => {
                seen.reported = true;
                Some(format!("ulw-execute:{}", work.work_id))
            }
            _ => None,
        }
    }
}

/// The plan continuation hook (factory `ulw-execute-continuation`).
#[derive(Clone, Default)]
pub struct PlanContinuationExtension {
    state: PlanContinuation,
}

impl PlanContinuationExtension {
    pub fn state(&self) -> &PlanContinuation {
        &self.state
    }
}

fn session_of(ctx: &ExtensionContext) -> String {
    ctx.session_manager.session_id().to_owned()
}

fn report_completion(lifecycle: &dyn LifecycleApi, ctx: &ExtensionContext, run_id: Option<String>) {
    if let Some(run_id) = run_id
        && let Err(error) = lifecycle.mark_run_completed(&run_id)
    {
        crate::log_warn(
            ctx,
            &format!("ulw-execute: could not report {run_id} as completed: {error:?}"),
        );
    }
}

impl Extension for PlanContinuationExtension {
    fn register(&self, api: &mut ExtensionApi) {
        api.register_flag(
            DISABLE_FLAG,
            FlagType::Boolean {
                default: Some(false),
            },
            Some("Stop continuing open ulw-execute plans automatically".into()),
        );
        let runtime = api.runtime.clone();
        let off = Arc::new(move || plan_continuation_disabled(&runtime));
        if off() {
            return;
        }
        let lifecycle: Arc<dyn LifecycleApi> = Arc::new(api.lifecycle());

        let (state, disabled, life) =
            (self.state.clone(), Arc::clone(&off), Arc::clone(&lifecycle));
        let on_input: ExtensionHandler = Arc::new(move |event, ctx| {
            let (state, disabled, life) = (state.clone(), Arc::clone(&disabled), Arc::clone(&life));
            Box::pin(async move {
                let ExtensionEvent::Input(input) = event else {
                    return Ok(EventResult::None);
                };
                if input.source == InputSource::Extension || disabled() {
                    return Ok(EventResult::Input(InputEventResult::Continue));
                }
                let session = session_of(ctx);
                state.on_user_input(&session);
                report_completion(
                    life.as_ref(),
                    ctx,
                    state.observe_completion(&ctx.cwd, &session),
                );
                if input.streaming_behavior.is_some() && has_continuable_work(&ctx.cwd, &session) {
                    return Ok(EventResult::Input(InputEventResult::Transform {
                        text: format!("{}\n\n{}", input.text, steering_reminder()),
                        images: input.images.clone(),
                    }));
                }
                Ok(EventResult::Input(InputEventResult::Continue))
            })
        });
        api.on(EventKind::Input, on_input);

        let state = self.state.clone();
        let on_end: ExtensionHandler = Arc::new(move |event, ctx| {
            let state = state.clone();
            Box::pin(async move {
                if let ExtensionEvent::AgentEnd {
                    messages,
                    aborted,
                    will_retry,
                    ..
                } = event
                {
                    let turn = TurnPayload::from_agent_end(messages, *aborted, *will_retry);
                    state.record_turn(&session_of(ctx), turn);
                }
                Ok(EventResult::None)
            })
        });
        api.on(EventKind::AgentEnd, on_end);

        let (state, disabled, life) = (self.state.clone(), off, lifecycle);
        let sender = crate::sender(api);
        let on_settled: ExtensionHandler = Arc::new(move |event, ctx| {
            let (state, disabled, life, sender) = (
                state.clone(),
                Arc::clone(&disabled),
                Arc::clone(&life),
                Arc::clone(&sender),
            );
            Box::pin(async move {
                if !matches!(event, ExtensionEvent::AgentSettled) || disabled() {
                    return Ok(EventResult::None);
                }
                let session = session_of(ctx);
                report_completion(
                    life.as_ref(),
                    ctx,
                    state.observe_completion(&ctx.cwd, &session),
                );
                match state.on_settled(&ctx.cwd, &session) {
                    PlanDecision::Skip(reason) => {
                        log_info(
                            ctx,
                            &format!("ulw-execute continuation skipped: {}", reason.token()),
                        );
                    }
                    PlanDecision::Continue(text) => {
                        let sent = sender.send_message(
                            CustomMessage {
                                custom_type: CONTINUATION_TYPE.into(),
                                content: vec![ToolContent::text(text)],
                                display: false,
                                details: None,
                            },
                            SendMessageOptions {
                                trigger_turn: true,
                                deliver_as: Some(DeliverAs::FollowUp),
                            },
                        );
                        if let Err(error) = sent {
                            crate::log_warn(
                                ctx,
                                &format!(
                                    "ulw-execute continuation for session {session} was not delivered: {error:?}"
                                ),
                            );
                        }
                    }
                }
                Ok(EventResult::None)
            })
        });
        api.on(EventKind::AgentSettled, on_settled);

        let state = self.state.clone();
        let on_shutdown: ExtensionHandler = Arc::new(move |_event, ctx| {
            let state = state.clone();
            Box::pin(async move {
                state.forget(&session_of(ctx));
                Ok(EventResult::None)
            })
        });
        api.on(EventKind::SessionShutdown, on_shutdown);
    }
}
