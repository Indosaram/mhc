//! The tour's per-process run: welcome, forced bootstrap, first-prompt context, background
//! history, and completion tracking (spec §4.4–§4.7).

use maho_ext_api::{CustomMessage, DeliverAs, SendMessageOptions, ToolContent};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use super::scan::{ScanOptions, scan};
use super::state::{Claim, Snapshot, TourState};
use super::text;

/// Sends a hidden custom message into the session.
pub type MessageSink =
    Arc<dyn Fn(CustomMessage, SendMessageOptions) -> Result<(), String> + Send + Sync>;

/// Answers whether the current branch already holds the tour's context message. Asked lazily: a
/// prompt that cannot add the context never reads the branch.
pub type BranchHasContext<'a> = dyn Fn() -> bool + 'a;

/// Shows (`Some`) or clears (`None`) the welcome widget.
pub trait Welcome {
    fn show(&self, line: Option<&str>);
}

/// What the session looks like to the tour.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Environment {
    /// Has a UI, is an interactive session, and the disable flag is off.
    pub eligible: bool,
    /// Runs in the terminal UI.
    pub tui: bool,
    /// `--onboard` was given.
    pub onboard_flag: bool,
}

/// How the background history scan reads.
#[derive(Clone)]
pub struct HistorySettings {
    pub budget: Duration,
    pub sessions: usize,
    pub window_days: u32,
}

impl Default for HistorySettings {
    fn default() -> Self {
        Self {
            budget: Duration::from_secs(8),
            sessions: 10,
            window_days: 21,
        }
    }
}

/// Everything a tour needs that does not change during the process.
#[derive(Clone)]
pub struct TourConfig {
    pub state: TourState,
    pub skills_root: PathBuf,
    /// The scan template; the history scan narrows it.
    pub scan: ScanOptions,
    pub history: HistorySettings,
}

#[derive(Clone, Debug)]
struct Pending {
    session_id: String,
    claim: Option<Claim>,
    active: bool,
    unusable: Option<bool>,
}

#[derive(Debug, Default)]
struct Process {
    forced_consumed: bool,
    finished: bool,
    history_started: bool,
    pending: Option<Pending>,
}

/// One process's tour.
pub struct Tour {
    pub config: TourConfig,
    process: Mutex<Process>,
}

fn hidden(custom_type: &str, text: String) -> CustomMessage {
    CustomMessage {
        custom_type: custom_type.to_owned(),
        content: vec![ToolContent::text(text)],
        display: false,
        details: None,
    }
}

/// Whether an `agent_end` left no usable reply: aborted, no assistant message, a last assistant
/// message that errored, was aborted or refused, or a final tool result that is an abort error.
/// `messages` are the turn's messages as JSON.
pub fn unusable_end(messages: &[Value], aborted: bool) -> bool {
    if aborted {
        return true;
    }
    let Some(assistant) = messages
        .iter()
        .rev()
        .find(|message| message.get("role").and_then(Value::as_str) == Some("assistant"))
    else {
        return true;
    };
    if matches!(
        assistant.get("stopReason").and_then(Value::as_str),
        Some("error" | "aborted")
    ) {
        return true;
    }
    if matches!(
        assistant
            .pointer("/stopDetails/type")
            .and_then(Value::as_str),
        Some("refusal" | "sensitive")
    ) {
        return true;
    }
    messages.last().is_some_and(|last| {
        last.get("role").and_then(Value::as_str) == Some("toolResult")
            && last.get("isError").and_then(Value::as_bool) == Some(true)
            && last
                .get("content")
                .and_then(Value::as_array)
                .is_some_and(|blocks| {
                    blocks.iter().any(|block| {
                        block
                            .get("text")
                            .and_then(Value::as_str)
                            .is_some_and(|text| text.to_ascii_lowercase().contains("abort"))
                    })
                })
    })
}

impl Tour {
    pub fn new(config: TourConfig) -> Self {
        Self {
            config,
            process: Mutex::default(),
        }
    }

    fn process(&self) -> MutexGuard<'_, Process> {
        self.process.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn forced(process: &Process, env: Environment) -> bool {
        env.onboard_flag && !process.forced_consumed
    }

    /// A tour run is waiting for (or in) its turn in this process.
    pub fn has_pending_run(&self) -> bool {
        self.process().pending.is_some()
    }

