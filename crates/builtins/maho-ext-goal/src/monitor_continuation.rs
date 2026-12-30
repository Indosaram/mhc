use crate::wait_progress::GoalWaitKind;
use std::collections::{BTreeMap, BTreeSet};
pub const GOAL_CONTINUATION_SCHEDULED_EVENT: &str = "goal_continuation_scheduled";
pub const GOAL_CONTINUATION_RESUMED_EVENT: &str = "goal_continuation_resumed";
pub const GOAL_CONTINUATION_TIMER_STATE_EVENT: &str = "goal_continuation_timer_state";
pub const GOAL_MONITOR_STALL_EVENT: &str = "goal_monitor_continuation_stall";
/// A limit outlasted `GOAL_LIMIT_WAIT_WAKE_LIMIT` re-checks: the goal waits for input.
pub const GOAL_LIMIT_WAIT_PARKED_EVENT: &str = "goal_limit_wait_parked";
/// The one notice a provider-limit park shows: when the goal resumes, in local time and as the exact instant.
pub fn provider_pause_notice(retry_at: i64) -> String {
    let at = jiff::Timestamp::from_millisecond(retry_at).unwrap_or(jiff::Timestamp::MAX);
    let local = jiff::fmt::strtime::format(
        "%b %-d, %Y, %-I:%M %p %Z",
        &at.to_zoned(jiff::tz::TimeZone::system()),
    )
    .unwrap_or_else(|_| format!("{at:.0}"));
    format!(
        "Goal paused until {local} ({at:.3}): the provider cannot serve before then. It resumes once at that time."
    )
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HeldTimer {
    pub kind: GoalWaitKind,
    pub remaining_ms: f64,
    pub held_at_ms: f64,
    pub total_ms: f64,
    pub drain_fire: bool,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ArmedTimer {
    pub kind: GoalWaitKind,
    pub due_at_ms: f64,
    pub total_ms: f64,
    pub drain_fire: bool,
}
#[derive(Default)]
pub struct MonitorAwareGoalContinuation {
    goal: Option<crate::types::Goal>,
    pub scheduled_cache: Option<crate::cache_warm::GoalCacheWarmScheduleData>,
    cache_warm_iteration: f64,
    pub wake_sources: BTreeMap<String, f64>,
    pub armed_timer: Option<ArmedTimer>,
    pub held_timer: Option<HeldTimer>,
    direct_input_holds: BTreeSet<String>,
    pub ended_turn_was_user_initiated: bool,
    pub ask_user_deadline_at_ms: Option<f64>,
    pub recent_normalized_output_hashes: Vec<String>,
    pub toolless_continuation_streak: u64,
    recent_tool_effects: Vec<String>,
    /// Progress facts of the last clean agent_end (`afterAgentEnd`): a new tool effect, and a
    /// human-input monitor delivery. Todo progress needs the continuation signature, so the
    /// delivery owner combines these with it.
    pub last_turn_progress: (bool, bool),
    toolless_streak_goal_id: Option<String>,
    recent_tool_calls: Vec<String>,
    /// Consecutive tool-less replies without progress (`#idleReplyStreak`).
    pub idle_reply_streak: u64,
    /// Timed wakes spent on a question nobody has answered (`#askUserWaitWakes`).
    pub ask_user_wait_wakes: u64,
    /// The next wait on watched channels, grown because the last re-check found nothing new (`#quietWaitMs`).
    quiet_wait_ms: Option<f64>,
    /// How long the timer that fired last had waited.
    fired_wait_ms: f64,
    /// The running turn answers a monitor wake (`#awaitingMonitorWakeReply`).
    awaiting_wake_reply: bool,
    /// The running turn is a timed look after a wait this long (`#answeringWaitCheckMs`).
    checked_wait_ms: Option<f64>,
    channels: crate::wait_channels::WaitChannels,
    goal_wake_mode: crate::goal_wake::GoalWakeMode,
    /// The state the last goal instructions were sent for, and the name they went out under.
    instructions: Option<(String, String)>,
    /// When the armed wait is looked at early, because a channel stalled or went away (`#channelTimer`).
    channel_look_at_ms: Option<f64>,
    /// The continuation being delivered is such an early look, not a timed one.
    channel_look: bool,
    pub consecutive_length_recoveries: BTreeMap<String, u64>,
    pending_system_recovery: Option<PendingGoalRecovery>,
    pending_provider_recovery: Option<PendingGoalRecovery>,
    /// Consecutive provider-recovery continuations since the last agent_end (`#providerRetryAttempts`).
    provider_retry_attempts: u32,
    /// The delay the armed `providerRetry` timer was scheduled with (`#providerRetryDelayMs`).
    provider_retry_delay_ms: Option<f64>,
    /// The armed provider retry waits out a usage or rate limit, so its wake spends no continuation budget
    /// (`#limitWait`, senpi#4085).
    pub limit_wait: bool,
    /// Limit re-checks armed since the last turn that ended without a provider error (`#limitWakes`).
    limit_wakes: u32,
    /// The goal a limit that outlasted its re-checks just parked, until `take_limit_wait_parked` announces it.
    limit_wait_parked: Option<String>,
    /// When an armed provider-limit park resumes (epoch ms), until `take_provider_pause_notice` shows it.
    provider_pause_at: Option<i64>,
}
#[derive(Clone)]
pub struct PendingGoalRecovery {
    pub context: maho_ext_api::ExtensionContext,
    pub goal: crate::types::Goal,
    pub event: maho_core::agent_abort_provenance::AgentEndEvent,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakeSourceChange {
    Drained,
    QuestionDeadlineChanged,
    CountsChanged,
}
pub struct DueGoalContinuation {
    pub goal: crate::types::Goal,
    pub path: crate::continuation::GoalContinuationPath,
    pub schedule: Option<crate::cache_warm::GoalCacheWarmScheduleData>,
    pub waited_ms: f64,
    pub drain_fire: bool,
    pub channel_look: bool,
}
pub fn publish_monitor_schedule(
    api: &maho_ext_api::ExtensionApi,
    schedule: &crate::cache_warm::GoalCacheWarmScheduleData,
    append_card: bool,
) -> Result<(), maho_ext_api::ExtensionFailure> {
    let data = serde_json::to_value(schedule)
        .map_err(|error| maho_ext_api::ExtensionFailure::new(error.to_string()))?;
    api.events.emit(GOAL_CONTINUATION_SCHEDULED_EVENT, &data);
    if append_card {
        let mut entry = data;
        entry["phase"] = "scheduled".into();
        api.append_entry(crate::cache_warm::GOAL_CACHE_WARMUP_ENTRY_TYPE, Some(entry))?;
    }
    Ok(())
}
pub fn publish_monitor_resume(
    api: &maho_ext_api::ExtensionApi,
    due: &DueGoalContinuation,
    wake_sources: &BTreeMap<String, f64>,
) -> Result<(), maho_ext_api::ExtensionFailure> {
    let Some(schedule) = &due.schedule else {
        return Ok(());
    };
    let mut data = serde_json::json!({"goalId":due.goal.id,"delayMs":schedule.delay_ms,"dueAtMs":schedule.due_at_ms,"waitedMs":due.waited_ms,"wakeCause":if due.drain_fire { "sources-drained" } else if due.channel_look { "channel" } else { "timer" },"iteration":schedule.iteration,"activeMonitorCount":wake_sources.values().sum::<f64>(),"wakeSources":wake_sources});
    if let Some(cache) = &schedule.cache {
        data["cache"] = serde_json::to_value(cache)
            .map_err(|error| maho_ext_api::ExtensionFailure::new(error.to_string()))?;
    }
    api.events.emit(GOAL_CONTINUATION_RESUMED_EVENT, &data);
    data["phase"] = "resumed".into();
    api.append_entry(crate::cache_warm::GOAL_CACHE_WARMUP_ENTRY_TYPE, Some(data))
}
impl MonitorAwareGoalContinuation {
    /// Names the goal instructions a request may send once. The name is new, so the next continuation goes out whole,
    /// in a new process and whenever the objective or the todo list changed.
    pub fn repeatable_instructions(
        &mut self,
        goal: &crate::types::Goal,
        todos: &[maho_ext_todotools::todo_types::TodoPhase],
        content: &str,
    ) -> Vec<maho_agent::harness::repeated_text::RepeatableText> {
        let state = serde_json::json!([goal.id, goal.objective, todos]).to_string();
        let source = match &self.instructions {
            Some((sent, source)) if *sent == state => source.clone(),
            _ => {
                let id = uuid::Uuid::new_v4().simple().to_string();
                let source = format!("the goal instructions (copy {})", &id[..8]);
                self.instructions = Some((state, source.clone()));
                source
            }
        };
        crate::prompt::repeatable_continuation_text(content, goal, &source)
    }
    pub fn build_continuation_content(
        &mut self,
        api: &maho_ext_api::ExtensionApi,
        context: &maho_ext_api::ExtensionContext,
        goal: &crate::types::Goal,
        verdict: crate::monitor_continuation_types::ContinuingGoalContinuationVerdict,
    ) -> String {
        let content = match verdict.prompt {
            crate::continuation::ContinuationPrompt::Minimal => {
                crate::prompt::build_truncation_recovery_prompt()
            }
            crate::continuation::ContinuationPrompt::Full => {
                crate::prompt::build_continuation_prompt_for(
                    goal,
                    context.model.as_ref().map(|model| model.id.as_str()),
                )
            }
        };
        // SAFETY-DIVERGENCE(goal/monitor-continuation.ts): upstream injects the stall check while
        // wake channels stay live and tells the model to stop "hung" sessions (kill_bash); a
        // toolless reply is the expected answer to a backstop wake during a healthy wait, so mhc
        // injects it only when no channel is live. Draining the channels resets the streak.
        let notices = self.channels.take_notices(&self.wake_sources);
        if !notices.is_empty() {
            return format!(
                "{}\n\n{content}",
                crate::prompt::build_goal_wait_notice(&notices)
            );
        }
        if self.checked_wait_ms.is_some() {
            return format!(
                "{}\n\n{content}",
                crate::prompt::build_goal_wait_look_notice()
            );
        }
        if !verdict.stall_notice || self.has_active_wake_sources() {
            return content;
        }
        api.events.emit(GOAL_MONITOR_STALL_EVENT,&serde_json::json!({"goalId":goal.id,"consecutiveContinuations":self.toolless_continuation_streak,"toolless":true}));
        if context.has_ui {
            context.ui.notify(&format!("Goal continuation repeated {} toolless turns without tool use - injected a stall check.",self.toolless_continuation_streak),maho_ext_api::NotificationType::Info);
        }
        format!(
            "{}\n\n{content}",
            crate::prompt::build_goal_stall_notice(self.toolless_continuation_streak)
        )
    }
    pub fn after_provider_failure(
        &mut self,
        context: &maho_ext_api::ExtensionContext,
        goal: Option<&crate::types::Goal>,
        event: &maho_core::agent_abort_provenance::AgentEndEvent,
    ) {
        self.note_continuation_started();
        self.pending_provider_recovery = None;
        self.sync_goal(goal);
        if let Some(goal) = goal.filter(|goal| goal.status == crate::types::GoalStatus::Active)
            && !event.will_retry
        {
            self.pending_provider_recovery = Some(PendingGoalRecovery {
                context: context.clone(),
                goal: goal.clone(),
                event: event.clone(),
            });
        }
    }
    pub fn after_system_abort(
        &mut self,
        context: &maho_ext_api::ExtensionContext,
        goal: Option<&crate::types::Goal>,
        event: &maho_core::agent_abort_provenance::AgentEndEvent,
        now: f64,
        backstop_seconds: f64,
        question_idle_ms: f64,
    ) -> Option<crate::cache_warm::GoalCacheWarmScheduleData> {
        self.note_continuation_started();
        self.pending_system_recovery = None;
        self.sync_goal(goal);
        let goal = goal.filter(|goal| goal.status == crate::types::GoalStatus::Active)?;
        if event.will_retry {
            return None;
        }
        if self.has_active_wake_sources() {
            let usage = crate::turn_usage::collect_assistant_usage(&event.messages);
            let cache = crate::cache_warm::estimate_cache_warm_metrics(
                context.model.as_ref(),
                &maho_support::utf8_env().into_iter().collect(),
                Some((usage.cache_read as f64, usage.cache_write as f64)),
            );
            return self.rearm_monitor_backstop(
                goal,
                None,
                now,
                backstop_seconds,
                question_idle_ms,
                cache,
            );
        }
        if crate::last_assistant_message::last_assistant_message(&event.messages)
            .is_some_and(|message| message.stop_reason == maho_ai::types::StopReason::Error)
        {
            self.pending_system_recovery = Some(PendingGoalRecovery {
                context: context.clone(),
                goal: goal.clone(),
                event: event.clone(),
            });
        }
        None
    }
    /// `afterAgentSettled`: a staged system recovery queues at once; a staged provider recovery
    /// first backs off so a provider that is certainly down is not hammered, and the goal is still
    /// there when it comes back (senpi#3264). The first retry is immediate unless the failure named
    /// the instant it frees up. A refusal for a usage or rate limit never retries sooner than the
    /// provider backoff, and a run whose fallback ladder ran out replaces the recovery altogether:
    /// every rung failed, so a continuation now would hit the same limits (senpi#3709, #4085).
    pub fn after_agent_settled(
        &mut self,
        now: f64,
        fallback_exhausted: Option<maho_ext_api::FallbackExhausted>,
    ) -> Option<(
        crate::continuation::GoalContinuationPath,
        PendingGoalRecovery,
    )> {
        let system = self.pending_system_recovery.take();
        let provider = self.pending_provider_recovery.take();
        if let Some(exhausted) = fallback_exhausted {
            self.park_until_ladder_reset(exhausted.resume_at, now);
            return None;
        }
        if let Some(pending) = system
            .filter(|pending| pending.event.abort_source != Some(maho_ext_api::AbortSource::User))
        {
            return Some((
                crate::continuation::GoalContinuationPath::SystemRecovery,
                pending,
            ));
        }
        let pending = provider.filter(|pending| {
            pending.event.abort_source != Some(maho_ext_api::AbortSource::User)
        })?;
        self.provider_retry_attempts = self.provider_retry_attempts.saturating_add(1);
        let attempt = self.provider_retry_attempts;
        self.limit_wait = crate::provider_retry::is_limit_refusal(&pending.event.messages);
        let retry_at =
            crate::provider_retry::provider_retry_at(&pending.event.messages, now as i64);
        let delay_ms =
            crate::provider_retry::provider_retry_delay_ms(attempt, retry_at, now as i64) as f64;
        if self.limit_wait {
            self.cancel_timer();
            if self.arm_limit_wait(delay_ms, now) {
                self.provider_pause_at = retry_at;
            }
            return None;
        }
        if delay_ms > 0.0 {
            self.cancel_timer();
            self.provider_retry_delay_ms = Some(delay_ms);
            self.arm_timer(GoalWaitKind::ProviderRetry, delay_ms, delay_ms, false, now);
            self.provider_pause_at = retry_at;
            return None;
        }
        Some((
            crate::continuation::GoalContinuationPath::ProviderRecovery,
            pending,
        ))
    }
    fn cancel_timer(&mut self) {
        self.armed_timer = None;
        self.held_timer = None;
        self.scheduled_cache = None;
    }
    /// `#armLimitWait`: arms the next re-check of a limit wait, never sooner than the provider backoff. A limit
    /// that outlasts `GOAL_LIMIT_WAIT_WAKE_LIMIT` re-checks parks the goal, still active, until input. Returns whether
    /// a re-check was armed.
    fn arm_limit_wait(&mut self, delay_ms: f64, now: f64) -> bool {
        self.limit_wait = true;
        self.limit_wakes = self.limit_wakes.saturating_add(1);
        if self.limit_wakes > crate::provider_retry::GOAL_LIMIT_WAIT_WAKE_LIMIT {
            self.limit_wait_parked = self.goal.as_ref().map(|goal| goal.id.clone());
            return false;
        }
        let delay_ms = delay_ms
            .max(crate::provider_retry::limit_wait_floor_ms(self.provider_retry_attempts) as f64);
        self.provider_retry_delay_ms = Some(delay_ms);
        self.arm_timer(GoalWaitKind::ProviderRetry, delay_ms, delay_ms, false, now);
        true
    }
    /// `#parkUntilLadderReset` (senpi#3709): every fallback rung failed, so a continuation now would hit the same
    /// limits. Park on the soonest reset the run named; with no known reset, re-check on the provider backoff
    /// (15 s doubling to 30 min) rather than wait for input (senpi#4085).
    fn park_until_ladder_reset(&mut self, resume_at: Option<i64>, now: f64) {
        if !self
            .goal
            .as_ref()
            .is_some_and(|goal| goal.status == crate::types::GoalStatus::Active)
        {
            return;
        }
        self.cancel_timer();
        self.provider_retry_attempts = self.provider_retry_attempts.saturating_add(1);
        let delay_ms = resume_at.map_or(0, |resume_at| {
            crate::provider_retry::exhausted_ladder_resume_delay_ms(resume_at, now as i64)
        });
        self.arm_limit_wait(delay_ms as f64, now);
    }
    /// `resumeProviderRetryAfterRestart` (senpi#7449): a restart reopened a goal whose newest run ended on a provider
    /// error, so re-arm that run's retry wait instead of asking the provider again during start. The wake goes through
    /// the normal `providerRecovery` admission, and a limit refusal still spends no continuation budget (senpi#4085).
    pub fn resume_provider_retry_after_restart(
        &mut self,
        goal: &crate::types::Goal,
        failure: &crate::session_start_continuation::TrailingProviderFailure,
        session_id: &str,
        now: f64,
    ) {
        self.cancel_timer();
        self.goal = Some(goal.clone());
        self.provider_retry_attempts = failure.attempts;
        self.limit_wait =
            crate::provider_retry::is_limit_refusal(&[maho_agent::types::AgentMessage::Llm(
                maho_ai::types::Message::Assistant(failure.failure.clone()),
            )]);
        let delay_ms = crate::provider_retry::restart_provider_retry_delay_ms(
            &failure.failure,
            failure.attempts,
            session_id,
            now as i64,
        ) as f64;
        self.provider_retry_delay_ms = Some(delay_ms);
        self.arm_timer(GoalWaitKind::ProviderRetry, delay_ms, delay_ms, false, now);
    }
    /// When the provider retry just armed resumes, once: the caller shows `provider_pause_notice` for it.
    pub fn take_provider_pause_notice(&mut self) -> Option<i64> {
        self.provider_pause_at.take()
    }
    /// The goal a limit that never cleared just parked until input, once: the caller announces it
    /// (`goal_limit_wait_parked`).
    pub fn take_limit_wait_parked(&mut self) -> Option<String> {
        self.limit_wait_parked.take()
    }
    pub fn take_due_continuation(
        &mut self,
        now: f64,
        idle: bool,
        pending_messages: bool,
    ) -> Option<DueGoalContinuation> {
        let timer = self.next_fire()?;
        if now < timer.due_at_ms {
            return None;
        }
        let channel_look = self.channel_look_at_ms == Some(timer.due_at_ms);
        self.channel_look = channel_look;
        self.channel_look_at_ms = None;
        self.armed_timer = None;
        let schedule = self.scheduled_cache.take();
        let goal = self.goal.as_ref()?;
        if goal.status != crate::types::GoalStatus::Active || !idle || pending_messages {
            return None;
        }
        if timer.kind == GoalWaitKind::Monitor
            && !self.has_active_wake_sources()
            && !timer.drain_fire
            && !channel_look
        {
            return None;
        }
        self.fired_wait_ms = timer.total_ms;
        let waited_ms = schedule.as_ref().map_or(timer.total_ms, |schedule| {
            (now - (schedule.due_at_ms - schedule.delay_ms)).max(0.0)
        });
        Some(DueGoalContinuation {
            goal: goal.clone(),
            path: match timer.kind {
                GoalWaitKind::Monitor => crate::continuation::GoalContinuationPath::MonitorDelayed,
                GoalWaitKind::ProviderRetry => {
                    crate::continuation::GoalContinuationPath::ProviderRecovery
                }
                GoalWaitKind::UserGrace => crate::continuation::GoalContinuationPath::UserGrace,
            },
            schedule,
            waited_ms,
            drain_fire: timer.drain_fire,
            channel_look,
        })
    }
    /// `/goal-wake lanes` holds the periodic look back while a child lane that will notify is live.
    fn lanes_hold_monitor(&self) -> bool {
        self.goal_wake_mode == crate::goal_wake::GoalWakeMode::Lanes
            && self.channels.children(&self.wake_sources) > 0.0
            && !self.question_pending()
    }
    /// A wait `/goal-wake lanes` held back starts over once nothing holds it.
    fn release_held_monitor(&mut self, was_held: bool, now: f64) {
        if !was_held || self.lanes_hold_monitor() {
            return;
        }
        if let Some(timer) = self
            .armed_timer
            .as_mut()
            .filter(|timer| timer.kind == GoalWaitKind::Monitor && !timer.drain_fire)
        {
            timer.due_at_ms = now + timer.total_ms;
            if let Some(schedule) = &mut self.scheduled_cache {
                schedule.due_at_ms = timer.due_at_ms;
            }
        }
    }
    pub fn set_goal_wake_mode(&mut self, mode: crate::goal_wake::GoalWakeMode, now: f64) {
        let was_held = self.lanes_hold_monitor();
        self.goal_wake_mode = mode;
        self.release_held_monitor(was_held, now);
        self.watch_channels(now);
    }
    pub fn goal_wake_state(&self) -> crate::goal_wake::GoalWakeState {
        let goal_active = self
            .goal
            .as_ref()
            .is_some_and(|goal| goal.status == crate::types::GoalStatus::Active);
        crate::goal_wake::GoalWakeState {
            mode: self.goal_wake_mode,
            goal_active,
            child_count: self.channels.children(&self.wake_sources),
            wake_source_count: self.wake_sources.values().sum(),
            question_pending: self.question_pending(),
            scheduled: self.scheduled_continuation(),
            effective: goal_active && self.lanes_hold_monitor(),
        }
    }
    /// The armed timer, due early while a channel has something to say, or nothing while `/goal-wake lanes` holds it.
    pub fn next_fire(&self) -> Option<ArmedTimer> {
        let held = self.lanes_hold_monitor();
        self.armed_timer
            .filter(|timer| {
                !held
                    || timer.kind != GoalWaitKind::Monitor
                    || timer.drain_fire
                    || self.channel_look_at_ms.is_some()
            })
            .map(|timer| ArmedTimer {
                due_at_ms: self
                    .channel_look_at_ms
                    .filter(|_| timer.kind == GoalWaitKind::Monitor)
                    .map_or(timer.due_at_ms, |at| at.min(timer.due_at_ms)),
                ..timer
            })
    }
    /// `#watchChannels`: plans the early look at a channel that stalled, has been silent for long, or went away. One
    /// that went away gets time to deliver: a turn that starts meanwhile, or a queue that takes its place, calls it off.
    fn watch_channels(&mut self, now: f64) {
        let grace_ms = if self.channels.has_untold_notice() {
            crate::cache_warm::GOAL_CHANNEL_NOTICE_GRACE_MS
        } else if self.channels.has_loss(&self.wake_sources) && !self.lanes_hold_monitor() {
            crate::cache_warm::GOAL_LOSS_GRACE_MS
        } else {
            self.channel_look_at_ms = None;
            return;
        };
        let at = now + grace_ms;
        self.channel_look_at_ms = Some(
            self.channel_look_at_ms
                .map_or(at, |planned| planned.min(at)),
        );
    }
    /// One report of a wake source: only the channels that can still deliver count as live.
    pub fn report_channels(
        &mut self,
        source: &str,
        active: f64,
        event: Option<&serde_json::Value>,
        deadlines: &[f64],
        now: f64,
        idle_timeout_ms: f64,
    ) -> WakeSourceChange {
        let was_held = self.lanes_hold_monitor();
        let live = self
            .channels
            .report(&self.wake_sources, source, active, event);
        let change = self.set_wake_source_count(source, live, deadlines, now, idle_timeout_ms);
        self.release_held_monitor(was_held, now);
        self.watch_channels(now);
        change
    }
    pub fn is_channel_look(&self) -> bool {
        self.channel_look
    }
    pub fn sync_goal(&mut self, goal: Option<&crate::types::Goal>) {
        if goal.map(|goal| goal.id.as_str()) != self.goal.as_ref().map(|goal| goal.id.as_str()) {
            self.reset_continuation_state();
        }
        self.goal = goal.cloned();
        if !goal.is_some_and(|goal| goal.status == crate::types::GoalStatus::Active) {
            self.armed_timer = None;
            self.held_timer = None;
            self.scheduled_cache = None;
            self.pending_system_recovery = None;
            self.pending_provider_recovery = None;
            self.reset_continuation_state();
        }
    }
    pub fn rearm_monitor_backstop(
        &mut self,
        goal: &crate::types::Goal,
        parked: Option<&crate::parked_wait::ParkedGoalWait>,
        now: f64,
        backstop_seconds: f64,
        question_idle_ms: f64,
        cache: Option<crate::cache_warm::GoalCacheWarmMetrics>,
    ) -> Option<crate::cache_warm::GoalCacheWarmScheduleData> {
        if goal.status != crate::types::GoalStatus::Active
            || !self.has_active_wake_sources()
            || self.armed_timer.is_some()
            || self.held_timer.is_some()
        {
            return None;
        }
        self.goal = Some(goal.clone());
        let best_effort = cache
            .as_ref()
            .is_some_and(|metrics| metrics.cache_lifetime.as_deref() == Some("best-effort"));
        let backstop = crate::cache_warm::resolve_goal_backstop_seconds_for_cache(
            Some(backstop_seconds),
            best_effort,
        )
        .unwrap_or(backstop_seconds);
        let delay = parked
            .map(|wait| wait.delay_ms)
            .or_else(|| self.ask_user_wait_ms(now, question_idle_ms))
            .unwrap_or_else(|| {
                let period =
                    crate::cache_warm::resolve_goal_monitor_continuation_delay_ms(Some(backstop));
                let configured = backstop_seconds * 1000.0
                    != crate::cache_warm::GOAL_MONITOR_BACKSTOP_DEFAULT_DELAY_MS;
                if configured || !self.all_channels_watched() {
                    period
                } else {
                    period.max(self.quiet_wait_ms.unwrap_or(0.0))
                }
            });
        let (scheduled_at, remaining, cache) = if let Some(wait) = parked {
            self.cache_warm_iteration = wait.iteration;
            (
                wait.due_at_ms - delay,
                (wait.due_at_ms - now).max(0.0),
                wait.cache.clone(),
            )
        } else {
            self.cache_warm_iteration += 1.0;
            (now, delay, cache)
        };
        let schedule = crate::cache_warm::create_goal_cache_warm_schedule_data(
            goal.id.clone(),
            delay,
            scheduled_at,
            self.cache_warm_iteration,
            self.wake_sources.values().sum(),
            self.wake_sources.clone(),
            cache,
        );
        self.scheduled_cache = Some(schedule.clone());
        self.arm_timer(GoalWaitKind::Monitor, remaining, delay, false, now);
        self.watch_channels(now);
        (!self.lanes_hold_monitor()).then_some(schedule)
    }
    pub fn scheduled_continuation(&self) -> Option<GoalWaitKind> {
        self.armed_timer.map(|timer| timer.kind)
    }
    pub fn has_staged_recovery(&self) -> bool {
        self.pending_system_recovery.is_some() || self.pending_provider_recovery.is_some()
    }
    pub fn live_wake_sources(&self) -> Vec<String> {
        self.wake_sources
            .iter()
            .filter(|(_, count)| **count > 0.0)
            .map(|(source, _)| source.clone())
            .collect()
    }
    /// Whether something reports every live channel that goes quiet or dies. Only then does silence mean that
    /// nothing happened (`allWatched` in goal/wait-channels.ts).
    ///
    /// ADAPTATION(goal/wait-channels.ts): upstream recognizes a watched subagent by `stalled` on its reports; mhc's
    /// task manager announces a silent child in a message of its own (`task.stall_notice_ms`).
    fn all_channels_watched(&self) -> bool {
        self.live_wake_sources().iter().all(|source| {
            matches!(
                source.as_str(),
                "terminal-monitors" | "terminal-background-sessions" | "senpi-task" | "omo-dag"
            ) || self.channels.reports_stalls(source)
        })
    }
    pub fn question_pending(&self) -> bool {
        self.wake_sources.get("ask-user").copied().unwrap_or(0.0) > 0.0
    }
    /// Counts a timed wake that only an unanswered question kept alive, and returns the count for its admission.
    pub fn note_ask_user_wake(&mut self) -> u64 {
        if !self.question_pending() || self.channel_look {
            return 0;
        }
        if self
            .live_wake_sources()
            .iter()
            .all(|source| source == "ask-user")
        {
            self.ask_user_wait_wakes += 1;
        }
        self.ask_user_wait_wakes
    }
    /// An admitted continuation: the turn it starts is judged by what woke it.
    pub fn note_wake_admitted(&mut self, monitor_wake: bool, wait_look: bool) {
        self.awaiting_wake_reply = monitor_wake;
        self.checked_wait_ms = wait_look.then_some(self.fired_wait_ms);
    }
    /// `/goal resume` and every other fresh start give a stopped goal its replies and reminders back.
    pub fn reset_idle_counts(&mut self) {
        self.idle_reply_streak = 0;
        self.ask_user_wait_wakes = 0;
    }
    /// A todo change is progress the delivery owner sees first.
    pub fn note_todo_progress(&mut self) {
        self.reset_idle_counts();
        self.end_quiet_wait();
    }
    /// The far re-check armed during a quiet wait would hide a goal that stopped early after new work.
    fn end_quiet_wait(&mut self) {
        if self.quiet_wait_ms.take().is_some()
            && self
                .armed_timer
                .is_some_and(|timer| timer.kind == GoalWaitKind::Monitor && !timer.drain_fire)
        {
            self.armed_timer = None;
            self.scheduled_cache = None;
        }
    }
    /// The part of `afterAgentEnd` that decides whether the goal is only waiting: grows or ends the quiet wait and
    /// counts replies that did nothing.
    pub fn settle_turn(
        &mut self,
        messages: &[maho_agent::types::AgentMessage],
        used_tools: bool,
        (tool_effect, human_input): (bool, bool),
    ) {
        let checked_after_ms = self.checked_wait_ms.take();
        let answered_wake = std::mem::take(&mut self.awaiting_wake_reply);
        self.channel_look = false;
        let told = crate::wait_channels::paused_monitors_told_in(messages);
        self.channels
            .note_told("terminal-monitors", told.iter().map(String::as_str));
        let channel_lost = self.channels.explain_losses(&self.wake_sources);
        let new_call = self.record_tool_calls(messages);
        if human_input || new_call || channel_lost || (checked_after_ms.is_none() && tool_effect) {
            self.end_quiet_wait();
        } else if let Some(waited) = checked_after_ms {
            self.quiet_wait_ms = Some(crate::cache_warm::next_goal_wait_delay_ms(waited));
        }
        if self.ended_turn_was_user_initiated || tool_effect || human_input {
            self.reset_idle_counts();
            return;
        }
        let truncated = crate::last_assistant_message::last_assistant_message(messages)
            .is_some_and(|message| message.stop_reason == maho_ai::types::StopReason::Length);
        if !used_tools && !answered_wake && !truncated {
            self.idle_reply_streak += 1;
        }
    }
    fn record_tool_calls(&mut self, messages: &[maho_agent::types::AgentMessage]) -> bool {
        let Some(fingerprint) = crate::continuation::tool_call_fingerprint(messages) else {
            return false;
        };
        if self.recent_tool_calls.contains(&fingerprint) {
            return false;
        }
        self.recent_tool_calls.push(fingerprint);
        if self.recent_tool_calls.len() > crate::continuation::GOAL_TOOL_EFFECT_WINDOW {
            self.recent_tool_calls.remove(0);
        }
        true
    }
    pub fn has_active_wake_sources(&self) -> bool {
        self.wake_sources.values().sum::<f64>() > 0.0
    }
    pub fn hold_direct_input(&mut self, input_id: &str, now: f64) {
        if !self.direct_input_holds.insert(input_id.into()) || self.direct_input_holds.len() != 1 {
            return;
        }
        if let Some(timer) = self.armed_timer.take() {
            self.held_timer = Some(HeldTimer {
                kind: timer.kind,
                remaining_ms: (timer.due_at_ms - now).max(0.0),
                held_at_ms: now,
                total_ms: timer.total_ms,
                drain_fire: timer.drain_fire,
            });
        }
    }
    pub fn resolve_direct_input(&mut self, input_id: &str, accepted: bool, now: f64) {
        if !self.direct_input_holds.remove(input_id) {
            return;
        }
        if accepted {
            self.held_timer = None;
            self.note_user_prompt();
            return;
        }
        if !self.direct_input_holds.is_empty() {
            return;
        }
        if let Some(held) = self.held_timer.take() {
            let remaining = (held.remaining_ms - (now - held.held_at_ms).max(0.0)).max(0.0);
            self.arm_timer(held.kind, remaining, held.total_ms, held.drain_fire, now);
        }
    }
    pub fn arm_timer(
        &mut self,
        kind: GoalWaitKind,
        remaining_ms: f64,
        total_ms: f64,
        drain_fire: bool,
        now: f64,
    ) {
        if !self.direct_input_holds.is_empty() {
            self.held_timer = Some(HeldTimer {
                kind,
                remaining_ms,
                held_at_ms: now,
                total_ms,
                drain_fire,
            });
            self.armed_timer = None;
        } else {
            self.armed_timer = Some(ArmedTimer {
                kind,
                due_at_ms: now + remaining_ms,
                total_ms,
                drain_fire,
            });
        }
    }
    pub fn note_user_prompt(&mut self) {
        self.armed_timer = None;
        self.held_timer = None;
        self.scheduled_cache = None;
        self.ended_turn_was_user_initiated = true;
        self.reset_continuation_state();
    }
    pub fn note_continuation_started(&mut self) {
        self.ended_turn_was_user_initiated = false;
    }
    /// `afterAgentEnd`: a turn that did not end in a provider failure resets the backoff, so a
    /// later outage starts over at an immediate first retry.
    pub fn reset_provider_retry_backoff(&mut self) {
        self.provider_retry_attempts = 0;
        self.provider_retry_delay_ms = None;
        self.limit_wait = false;
        self.limit_wakes = 0;
    }
    pub fn record_assistant_output(&mut self, text: &str, turn_used_tools: bool) {
        if turn_used_tools {
            self.recent_normalized_output_hashes.clear();
            return;
        }
        // Saying again that the wait goes on is the answer a monitor wake asks for, not a loop.
        if self.awaiting_wake_reply
            || crate::continuation::normalize_assistant_text(text).is_empty()
        {
            return;
        }
        self.recent_normalized_output_hashes
            .push(crate::continuation::hash_assistant_text(text));
        if self.recent_normalized_output_hashes.len() > 3 {
            self.recent_normalized_output_hashes.remove(0);
        }
    }
    pub fn reset_length_recovery_after_clean_stop(
        &mut self,
        goal: Option<&crate::types::Goal>,
        messages: &[maho_agent::types::AgentMessage],
    ) {
        if let Some(goal) = goal
            && crate::last_assistant_message::last_assistant_message(messages)
                .is_some_and(|message| message.stop_reason == maho_ai::types::StopReason::Stop)
        {
            self.consecutive_length_recoveries.remove(&goal.id);
        }
    }
    pub fn record_toolless_continuation_turn(&mut self, goal_id: &str, turn_used_tools: bool) {
        if self.toolless_streak_goal_id.as_deref() != Some(goal_id) {
            self.toolless_streak_goal_id = Some(goal_id.into());
            self.toolless_continuation_streak = 0;
        }
        if self.ended_turn_was_user_initiated {
            return;
        }
        if turn_used_tools {
            self.toolless_continuation_streak = 0;
        } else {
            self.toolless_continuation_streak += 1;
        }
    }
    pub fn reset_continuation_state(&mut self) {
        self.pending_system_recovery = None;
        self.pending_provider_recovery = None;
        self.provider_retry_attempts = 0;
        self.provider_retry_delay_ms = None;
        self.limit_wait = false;
        self.limit_wakes = 0;
        self.limit_wait_parked = None;
        self.provider_pause_at = None;
        self.cache_warm_iteration = 0.0;
        self.consecutive_length_recoveries.clear();
        self.recent_normalized_output_hashes.clear();
        self.recent_tool_effects.clear();
        self.recent_tool_calls.clear();
        self.reset_idle_counts();
        self.quiet_wait_ms = None;
        self.awaiting_wake_reply = false;
        self.checked_wait_ms = None;
        self.channel_look = false;
        self.last_turn_progress = (false, false);
        self.toolless_continuation_streak = 0;
        self.toolless_streak_goal_id = None;
    }
    /// `#recordToolEffect`: a tool turn is progress only when its calls and outcomes differ from
    /// every recent tool turn. With no history (first turn, or after a reload or input reset) there
    /// is nothing to prove change against, so it only seeds.
    pub fn record_tool_effect(&mut self, messages: &[maho_agent::types::AgentMessage]) -> bool {
        let Some(fingerprint) = crate::continuation::tool_effect_fingerprint(messages) else {
            return false;
        };
        let repeated =
            self.recent_tool_effects.is_empty() || self.recent_tool_effects.contains(&fingerprint);
        self.recent_tool_effects.push(fingerprint);
        if self.recent_tool_effects.len() > crate::continuation::GOAL_TOOL_EFFECT_WINDOW {
            self.recent_tool_effects.remove(0);
        }
        !repeated
    }
    pub fn ask_user_wait_ms(&self, now: f64, idle_timeout_ms: f64) -> Option<f64> {
        if self.wake_sources.get("ask-user").copied().unwrap_or(0.0) <= 0.0 {
            return None;
        }
        let remaining = self.ask_user_deadline_at_ms.unwrap_or(0.0) - now;
        Some(
            crate::cache_warm::resolve_goal_monitor_continuation_delay_ms(Some(
                if remaining > 0.0 {
                    remaining / 1000.0
                } else {
                    idle_timeout_ms / 1000.0
                },
            )),
        )
    }
    pub fn note_ask_user_wait(
        &mut self,
        count: f64,
        deadlines: &[f64],
        now: f64,
        idle_timeout_ms: f64,
    ) {
        if count <= 0.0 {
            self.ask_user_deadline_at_ms = None;
            return;
        }
        if let Some(deadline) = deadlines.iter().copied().reduce(f64::min) {
            self.ask_user_deadline_at_ms = Some(deadline);
            return;
        }
        if count > self.wake_sources.get("ask-user").copied().unwrap_or(0.0)
            || self.ask_user_deadline_at_ms.is_none()
        {
            self.ask_user_deadline_at_ms = Some(now + idle_timeout_ms);
        }
    }
    pub fn set_wake_source_count(
        &mut self,
        source: &str,
        count: f64,
        deadlines: &[f64],
        now: f64,
        idle_timeout_ms: f64,
    ) -> WakeSourceChange {
        let previous = self.wake_sources.values().sum::<f64>();
        let deadline = self.ask_user_deadline_at_ms;
        if source == "ask-user" {
            self.note_ask_user_wait(count, deadlines, now, idle_timeout_ms);
        }
        self.wake_sources.insert(source.into(), count);
        if source == "ask-user" && count <= 0.0 {
            self.ask_user_wait_wakes = 0;
        }
        if previous > 0.0 && self.wake_sources.values().sum::<f64>() == 0.0 {
            let kind = self
                .armed_timer
                .map(|timer| timer.kind)
                .or_else(|| self.held_timer.map(|timer| timer.kind));
            if kind == Some(GoalWaitKind::Monitor) {
                self.arm_timer(GoalWaitKind::Monitor, 1000.0, 1000.0, true, now);
            } else {
                self.cache_warm_iteration = 0.0;
            }
            self.toolless_continuation_streak = 0;
            self.toolless_streak_goal_id = None;
            self.idle_reply_streak = 0;
            self.quiet_wait_ms = None;
            return WakeSourceChange::Drained;
        }
        if deadline != self.ask_user_deadline_at_ms {
            WakeSourceChange::QuestionDeadlineChanged
        } else {
            WakeSourceChange::CountsChanged
        }
    }
    pub fn dispose(&mut self) {
        *self = Self::default();
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn clean_stop_resets_only_the_matching_goal_length_recovery() {
        let goal:crate::types::Goal=serde_json::from_value(serde_json::json!({"id":"g","threadId":"s","objective":"work","status":"active","tokensUsed":0,"timeUsedSeconds":0,"createdAt":0,"updatedAt":0})).unwrap();
        let mut monitor = MonitorAwareGoalContinuation {
            consecutive_length_recoveries: BTreeMap::from([("g".into(), 2), ("other".into(), 1)]),
            ..Default::default()
        };
        let message = maho_agent::types::AgentMessage::Llm(maho_ai::types::Message::Assistant(
            std::sync::Arc::new(maho_ai::providers::faux::faux_assistant_message(
                "done",
                Default::default(),
            )),
        ));
        monitor.reset_length_recovery_after_clean_stop(None, std::slice::from_ref(&message));
        assert_eq!(monitor.consecutive_length_recoveries["g"], 2);
        monitor.reset_length_recovery_after_clean_stop(Some(&goal), &[]);
        assert_eq!(monitor.consecutive_length_recoveries["g"], 2);
        monitor.reset_length_recovery_after_clean_stop(Some(&goal), &[message]);
        assert!(!monitor.consecutive_length_recoveries.contains_key("g"));
        assert_eq!(monitor.consecutive_length_recoveries["other"], 1);
    }
    fn reply(text: &str) -> Vec<maho_agent::types::AgentMessage> {
        vec![maho_agent::types::AgentMessage::Llm(
            maho_ai::types::Message::Assistant(std::sync::Arc::new(
                maho_ai::providers::faux::faux_assistant_message(text, Default::default()),
            )),
        )]
    }
    fn call(path: &str) -> Vec<maho_agent::types::AgentMessage> {
        let mut message = maho_ai::providers::faux::faux_assistant_message("", Default::default());
        message.content = vec![maho_ai::types::ContentBlock::ToolCall(
            serde_json::from_value(serde_json::json!({"type":"toolCall","id":"c","name":"read","arguments":{"path":path}})).unwrap(),
        )];
        vec![maho_agent::types::AgentMessage::Llm(
            maho_ai::types::Message::Assistant(std::sync::Arc::new(message)),
        )]
    }
    /// Arms the wait, lets it run out and answers the timed look with `messages`. Returns the wait.
    fn look(
        monitor: &mut MonitorAwareGoalContinuation,
        backstop_seconds: f64,
        messages: &[maho_agent::types::AgentMessage],
    ) -> f64 {
        monitor.rearm_monitor_backstop(&active_goal(), None, 0.0, backstop_seconds, 1000.0, None);
        let wait = monitor.armed_timer.unwrap().total_ms;
        assert!(monitor.take_due_continuation(wait, true, false).is_some());
        monitor.note_wake_admitted(true, true);
        monitor.settle_turn(messages, messages != reply("waiting"), (false, false));
        wait
    }
    #[test]
    fn a_wait_whose_looks_find_nothing_grows_until_new_work() {
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.set_wake_source_count("terminal-monitors", 1.0, &[], 0.0, 1000.0);
        let quiet = reply("waiting");
        let waits: Vec<f64> = (0..5).map(|_| look(&mut monitor, 270.0, &quiet)).collect();
        assert_eq!(
            waits,
            [
                270_000.0,
                3_600_000.0,
                7_200_000.0,
                14_400_000.0,
                14_400_000.0
            ]
        );
        assert_eq!(monitor.idle_reply_streak, 0);
        // The first new call ends the quiet wait; asking the same thing again does not.
        look(&mut monitor, 270.0, &call("a"));
        assert_eq!(look(&mut monitor, 270.0, &call("a")), 270_000.0);
        assert_eq!(look(&mut monitor, 270.0, &quiet), 3_600_000.0);
        // Neither does a channel that ended while others stay live keep the long wait.
        monitor.report_channels("senpi-task", 1.0, None, &[], 0.0, 1000.0);
        monitor.report_channels("senpi-task", 0.0, None, &[], 0.0, 1000.0);
        monitor.settle_turn(&quiet, false, (false, false));
        assert_eq!(look(&mut monitor, 270.0, &quiet), 270_000.0);
    }
    #[test]
    fn a_wait_with_its_own_period_or_an_unwatched_channel_does_not_grow() {
        let quiet = reply("waiting");
        for (source, seconds) in [("terminal-monitors", 600.0), ("senpi-codemode", 270.0)] {
            let mut monitor = MonitorAwareGoalContinuation::default();
            monitor.set_wake_source_count(source, 1.0, &[], 0.0, 1000.0);
            for _ in 0..3 {
                assert_eq!(look(&mut monitor, seconds, &quiet), seconds * 1000.0);
            }
        }
    }
    #[test]
    fn a_paused_or_vanished_channel_brings_the_look_forward() {
        let paused = serde_json::json!({"stalled":[{"id":"m","reason":"it is paused"}]});
        for (event, active, grace) in [(Some(&paused), 1.0, 1_000.0), (None, 0.0, 30_000.0)] {
            let mut monitor = MonitorAwareGoalContinuation::default();
            monitor.report_channels("terminal-monitors", 1.0, None, &[], 0.0, 1000.0);
            monitor.report_channels("senpi-task", 1.0, None, &[], 0.0, 1000.0);
            monitor.rearm_monitor_backstop(&active_goal(), None, 0.0, 270.0, 1000.0, None);
            assert_eq!(monitor.next_fire().unwrap().due_at_ms, 270_000.0);
            monitor.report_channels("terminal-monitors", active, event, &[], 0.0, 1000.0);
            assert_eq!(monitor.next_fire().unwrap().due_at_ms, grace);
            assert!(
                monitor
                    .take_due_continuation(grace, true, false)
                    .unwrap()
                    .channel_look
            );
        }
    }
    #[test]
    fn lanes_mode_holds_the_periodic_look_while_a_child_is_live() {
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.set_goal_wake_mode(crate::goal_wake::GoalWakeMode::Lanes, 0.0);
        monitor.report_channels("senpi-task", 1.0, None, &[], 0.0, 1000.0);
        monitor.report_channels("terminal-monitors", 1.0, None, &[], 0.0, 1000.0);
        monitor.rearm_monitor_backstop(&active_goal(), None, 0.0, 270.0, 1000.0, None);
        assert!(monitor.next_fire().is_none());
        assert!(monitor.goal_wake_state().effective);
        // The last lane is gone but a monitor is not: the wait starts over, after the grace of the loss.
        monitor.report_channels("senpi-task", 0.0, None, &[], 500_000.0, 1000.0);
        assert_eq!(monitor.armed_timer.unwrap().due_at_ms, 770_000.0);
        assert_eq!(monitor.next_fire().unwrap().due_at_ms, 530_000.0);
        // With every channel gone the drain wakes the goal, held or not.
        monitor.report_channels("senpi-task", 1.0, None, &[], 500_000.0, 1000.0);
        monitor.report_channels("terminal-monitors", 0.0, None, &[], 500_000.0, 1000.0);
        assert!(monitor.next_fire().is_none());
        monitor.report_channels("senpi-task", 0.0, None, &[], 500_000.0, 1000.0);
        assert!(monitor.next_fire().unwrap().drain_fire);
    }
    #[test]
    fn a_turn_that_delivers_calls_the_early_look_off() {
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.report_channels("senpi-task", 2.0, None, &[], 0.0, 1000.0);
        monitor.report_channels("senpi-task", 1.0, None, &[], 0.0, 1000.0);
        monitor.settle_turn(&reply("got the result"), false, (false, false));
        monitor.rearm_monitor_backstop(&active_goal(), None, 0.0, 270.0, 1000.0, None);
        assert_eq!(monitor.next_fire().unwrap().due_at_ms, 270_000.0);
    }
    #[test]
    fn new_work_drops_the_far_recheck_of_a_quiet_wait() {
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.set_wake_source_count("terminal-monitors", 1.0, &[], 0.0, 1000.0);
        look(&mut monitor, 270.0, &reply("waiting"));
        monitor.rearm_monitor_backstop(&active_goal(), None, 0.0, 270.0, 1000.0, None);
        assert_eq!(monitor.armed_timer.unwrap().total_ms, 3_600_000.0);
        monitor.settle_turn(&call("a"), true, (true, false));
        assert!(monitor.armed_timer.is_none());
    }
    #[test]
    fn idle_replies_count_only_turns_that_chose_to_do_nothing() {
        let mut monitor = MonitorAwareGoalContinuation::default();
        let idle = reply("nothing left");
        for _ in 0..3 {
            monitor.settle_turn(&idle, false, (false, false));
        }
        assert_eq!(monitor.idle_reply_streak, 3);
        monitor.settle_turn(&call("a"), true, (false, false));
        monitor.note_wake_admitted(true, false);
        monitor.settle_turn(&idle, false, (false, false));
        assert_eq!(monitor.idle_reply_streak, 3);
        monitor.settle_turn(&call("b"), true, (true, false));
        assert_eq!(monitor.idle_reply_streak, 0);
    }
    #[test]
    fn replies_to_a_monitor_wake_are_not_repeated_output() {
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.note_wake_admitted(true, true);
        monitor.record_assistant_output("Still waiting: CI", false);
        assert!(monitor.recent_normalized_output_hashes.is_empty());
    }
    #[test]
    fn only_a_lone_question_counts_its_wakes_until_answered() {
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.set_wake_source_count("ask-user", 1.0, &[], 0.0, 1000.0);
        monitor.set_wake_source_count("senpi-task", 1.0, &[], 0.0, 1000.0);
        assert_eq!(monitor.note_ask_user_wake(), 0);
        monitor.set_wake_source_count("senpi-task", 0.0, &[], 0.0, 1000.0);
        assert_eq!(
            (1..=3)
                .map(|_| monitor.note_ask_user_wake())
                .collect::<Vec<_>>(),
            [1, 2, 3]
        );
        monitor.set_wake_source_count("ask-user", 0.0, &[], 0.0, 1000.0);
        assert_eq!(monitor.note_ask_user_wake(), 0);
        assert_eq!(monitor.ask_user_wait_wakes, 0);
    }
    #[test]
    fn stall_content_emits_machine_event_and_wraps_selected_prompt() {
        let goal:crate::types::Goal=serde_json::from_value(serde_json::json!({"id":"g","threadId":"s","objective":"work","status":"active","tokensUsed":0,"timeUsedSeconds":0,"createdAt":0,"updatedAt":0})).unwrap();
        let api = maho_ext_api::ExtensionApi::new(
            maho_ext_api::LoadedExtension::new("goal", "/tmp".into(), Default::default()),
            Default::default(),
            Default::default(),
            Default::default(),
        );
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = seen.clone();
        let _subscription = api.events.on(
            GOAL_MONITOR_STALL_EVENT,
            std::sync::Arc::new(move |data| captured.lock().unwrap().push(data.clone())),
        );
        let mut monitor = MonitorAwareGoalContinuation {
            toolless_continuation_streak: 3,
            ..Default::default()
        };
        let verdict = crate::monitor_continuation_types::ContinuingGoalContinuationVerdict {
            prompt: crate::continuation::ContinuationPrompt::Minimal,
            stall_notice: false,
        };
        assert_eq!(
            monitor.build_continuation_content(
                &api,
                &crate::test_context::context(),
                &goal,
                verdict
            ),
            crate::prompt::build_truncation_recovery_prompt()
        );
        assert!(seen.lock().unwrap().is_empty());
        let content = monitor.build_continuation_content(
            &api,
            &crate::test_context::context(),
            &goal,
            crate::monitor_continuation_types::ContinuingGoalContinuationVerdict {
                stall_notice: true,
                ..verdict
            },
        );
        assert!(content.starts_with("<goal_stall_check>"));
        assert!(content.ends_with(&crate::prompt::build_truncation_recovery_prompt()));
        assert_eq!(
            *seen.lock().unwrap(),
            vec![serde_json::json!({"goalId":"g","consecutiveContinuations":3,"toolless":true})]
        );
    }
    #[test]
    fn live_wake_sources_suppress_the_stall_check() {
        let goal:crate::types::Goal=serde_json::from_value(serde_json::json!({"id":"g","threadId":"s","objective":"work","status":"active","tokensUsed":0,"timeUsedSeconds":0,"createdAt":0,"updatedAt":0})).unwrap();
        let api = maho_ext_api::ExtensionApi::new(
            maho_ext_api::LoadedExtension::new("goal", "/tmp".into(), Default::default()),
            Default::default(),
            Default::default(),
            Default::default(),
        );
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = seen.clone();
        let _subscription = api.events.on(
            GOAL_MONITOR_STALL_EVENT,
            std::sync::Arc::new(move |data| captured.lock().unwrap().push(data.clone())),
        );
        let mut monitor = MonitorAwareGoalContinuation {
            toolless_continuation_streak: 5,
            ..Default::default()
        };
        monitor.set_wake_source_count("senpi-task", 1.0, &[], 0.0, 1000.0);
        let content = monitor.build_continuation_content(
            &api,
            &crate::test_context::context(),
            &goal,
            crate::monitor_continuation_types::ContinuingGoalContinuationVerdict {
                prompt: crate::continuation::ContinuationPrompt::Minimal,
                stall_notice: true,
            },
        );
        assert_eq!(content, crate::prompt::build_truncation_recovery_prompt());
        assert!(seen.lock().unwrap().is_empty());
    }
    #[test]
    fn source_drain_without_monitor_wait_resets_cache_iteration() {
        let mut monitor = MonitorAwareGoalContinuation {
            cache_warm_iteration: 4.0,
            ..Default::default()
        };
        monitor.set_wake_source_count("task", 1.0, &[], 0.0, 1000.0);
        assert_eq!(
            monitor.set_wake_source_count("task", 0.0, &[], 0.0, 1000.0),
            WakeSourceChange::Drained
        );
        assert_eq!(monitor.cache_warm_iteration, 0.0);
    }
    #[test]
    fn provider_recovery_is_staged_until_settlement_and_consumed_once() {
        let goal:crate::types::Goal=serde_json::from_value(serde_json::json!({"id":"g","threadId":"s","objective":"work","status":"active","tokensUsed":0,"timeUsedSeconds":0,"createdAt":0,"updatedAt":0})).unwrap();
        let context = crate::test_context::context();
        for (will_retry, source, expected) in [
            (true, None, false),
            (false, Some(maho_ext_api::AbortSource::User), false),
            (false, None, true),
        ] {
            let event = maho_core::agent_abort_provenance::AgentEndEvent {
                messages: Vec::new(),
                will_retry,
                aborted: true,
                abort_source: source,
            };
            let mut monitor = MonitorAwareGoalContinuation::default();
            monitor.after_provider_failure(&context, Some(&goal), &event);
            let recovery = monitor.after_agent_settled(0.0, None);
            assert_eq!(recovery.is_some(), expected);
            if let Some((path, pending)) = recovery {
                assert_eq!(
                    path,
                    crate::continuation::GoalContinuationPath::ProviderRecovery
                );
                assert_eq!(pending.goal, goal);
                assert_eq!(pending.event, event);
            }
            assert!(monitor.after_agent_settled(0.0, None).is_none());
        }
    }
    #[test]
    fn provider_failure_backs_off_into_an_armed_retry_wake() {
        let goal:crate::types::Goal=serde_json::from_value(serde_json::json!({"id":"g","threadId":"s","objective":"work","status":"active","tokensUsed":0,"timeUsedSeconds":0,"createdAt":0,"updatedAt":0})).unwrap();
        let context = crate::test_context::context();
        let event = maho_core::agent_abort_provenance::AgentEndEvent {
            messages: Vec::new(),
            will_retry: false,
            aborted: false,
            abort_source: None,
        };
        let mut monitor = MonitorAwareGoalContinuation::default();
        // The first consecutive recovery is immediate.
        monitor.after_provider_failure(&context, Some(&goal), &event);
        assert_eq!(
            monitor.after_agent_settled(0.0, None).unwrap().0,
            crate::continuation::GoalContinuationPath::ProviderRecovery
        );
        // The second one arms a delayed wake instead of sealing the turn.
        monitor.after_provider_failure(&context, Some(&goal), &event);
        assert!(monitor.after_agent_settled(0.0, None).is_none());
        assert_eq!(
            monitor.scheduled_continuation(),
            Some(GoalWaitKind::ProviderRetry)
        );
        assert_eq!(
            monitor.armed_timer.unwrap().due_at_ms,
            crate::provider_retry::PROVIDER_RETRY_BASE_MS as f64
        );
        assert!(monitor.take_due_continuation(1000.0, true, false).is_none());
        let due = monitor
            .take_due_continuation(15_000.0, true, false)
            .unwrap();
        assert_eq!(
            due.path,
            crate::continuation::GoalContinuationPath::ProviderRecovery
        );
        assert_eq!(due.goal.id, "g");
        assert_eq!(due.waited_ms, 15_000.0);
        // A wake without live monitor channels still fires: the provider is the wake source.
        assert!(!monitor.has_active_wake_sources());
        // The third consecutive recovery doubles the backoff.
        monitor.after_provider_failure(&context, Some(&goal), &event);
        assert!(monitor.after_agent_settled(15_000.0, None).is_none());
        assert_eq!(monitor.armed_timer.unwrap().due_at_ms, 45_000.0);
        // A turn that did not end in a provider failure starts the backoff over.
        monitor.reset_provider_retry_backoff();
        monitor.after_provider_failure(&context, Some(&goal), &event);
        assert!(monitor.after_agent_settled(45_000.0, None).is_some());
    }
    fn active_goal() -> crate::types::Goal {
        serde_json::from_value(serde_json::json!({"id":"g","threadId":"s","objective":"work","status":"active","tokensUsed":0,"timeUsedSeconds":0,"createdAt":0,"updatedAt":0})).unwrap()
    }
    /// The end of a run on a provider failure, as the provider's diagnostic classified it.
    fn provider_failure_end(
        category: maho_ai::types::ProviderDiagnosticCategory,
    ) -> maho_core::agent_abort_provenance::AgentEndEvent {
        let mut assistant =
            maho_ai::providers::faux::faux_assistant_message("", Default::default());
        assistant.stop_reason = maho_ai::types::StopReason::Error;
        assistant.error_message = Some("provider refused".into());
        assistant.provider_diagnostic = Some(maho_ai::types::ProviderDiagnostic {
            category,
            http_status: Some(429),
            code: None,
            evidence: maho_ai::types::ProviderDiagnosticEvidence::StructuredStatus,
            resets_at: None,
        });
        maho_core::agent_abort_provenance::AgentEndEvent {
            messages: vec![maho_agent::types::AgentMessage::Llm(
                maho_ai::types::Message::Assistant(std::sync::Arc::new(assistant)),
            )],
            will_retry: false,
            aborted: false,
            abort_source: None,
        }
    }
    // senpi#4085: a refusal for a usage or rate limit never recovers at once, unlike an outage: it waits the provider
    // backoff floor, and the wake it arms spends no continuation budget.
    #[test]
    fn a_limit_refusal_waits_out_the_provider_backoff_instead_of_recovering_at_once() {
        use maho_ai::types::ProviderDiagnosticCategory as Category;
        let goal = active_goal();
        let context = crate::test_context::context();
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.after_provider_failure(
            &context,
            Some(&goal),
            &provider_failure_end(Category::ProviderUnavailable),
        );
        assert!(monitor.after_agent_settled(0.0, None).is_some());
        assert!(!monitor.limit_wait);
        monitor.reset_provider_retry_backoff();

        monitor.after_provider_failure(
            &context,
            Some(&goal),
            &provider_failure_end(Category::RateLimit),
        );
        assert!(monitor.after_agent_settled(0.0, None).is_none());
        assert!(monitor.limit_wait);
        let timer = monitor.armed_timer.unwrap();
        assert_eq!(timer.kind, GoalWaitKind::ProviderRetry);
        assert_eq!(
            timer.due_at_ms,
            crate::provider_retry::PROVIDER_RETRY_BASE_MS as f64
        );
        assert!(
            monitor
                .take_due_continuation(14_999.0, true, false)
                .is_none()
        );
        let due = monitor
            .take_due_continuation(15_000.0, true, false)
            .unwrap();
        assert_eq!(
            due.path,
            crate::continuation::GoalContinuationPath::ProviderRecovery
        );
        assert!(monitor.limit_wait);

        // The next failure is an outage: it is not a limit wait, whatever the one before it was.
        monitor.after_provider_failure(
            &context,
            Some(&goal),
            &provider_failure_end(Category::ProviderUnavailable),
        );
        assert!(monitor.after_agent_settled(15_000.0, None).is_none());
        assert!(!monitor.limit_wait);
        assert_eq!(monitor.armed_timer.unwrap().due_at_ms, 30_000.0);
    }
    // senpi#3709: a run whose fallback ladder ran out waits for the soonest reset it named and resumes once; the
    // recovery it had staged is replaced, not queued.
    #[test]
    fn a_spent_ladder_parks_the_goal_on_its_reset_instead_of_recovering_now() {
        use maho_ai::types::ProviderDiagnosticCategory as Category;
        let goal = active_goal();
        let context = crate::test_context::context();
        let hours = |count: i64| count * 3_600_000;
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.after_provider_failure(
            &context,
            Some(&goal),
            &provider_failure_end(Category::RateLimit),
        );
        let exhausted = maho_ext_api::FallbackExhausted {
            resume_at: Some(hours(5)),
        };
        assert!(monitor.after_agent_settled(0.0, Some(exhausted)).is_none());
        assert!(!monitor.has_staged_recovery());
        let timer = monitor.armed_timer.unwrap();
        assert_eq!(timer.kind, GoalWaitKind::ProviderRetry);
        // The wake is the reset plus the margin: the 6 h wake cap of an ordinary provider backoff does not apply.
        assert_eq!(timer.due_at_ms, (hours(5) + 1_000) as f64);
        assert!(monitor.limit_wait);
        assert!(
            monitor
                .take_due_continuation(hours(5) as f64, true, false)
                .is_none()
        );
        let due = monitor
            .take_due_continuation((hours(5) + 1_000) as f64, true, false)
            .unwrap();
        assert_eq!(
            due.path,
            crate::continuation::GoalContinuationPath::ProviderRecovery
        );
        // It resumes once: nothing is armed again.
        assert!(monitor.armed_timer.is_none());
        assert!(monitor.after_agent_settled(0.0, None).is_none());
        assert!(monitor.armed_timer.is_none());
    }
    // senpi#4085: a ladder that named no reset, or whose reset already passed, re-checks on the provider backoff, which
    // doubles with every spent ladder.
    #[test]
    fn a_spent_ladder_without_a_future_reset_rechecks_on_the_provider_backoff() {
        let base = crate::provider_retry::PROVIDER_RETRY_BASE_MS as f64;
        for resume_at in [None, Some(500)] {
            let mut monitor = MonitorAwareGoalContinuation::default();
            monitor.sync_goal(Some(&active_goal()));
            let exhausted = Some(maho_ext_api::FallbackExhausted { resume_at });
            assert!(monitor.after_agent_settled(10_000.0, exhausted).is_none());
            assert_eq!(monitor.armed_timer.unwrap().due_at_ms, 10_000.0 + base);
            assert!(monitor.after_agent_settled(10_000.0, exhausted).is_none());
            assert_eq!(
                monitor.armed_timer.unwrap().due_at_ms,
                10_000.0 + 2.0 * base
            );
        }
    }
    #[test]
    fn a_spent_ladder_arms_nothing_for_a_goal_that_is_not_active() {
        let exhausted = Some(maho_ext_api::FallbackExhausted { resume_at: None });
        let mut monitor = MonitorAwareGoalContinuation::default();
        assert!(monitor.after_agent_settled(0.0, exhausted).is_none());
        assert!(monitor.armed_timer.is_none());
        let mut paused = active_goal();
        paused.status = crate::types::GoalStatus::Paused;
        monitor.sync_goal(Some(&paused));
        assert!(monitor.after_agent_settled(0.0, exhausted).is_none());
        assert!(monitor.armed_timer.is_none());
    }
    // senpi#4085: a limit that outlasts its re-checks parks the goal, still active, until input; a turn that ends
    // without a provider error starts the re-checks over.
    #[test]
    fn a_limit_that_outlasts_its_rechecks_parks_the_goal_until_input() {
        let limit = crate::provider_retry::GOAL_LIMIT_WAIT_WAKE_LIMIT;
        let exhausted = Some(maho_ext_api::FallbackExhausted { resume_at: None });
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.sync_goal(Some(&active_goal()));
        for wake in 1..=limit {
            assert!(monitor.after_agent_settled(0.0, exhausted).is_none());
            assert!(monitor.armed_timer.is_some(), "re-check {wake} is armed");
            assert_eq!(monitor.take_limit_wait_parked(), None);
        }
        assert!(monitor.after_agent_settled(0.0, exhausted).is_none());
        assert!(monitor.armed_timer.is_none());
        assert_eq!(monitor.take_limit_wait_parked().as_deref(), Some("g"));
        assert_eq!(monitor.take_limit_wait_parked(), None);

        monitor.reset_provider_retry_backoff();
        assert!(!monitor.limit_wait);
        assert!(monitor.after_agent_settled(0.0, exhausted).is_none());
        assert!(monitor.armed_timer.is_some());
    }
    #[test]
    fn system_settlement_takes_precedence_and_consumes_both_staged_routes() {
        let goal:crate::types::Goal=serde_json::from_value(serde_json::json!({"id":"g","threadId":"s","objective":"work","status":"active","tokensUsed":0,"timeUsedSeconds":0,"createdAt":0,"updatedAt":0})).unwrap();
        let event = maho_core::agent_abort_provenance::AgentEndEvent {
            messages: Vec::new(),
            will_retry: false,
            aborted: true,
            abort_source: Some(maho_ext_api::AbortSource::System),
        };
        let pending = PendingGoalRecovery {
            context: crate::test_context::context(),
            goal,
            event,
        };
        let mut monitor = MonitorAwareGoalContinuation {
            pending_system_recovery: Some(pending.clone()),
            pending_provider_recovery: Some(pending),
            ..Default::default()
        };
        assert_eq!(
            monitor.after_agent_settled(0.0, None).unwrap().0,
            crate::continuation::GoalContinuationPath::SystemRecovery
        );
        assert!(monitor.after_agent_settled(0.0, None).is_none());
    }
    #[test]
    fn system_recovery_requires_error_and_reset_discards_staged_recovery() {
        let goal:crate::types::Goal=serde_json::from_value(serde_json::json!({"id":"g","threadId":"s","objective":"work","status":"active","tokensUsed":0,"timeUsedSeconds":0,"createdAt":0,"updatedAt":0})).unwrap();
        let context = crate::test_context::context();
        let mut assistant =
            maho_ai::providers::faux::faux_assistant_message("", Default::default());
        assistant.stop_reason = maho_ai::types::StopReason::Error;
        assistant.usage.cache_read = 120;
        assistant.usage.cache_write = 30;
        let event = maho_core::agent_abort_provenance::AgentEndEvent {
            messages: vec![maho_agent::types::AgentMessage::Llm(
                maho_ai::types::Message::Assistant(std::sync::Arc::new(assistant)),
            )],
            will_retry: false,
            aborted: true,
            abort_source: Some(maho_ext_api::AbortSource::System),
        };
        let mut monitor = MonitorAwareGoalContinuation::default();
        assert!(
            monitor
                .after_system_abort(&context, Some(&goal), &event, 0.0, 270.0, 1000.0)
                .is_none()
        );
        assert_eq!(
            monitor.after_agent_settled(0.0, None).unwrap().0,
            crate::continuation::GoalContinuationPath::SystemRecovery
        );
        monitor.after_provider_failure(&context, Some(&goal), &event);
        monitor.reset_continuation_state();
        assert!(monitor.after_agent_settled(0.0, None).is_none());
        monitor.set_wake_source_count("task", 1.0, &[], 0.0, 1000.0);
        let schedule = monitor
            .after_system_abort(&context, Some(&goal), &event, 0.0, 270.0, 1000.0)
            .unwrap();
        assert_eq!(schedule.cache.unwrap().cached_tokens, 150.0);
        assert!(monitor.after_agent_settled(0.0, None).is_none());
    }
    #[test]
    fn restored_schedule_publishes_event_without_duplicate_card() {
        use maho_ext_api::*;
        let api = ExtensionApi::new(
            LoadedExtension::new("goal", "/tmp".into(), SourceInfo::default()),
            ExtensionSessionProfile::default(),
            EventBus::default(),
            ExtensionRuntime::default(),
        );
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = seen.clone();
        let _subscription = api.events.on(
            GOAL_CONTINUATION_SCHEDULED_EVENT,
            std::sync::Arc::new(move |data| captured.lock().unwrap().push(data.clone())),
        );
        let schedule = crate::cache_warm::create_goal_cache_warm_schedule_data(
            "g".into(),
            1000.0,
            0.0,
            4.0,
            1.0,
            BTreeMap::from([("task".into(), 1.0)]),
            None,
        );
        publish_monitor_schedule(&api, &schedule, false).unwrap();
        assert_eq!(
            *seen.lock().unwrap(),
            vec![serde_json::to_value(schedule).unwrap()]
        );
    }
    #[test]
    fn due_backstop_is_single_use_and_requires_idle_live_source_unless_draining() {
        let goal:crate::types::Goal=serde_json::from_value(serde_json::json!({"id":"g","threadId":"s","objective":"work","status":"active","tokensUsed":0,"timeUsedSeconds":0,"createdAt":0,"updatedAt":0})).unwrap();
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.sync_goal(Some(&goal));
        monitor.arm_timer(GoalWaitKind::Monitor, 1000.0, 1000.0, false, 0.0);
        assert!(monitor.take_due_continuation(999.0, true, false).is_none());
        assert!(monitor.armed_timer.is_some());
        assert!(monitor.take_due_continuation(1000.0, true, false).is_none());
        assert!(monitor.armed_timer.is_none());
        monitor.arm_timer(GoalWaitKind::Monitor, 1000.0, 1000.0, true, 0.0);
        let due = monitor.take_due_continuation(1000.0, true, false).unwrap();
        assert!(due.drain_fire);
        assert_eq!(
            due.path,
            crate::continuation::GoalContinuationPath::MonitorDelayed
        );
        assert!(monitor.take_due_continuation(1000.0, true, false).is_none());
        monitor.arm_timer(GoalWaitKind::UserGrace, 1000.0, 1000.0, false, 0.0);
        assert!(
            monitor
                .take_due_continuation(1000.0, false, false)
                .is_none()
        );
    }
    #[test]
    fn restored_backstop_preserves_iteration_cache_and_original_due_time() {
        let goal:crate::types::Goal=serde_json::from_value(serde_json::json!({"id":"g","threadId":"s","objective":"work","status":"active","tokensUsed":0,"timeUsedSeconds":0,"createdAt":0,"updatedAt":0})).unwrap();
        let parked = crate::parked_wait::ParkedGoalWait {
            iteration: 4.0,
            delay_ms: 270_000.0,
            due_at_ms: 300_000.0,
            cache: Some(crate::cache_warm::GoalCacheWarmMetrics {
                ttl_seconds: Some(300.0),
                cache_lifetime: None,
                cached_tokens: 1000.0,
                estimated_saved_usd: None,
            }),
        };
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.wake_sources.insert("senpi-task".into(), 1.0);
        let schedule = monitor
            .rearm_monitor_backstop(&goal, Some(&parked), 200_000.0, 270.0, 30_000.0, None)
            .unwrap();
        assert_eq!(schedule.iteration, 4.0);
        assert_eq!(schedule.due_at_ms, 300_000.0);
        assert_eq!(schedule.cache, parked.cache);
        assert_eq!(monitor.armed_timer.unwrap().due_at_ms, 300_000.0);
        assert!(
            monitor
                .rearm_monitor_backstop(&goal, None, 200_000.0, 270.0, 30_000.0, None)
                .is_none()
        );
    }
    #[test]
    fn stopped_goal_cancels_wait_and_changed_identity_resets_repetition() {
        let mut goal:crate::types::Goal=serde_json::from_value(serde_json::json!({"id":"g","threadId":"s","objective":"work","status":"active","tokensUsed":0,"timeUsedSeconds":0,"createdAt":0,"updatedAt":0})).unwrap();
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.sync_goal(Some(&goal));
        monitor.record_assistant_output("same", false);
        monitor.sync_goal(Some(&goal));
        assert_eq!(monitor.recent_normalized_output_hashes.len(), 1);
        goal.id = "next".into();
        monitor.sync_goal(Some(&goal));
        assert!(monitor.recent_normalized_output_hashes.is_empty());
        monitor.arm_timer(GoalWaitKind::Monitor, 1000.0, 1000.0, false, 0.0);
        goal.status = crate::types::GoalStatus::Blocked;
        monitor.sync_goal(Some(&goal));
        assert!(monitor.armed_timer.is_none());
    }
    #[test]
    fn overlapping_rejected_inputs_preserve_original_deadline() {
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.arm_timer(GoalWaitKind::Monitor, 1000.0, 1000.0, false, 0.0);
        monitor.hold_direct_input("a", 100.0);
        monitor.hold_direct_input("b", 200.0);
        monitor.resolve_direct_input("a", false, 300.0);
        assert!(monitor.armed_timer.is_none());
        monitor.resolve_direct_input("b", false, 400.0);
        assert_eq!(monitor.armed_timer.unwrap().due_at_ms, 1000.0);
    }
    #[test]
    fn accepted_input_cancels_held_wait() {
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.arm_timer(GoalWaitKind::Monitor, 1000.0, 1000.0, false, 0.0);
        monitor.scheduled_cache = Some(crate::cache_warm::create_goal_cache_warm_schedule_data(
            "g".into(),
            1000.0,
            0.0,
            1.0,
            0.0,
            BTreeMap::new(),
            None,
        ));
        monitor.hold_direct_input("a", 100.0);
        monitor.resolve_direct_input("a", true, 200.0);
        assert!(monitor.held_timer.is_none() && monitor.armed_timer.is_none());
        assert!(monitor.scheduled_cache.is_none());
        assert!(monitor.ended_turn_was_user_initiated);
    }
    #[test]
    fn earliest_question_deadline_overrides_count_heuristic() {
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.note_ask_user_wait(2.0, &[9000.0, 5000.0], 1000.0, 30_000.0);
        monitor.wake_sources.insert("ask-user".into(), 2.0);
        assert_eq!(monitor.ask_user_wait_ms(2000.0, 30_000.0), Some(3000.0));
    }
    #[test]
    fn expired_question_deadline_uses_another_idle_window() {
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.note_ask_user_wait(1.0, &[1000.0], 0.0, 30_000.0);
        monitor.wake_sources.insert("ask-user".into(), 1.0);
        assert_eq!(monitor.ask_user_wait_ms(2000.0, 30_000.0), Some(30_000.0));
    }
    #[test]
    fn final_channel_drain_arms_one_second_resume() {
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.set_wake_source_count("task", 1.0, &[], 0.0, 30_000.0);
        monitor.arm_timer(GoalWaitKind::Monitor, 30_000.0, 30_000.0, false, 0.0);
        assert_eq!(
            monitor.set_wake_source_count("task", 0.0, &[], 500.0, 30_000.0),
            WakeSourceChange::Drained
        );
        assert_eq!(
            monitor.armed_timer.unwrap(),
            ArmedTimer {
                kind: GoalWaitKind::Monitor,
                due_at_ms: 1500.0,
                total_ms: 1000.0,
                drain_fire: true
            }
        );
    }
    #[test]
    fn channel_drain_during_admission_waits_for_rejection() {
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.set_wake_source_count("task", 1.0, &[], 0.0, 30_000.0);
        monitor.arm_timer(GoalWaitKind::Monitor, 30_000.0, 30_000.0, false, 0.0);
        monitor.hold_direct_input("input", 100.0);
        monitor.set_wake_source_count("task", 0.0, &[], 500.0, 30_000.0);
        assert!(monitor.armed_timer.is_none());
        monitor.resolve_direct_input("input", false, 700.0);
        assert_eq!(monitor.armed_timer.unwrap().due_at_ms, 1500.0);
    }
    #[test]
    fn tool_progress_clears_repetition_window() {
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.record_assistant_output("same", false);
        monitor.record_assistant_output("same", false);
        monitor.record_assistant_output("same", true);
        assert!(monitor.recent_normalized_output_hashes.is_empty());
    }
    #[test]
    fn output_history_retains_only_three_nonempty_turns() {
        let mut monitor = MonitorAwareGoalContinuation::default();
        for text in ["a", "b", "c", "d", " "] {
            monitor.record_assistant_output(text, false);
        }
        assert_eq!(
            monitor.recent_normalized_output_hashes,
            ["b", "c", "d"].map(crate::continuation::hash_assistant_text)
        );
    }
    #[test]
    fn user_turn_is_exempt_from_toolless_streak() {
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.note_user_prompt();
        monitor.record_toolless_continuation_turn("g", false);
        assert_eq!(monitor.toolless_continuation_streak, 0);
        monitor.note_continuation_started();
        monitor.record_toolless_continuation_turn("g", false);
        assert_eq!(monitor.toolless_continuation_streak, 1);
    }
    #[test]
    fn tool_effect_seeds_then_counts_only_new_effects() {
        let turn = |text: &str| {
            let result: maho_ai::types::ToolResultMessage = serde_json::from_value(
                serde_json::json!({"role":"toolResult","toolCallId":"c","toolName":"read","content":[{"type":"text","text":text}],"isError":false,"timestamp":0}),
            )
            .unwrap();
            vec![maho_agent::types::AgentMessage::Llm(
                maho_ai::types::Message::ToolResult(result),
            )]
        };
        let mut monitor = MonitorAwareGoalContinuation::default();
        assert!(!monitor.record_tool_effect(&turn("a")));
        assert!(monitor.record_tool_effect(&turn("b")));
        assert!(!monitor.record_tool_effect(&turn("a")));
        monitor.reset_continuation_state();
        assert!(!monitor.record_tool_effect(&turn("c")));
    }
}