    /// Session start with reason `startup` (§4.5).
    ///
    /// # Errors
    /// The bootstrap message could not be sent (after the run was released again).
    pub fn session_start(
        &self,
        env: Environment,
        session_id: &str,
        welcome: &dyn Welcome,
        sink: &MessageSink,
    ) -> Result<(), String> {
        if !env.eligible || !env.tui {
            return Ok(());
        }
        {
            let mut process = self.process();
            if !Self::forced(&process, env) {
                if self.config.state.shows_welcome() {
                    welcome.show(Some(&text::welcome_line()));
                }
                return Ok(());
            }
            if process.pending.is_some() {
                return Ok(());
            }
            let claim = if process.finished {
                None
            } else {
                self.config.state.claim().ok().flatten()
            };
            process.forced_consumed = true;
            process.pending = Some(Pending {
                session_id: session_id.to_owned(),
                claim,
                active: false,
                unusable: None,
            });
        }
        welcome.show(None);
        let message = hidden(
            text::BOOTSTRAP_TYPE,
            text::bootstrap_text(&self.config.skills_root),
        );
        let options = SendMessageOptions {
            trigger_turn: true,
            deliver_as: Some(DeliverAs::FollowUp),
        };
        if let Err(error) = sink(message, options) {
            self.release(session_id, env, welcome)?;
            return Err(error);
        }
        Ok(())
    }

    /// `before_agent_start` (§4.6); returns the context message to add. The history scan does
    /// not start here: it waits for the person's consent ([`Tour::history_consented`]).
    /// `branch_has_context` is called at most once, and only when its answer decides the result.
    // PERF-DIVERGENCE(omo onboarding before_agent_start): upstream scans the branch for the context
    // message on every prompt before deciding anything; the port asks only once the preview would
    // add the context or a claim/force has succeeded, and never while holding the process lock.
    pub fn before_agent_start(
        &self,
        env: Environment,
        trigger: &str,
        preview: bool,
        session_id: &str,
        branch_has_context: &BranchHasContext<'_>,
        welcome: &dyn Welcome,
    ) -> Option<CustomMessage> {
        if trigger != "prompt" || !env.eligible {
            return None;
        }
        let mut process = self.process();
        let forced = Self::forced(&process, env);
        let state = &self.config.state;
        if preview {
            if process.pending.is_some() {
                return None;
            }
            let claimable = !process.finished && !state.is_completed() && !state.in_progress();
            if !(forced || claimable) {
                return None;
            }
            drop(process);
            return (!branch_has_context()).then(|| self.context(forced));
        }
        let reused = process.pending.as_ref().and_then(|pending| {
            (pending.session_id == session_id)
                .then(|| pending.claim.clone())
                .flatten()
                .filter(|claim| state.holds(claim))
        });
        let claim = match &reused {
            Some(claim) => Some(claim.clone()),
            None if process.finished => None,
            None => state.claim().ok().flatten(),
        };
        if claim.is_none() && !forced {
            return None;
        }
        if forced {
            process.forced_consumed = true;
        }
        if reused.is_none() {
            process.pending = Some(Pending {
                session_id: session_id.to_owned(),
                claim,
                active: false,
                unusable: None,
            });
        }
        if env.tui {
            welcome.show(None);
        }
        drop(process);
        (!branch_has_context()).then(|| self.context(forced))
    }

    /// The person accepted the tour and agreed that their session digests go to the model
    /// provider (`onboarding_understand` with `consent: true`). Starts the background history
    /// scan once, and only for a claimed tour run of `session_id`; returns whether it started.
    /// Transcript excerpts never leave the machine before this point.
    pub fn history_consented(self: &Arc<Self>, session_id: &str, sink: &MessageSink) -> bool {
        let mut process = self.process();
        let claimed_run = process
            .pending
            .as_ref()
            .is_some_and(|pending| pending.session_id == session_id && pending.claim.is_some());
        if !claimed_run || process.history_started {
            return false;
        }
        process.history_started = true;
        drop(process);
        self.start_history(sink.clone());
        true
    }

    fn context(&self, forced: bool) -> CustomMessage {
        hidden(
            text::CONTEXT_TYPE,
            text::context_text(&self.config.skills_root, forced),
        )
    }

    fn history_failed(&self) {
        self.process().history_started = false;
    }

    fn start_history(self: &Arc<Self>, sink: MessageSink) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            self.history_failed();
            return;
        };
        let tour = Arc::clone(self);
        runtime.spawn(async move {
            let settings = tour.config.history.clone();
            let mut options = tour.config.scan.clone();
            options.window_days = settings.window_days;
            options.max_digests = Some(settings.sessions);
            options.deadline = Some(Instant::now() + settings.budget);
            let scan_id = format!("history-{}", uuid::Uuid::new_v4());
            let scanned = tokio::time::timeout(
                settings.budget,
                tokio::task::spawn_blocking(move || scan(&scan_id, &options)),
            )
            .await;
            let line = match scanned {
                Ok(Ok(report)) => text::history_text(&report),
                _ => None,
            };
            let Some(line) = line else {
                tour.history_failed();
                return;
            };
            if !tour.has_pending_run() {
                return;
            }
            let options = SendMessageOptions {
                trigger_turn: false,
                deliver_as: Some(DeliverAs::NextTurn),
            };
            if sink(hidden(text::HISTORY_TYPE, line), options).is_err() {
                tour.history_failed();
            }
        });
    }

    fn matching(&self, process: &Process, session_id: &str) -> bool {
        process
            .pending
            .as_ref()
            .is_some_and(|pending| pending.session_id == session_id)
    }

    /// `agent_start`: the pending run becomes active.
    pub fn agent_start(&self, session_id: &str) {
        let mut process = self.process();
        if let Some(pending) = process.pending.as_mut()
            && pending.session_id == session_id
        {
            pending.active = true;
        }
    }

    /// `agent_end`: remembers the outcome and releases an unusable end that will not be retried.
    ///
    /// # Errors
    /// The claim marker could not be removed.
    pub fn agent_end(
        &self,
        session_id: &str,
        unusable: bool,
        will_retry: bool,
        env: Environment,
        welcome: &dyn Welcome,
    ) -> Result<(), String> {
        {
            let mut process = self.process();
            let Some(pending) = process.pending.as_mut() else {
                return Ok(());
            };
            if pending.session_id != session_id || !pending.active {
                return Ok(());
            }
            pending.unusable = Some(unusable);
        }
        if unusable && !will_retry {
            self.release(session_id, env, welcome)?;
        }
        Ok(())
    }

    /// `agent_settled`: releases an unusable run, otherwise records completion. A completion
    /// record that could not be written comes back as `Ok(Some(warning))` for the log; the held
    /// claim still prevents a re-run.
    ///
    /// # Errors
    /// The claim could not be released.
    pub fn agent_settled(
        &self,
        session_id: &str,
        env: Environment,
        welcome: &dyn Welcome,
    ) -> Result<Option<String>, String> {
        let usable = {
            let mut process = self.process();
            let Some(pending) = process.pending.as_ref() else {
                return Ok(None);
            };
            if pending.session_id != session_id || !pending.active {
                return Ok(None);
            }
            let usable = pending.unusable == Some(false);
            if usable {
                process.pending = None;
                process.finished = true;
            }
            usable
        };
        if usable {
            Ok(self
                .config
                .state
                .complete()
                .err()
                .map(|error| format!("could not record the finished tour: {error}")))
        } else {
            self.release(session_id, env, welcome).map(|()| None)
        }
    }

    /// `input_disposition` rejected: releases a run that never started.
    ///
    /// # Errors
    /// The claim marker could not be removed.
    pub fn input_rejected(
        &self,
        session_id: &str,
        env: Environment,
        welcome: &dyn Welcome,
    ) -> Result<(), String> {
        let started = {
            let process = self.process();
            match &process.pending {
                Some(pending) if pending.session_id == session_id => pending.active,
                _ => return Ok(()),
            }
        };
        if started {
            return Ok(());
        }
        self.release(session_id, env, welcome)
    }

    /// `session_abort` / `session_shutdown`.
    ///
    /// # Errors
    /// The claim marker could not be removed.
    pub fn session_ended(
        &self,
        session_id: &str,
        env: Environment,
        welcome: &dyn Welcome,
    ) -> Result<(), String> {
        self.release(session_id, env, welcome)
    }

    /// Removes this process's claim, forgets the pending run and shows the welcome again.
    fn release(
        &self,
        session_id: &str,
        env: Environment,
        welcome: &dyn Welcome,
    ) -> Result<(), String> {
        let pending = {
            let mut process = self.process();
            if !self.matching(&process, session_id) {
                return Ok(());
            }
            process.pending.take()
        };
        if let Some(claim) = pending.and_then(|pending| pending.claim) {
            self.config
                .state
                .release(&claim)
                .map_err(|error| format!("could not release the tour claim: {error}"))?;
        }
        if env.eligible && env.tui && !self.config.state.is_completed() {
            welcome.show(Some(&text::welcome_line()));
        }
        Ok(())
    }

    pub fn snapshot(&self) -> Snapshot {
        self.config.state.snapshot()
    }

    /// `omo.onboarding.state.complete`.
    ///
    /// # Errors
    /// The completion record could not be written.
    pub fn mark_complete(&self) -> Result<Snapshot, String> {
        self.config
            .state
            .complete()
            .map_err(|error| error.to_string())?;
        Ok(self.snapshot())
    }

    /// `omo.onboarding.state.reset`: both files go, and the next prompt can onboard again.
    ///
    /// # Errors
    /// A state file could not be removed.
    pub fn reset(&self) -> Result<Snapshot, String> {
        self.config
            .state
            .reset()
            .map_err(|error| error.to_string())?;
        {
            let mut process = self.process();
            process.pending = None;
            process.finished = false;
            process.history_started = false;
        }
        Ok(self.snapshot())
    }
}
