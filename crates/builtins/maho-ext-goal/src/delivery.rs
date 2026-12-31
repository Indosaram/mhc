use crate::{
    continuation::*,
    runtime::GoalRuntime,
    types::{Goal, GoalStatus},
};
use maho_ext_api::{ExtensionApi, ExtensionContext, ExtensionEvent, ExtensionFailure};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

pub const TODO_WAITING_STATUS_KEY: &str = "todo-waiting";

pub struct GoalDelivery {
    runtime: Arc<GoalRuntime>,
    reference: crate::accounting_hooks::GoalStoreReference,
    now: Arc<dyn Fn() -> f64 + Send + Sync>,
    api: Arc<ExtensionApi>,
    pending: Arc<AtomicBool>,
    admission: tokio::sync::Mutex<()>,
    timer: tokio::sync::Mutex<crate::monitor_timer::GoalContinuationTimer>,
    wait: tokio::sync::Mutex<crate::wait_ticker::GoalWaitTicker>,
    context: Mutex<Option<ExtensionContext>>,
    subscriptions: Mutex<Vec<maho_ext_api::BusSubscription>>,
    todo_backstop: Mutex<crate::todo_owed_backstop::TodoOwedBackstop>,
    pub lifecycle: Arc<crate::lifecycle_facts::GoalLifecycleCollector>,
    neutral_lifecycle: Mutex<Option<Arc<maho_ext_api::goal_lifecycle::GoalLifecycleService>>>,
    last_facts: Arc<Mutex<Option<crate::lifecycle_facts::GoalLifecycleFacts>>>,
    last_agent_end: Arc<Mutex<Option<maho_core::agent_abort_provenance::AgentEndEvent>>>,
    last_todo_outcome: Arc<Mutex<Option<String>>>,
    /// The id of an entry such that no entry on the branch up to and including it holds a
    /// non-empty todo state, as of the last `agent_end` (see `agent_end_branch`).
    todo_free_through: Mutex<Option<String>>,
    /// This generation showed the `goal-wake` footer; default mode never touches it otherwise.
    goal_wake_footer: AtomicBool,
}
impl GoalDelivery {
    pub fn new(
        runtime: Arc<GoalRuntime>,
        reference: crate::accounting_hooks::GoalStoreReference,
        now: Arc<dyn Fn() -> f64 + Send + Sync>,
        api: &ExtensionApi,
    ) -> Self {
        Self {
            runtime,
            reference,
            now: now.clone(),
            api: Arc::new(ExtensionApi::new(
                api.registered.clone(),
                api.profile.clone(),
                api.events.clone(),
                api.runtime.clone(),
            )),
            pending: Arc::new(AtomicBool::new(false)),
            admission: Default::default(),
            timer: Default::default(),
            wait: tokio::sync::Mutex::new(crate::wait_ticker::GoalWaitTicker::new(
                Arc::new(|ctx, status| {
                    if ctx.has_ui {
                        ctx.ui
                            .set_status(crate::wait_ticker::GOAL_WAIT_STATUS_KEY, status);
                    }
                    Ok(())
                }),
                now,
            )),
            context: Mutex::new(None),
            subscriptions: Mutex::new(Vec::new()),
            todo_backstop: Default::default(),
            lifecycle: Default::default(),
            neutral_lifecycle: Default::default(),
            last_facts: Default::default(),
            last_agent_end: Default::default(),
            last_todo_outcome: Default::default(),
            todo_free_through: Mutex::new(None),
            goal_wake_footer: AtomicBool::new(false),
        }
    }
    pub fn goal_wake_state(&self) -> Result<crate::goal_wake::GoalWakeState, ExtensionFailure> {
        Ok(self
            .runtime
            .monitor
            .lock()
            .map_err(failure)?
            .goal_wake_state())
    }
    pub async fn set_goal_wake_mode(
        self: &Arc<Self>,
        ctx: &ExtensionContext,
        mode: crate::goal_wake::GoalWakeMode,
    ) -> Result<(), ExtensionFailure> {
        self.api.append_entry(
            crate::goal_wake::GOAL_WAKE_MODE_ENTRY_TYPE,
            Some(crate::goal_wake::goal_wake_mode_entry_data(
                mode,
                ctx.session_manager.session_id(),
            )),
        )?;
        self.runtime
            .monitor
            .lock()
            .map_err(failure)?
            .set_goal_wake_mode(mode, (self.now)());
        self.reconcile(ctx).await
    }
    fn render_goal_wake_footer(&self, ctx: &ExtensionContext) -> Result<(), ExtensionFailure> {
        let text = crate::goal_wake::goal_wake_status_text(&self.goal_wake_state()?);
        let shown = ctx.has_ui && text.is_some();
        if (self.goal_wake_footer.swap(shown, Ordering::AcqRel) || shown) && ctx.has_ui {
            ctx.ui
                .set_status(crate::goal_wake::GOAL_WAKE_STATUS_KEY, text.as_deref());
        }
        Ok(())
    }
    /// `session_tree` in goal/index.ts: a tree move restarts the todo-owed reminder chain.
    pub fn reset_todo_chain(&self) {
        self.todo_backstop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .reset_chain();
    }
    pub fn queue_callback(self: &Arc<Self>) -> crate::command_registration::QueueGoalContinuation {
        let owner = self.clone();
        Arc::new(move |ctx, goal| {
            let owner = owner.clone();
            Box::pin(async move {
                owner
                    .queue(ctx, goal, GoalContinuationPath::SessionStart)
                    .await
            })
        })
    }
    async fn queue(
        &self,
        ctx: &ExtensionContext,
        goal: &Goal,
        path: GoalContinuationPath,
    ) -> Result<(), ExtensionFailure> {
        self.queue_waiting_out_limit(ctx, goal, path, false).await
    }
    /// `queueGoalContinuationForCurrentSession(..., limitWait)`: `session_limit_wait` marks a session-start wake that
    /// re-checks a limit the goal is waiting out: the wake of a session opened, or of a hold released, in the middle of
    /// that wait (senpi#4085).
    async fn queue_waiting_out_limit(
        &self,
        ctx: &ExtensionContext,
        goal: &Goal,
        path: GoalContinuationPath,
        session_limit_wait: bool,
    ) -> Result<(), ExtensionFailure> {
        let _admission = self.admission.lock().await;
        let current = crate::store::read_goal(&(self.reference)(ctx)).map_err(failure)?;
        let Some(goal) = current
            .as_ref()
            .filter(|current| current.id == goal.id && current.status == GoalStatus::Active)
        else {
            return Ok(());
        };
        // Unattended: record the wake in the held ledger instead of admitting a continuation.
        if ctx.engine_turns_held()? {
            ctx.note_held_wake("goal")?;
            return Ok(());
        }
        let branch = ctx.session_manager.get_branch();
        let todos = crate::todo_gate::branch_todos(&branch);
        let open = todos
            .iter()
            .filter(|todo| maho_ext_todotools::todo_format::is_incomplete_todo(todo))
            .count();
        let assistant = crate::lifecycle_helpers::last_assistant_from_entries(&branch);
        let signature = build_goal_continuation_signature(
            goal,
            open,
            todos.len(),
            &hash_assistant_text(&crate::lifecycle_helpers::last_assistant_text_from_entries(
                &branch,
            )),
        );
        let monitor_wake = path == GoalContinuationPath::MonitorDelayed;
        let (hashes, streak, lengths, limit_wait, idle_replies, question_wakes, wait_look) = {
            let mut monitor = self.runtime.monitor.lock().map_err(failure)?;
            if path == GoalContinuationPath::SessionStart {
                monitor.reset_idle_counts();
            }
            let question_wakes = if monitor_wake {
                monitor.note_ask_user_wake()
            } else {
                0
            };
            (
                monitor.recent_normalized_output_hashes.clone(),
                monitor.toolless_continuation_streak,
                monitor
                    .consecutive_length_recoveries
                    .get(&goal.id)
                    .copied()
                    .unwrap_or(0),
                monitor.limit_wait,
                monitor.idle_reply_streak,
                question_wakes,
                monitor_wake
                    && !monitor.is_channel_look()
                    && monitor.has_active_wake_sources()
                    && !monitor.question_pending(),
            )
        };
        let input = GoalContinuationInput {
            goal: Some(goal),
            is_idle: ctx.is_idle(),
            has_pending_messages: ctx.has_pending_messages()?,
            path,
            last_stop_reason: assistant.as_ref().map(|message| message.stop_reason),
            last_turn_was_malformed_tool_use: assistant
                .as_ref()
                .is_some_and(is_malformed_tool_use_turn),
            consecutive_continuations: goal.consecutive_continuations.unwrap_or(0),
            last_continuation_signature: goal.last_continuation_signature.as_deref(),
            current_signature: Some(&signature),
            consecutive_length_recoveries: lengths,
            recent_normalized_output_hashes: &hashes,
            toolless_continuation_streak: streak,
            continuation_pending: self.pending.load(Ordering::Acquire),
            last_turn_stuck_on_context_overflow:
                crate::lifecycle_helpers::is_last_turn_stuck_on_context_overflow(
                    ctx,
                    assistant.as_ref(),
                ),
            // The armed provider retry that fired waits out a usage or rate limit (senpi#4085).
            limit_wait: (path == GoalContinuationPath::ProviderRecovery && limit_wait)
                || (path == GoalContinuationPath::SessionStart && session_limit_wait),
            idle_reply_streak: idle_replies,
            ask_user_wait_wakes: question_wakes,
            wait_look,
        };
        let (recorded, verdict) = crate::lifecycle_helpers::admit_and_report_goal_continuation(
            &self.api,
            ctx,
            &(self.reference)(ctx),
            &input,
            ((self.now)() / 1000.0).floor() as u64,
        )
        .await?;
        if let (Some(recorded), Ok(verdict)) = (
            recorded.as_ref(),
            crate::monitor_continuation_types::ContinuingGoalContinuationVerdict::try_from(verdict),
        ) {
            self.pending.store(true, Ordering::Release);
            let branch = ctx.session_manager.get_branch();
            let todos = crate::todo_gate::branch_todo_state(&branch).phases;
            let (content, repeatable_text) = {
                let mut monitor = self.runtime.monitor.lock().map_err(failure)?;
                monitor.note_wake_admitted(monitor_wake, wait_look);
                if verdict.prompt == ContinuationPrompt::Minimal {
                    *monitor
                        .consecutive_length_recoveries
                        .entry(goal.id.clone())
                        .or_default() += 1;
                }
                let content = monitor.build_continuation_content(&self.api, ctx, recorded, verdict);
                let repeatable_text = monitor.repeatable_instructions(recorded, &todos, &content);
                (content, repeatable_text)
            };
            if let Err(error) = crate::lifecycle_helpers::queue_hidden_goal_prompt(
                &self.api,
                content,
                &repeatable_text,
            ) {
                self.pending.store(false, Ordering::Release);
                return Err(error);
            }
        }
        self.runtime
            .sync_continuation_goal(ctx, recorded.as_ref())
            .await
    }
    /// The wake of a released hold (`held_wakes_released` in goal/index.ts) reads the branch again: the goal may have
    /// been waiting out a limit when the hold was taken, and the wake then re-checks that limit instead of spending
    /// continuation budget (senpi#4085).
    async fn queue_released_wake(
        &self,
        ctx: &ExtensionContext,
        goal: &Goal,
    ) -> Result<(), ExtensionFailure> {
        let trailing = crate::session_start_continuation::read_trailing_goal_continuations(
            &ctx.session_manager.get_branch(),
        );
        self.queue_waiting_out_limit(
            ctx,
            goal,
            GoalContinuationPath::SessionStart,
            trailing.waiting_out_limit,
        )
        .await
    }
    /// `#armLimitWait`'s park: a limit that outlasted its re-checks leaves the goal active but waiting for input.
    ///
    /// ADAPTATION(goal/monitor-continuation.ts): upstream's notice also names a sign-in and an account block reset as
    /// ways back, which wake the wait through the provider account events (`accounts_changed` with a remedy); mhc's
    /// `ExtensionEvent` carries no account event, so input is the only way back and the notice says so.
    fn announce_limit_wait_parked(&self, ctx: &ExtensionContext, goal_id: &str) {
        self.api.events.emit(
            crate::monitor_continuation::GOAL_LIMIT_WAIT_PARKED_EVENT,
            &serde_json::json!({
                "goalId": goal_id,
                "wakes": crate::provider_retry::GOAL_LIMIT_WAIT_WAKE_LIMIT,
            }),
        );
        if ctx.has_ui {
            ctx.ui.notify(
                &format!(
                    "Goal paused: the provider kept refusing for a usage limit through {} re-checks. It resumes on your next message.",
                    crate::provider_retry::GOAL_LIMIT_WAIT_WAKE_LIMIT
                ),
                maho_ext_api::NotificationType::Warning,
            );
        }
    }
    async fn backstop(
        &self,
        ctx: &ExtensionContext,
        goal: &Goal,
        parked: Option<&crate::parked_wait::ParkedGoalWait>,
    ) -> Result<(), ExtensionFailure> {
        let seconds = ctx.get_prompt_cache_goal_backstop_max_seconds()?;
        let minutes = ctx.get_ask_user_settings()?.timeout_minutes;
        let question = if minutes.is_finite() && minutes > 0.0 {
            minutes * 60000.0
        } else {
            1800000.0
        };
        // PERF-DIVERGENCE(senpi goal delivery): upstream clones the whole branch to find the last assistant message; we fetch only the branch tail up to the newest parseable assistant message. The selected message is identical.
        let (_, tail) = ctx
            .session_manager
            .get_branch_tail(0, &mut |data: &serde_json::Value| {
                data.get("type").and_then(serde_json::Value::as_str) == Some("message")
                    && data.get("message").is_some_and(|message| {
                        message.get("role").and_then(serde_json::Value::as_str) == Some("assistant")
                            && serde_json::from_value::<maho_ai::types::AssistantMessage>(
                                message.clone(),
                            )
                            .is_ok()
                    })
            });
        let usage = crate::lifecycle_helpers::last_assistant_from_entries(&tail).map(|message| {
            (
                message.usage.cache_read as f64,
                message.usage.cache_write as f64,
            )
        });
        let cache = crate::cache_warm::estimate_cache_warm_metrics(
            ctx.model.as_ref(),
            &maho_support::utf8_env().into_iter().collect(),
            usage,
        );
        let schedule = self
            .runtime
            .monitor
            .lock()
            .map_err(failure)?
            .rearm_monitor_backstop(goal, parked, (self.now)(), seconds, question, cache);
        if let Some(schedule) = schedule {
            crate::monitor_continuation::publish_monitor_schedule(
                &self.api,
                &schedule,
                parked.is_none(),
            )?;
        }
        Ok(())
    }
    pub async fn reconcile(
        self: &Arc<Self>,
        ctx: &ExtensionContext,
    ) -> Result<(), ExtensionFailure> {
        let weak = Arc::downgrade(self);
        let context = ctx.clone();
        self.timer
            .lock()
            .await
            .sync_monitor(
                self.runtime.monitor.clone(),
                self.now.clone(),
                ctx.clone(),
                Arc::new(move |due| {
                    let owner = weak.upgrade();
                    let ctx = context.clone();
                    Box::pin(async move {
                        if let Some(owner) = owner {
                            let sources = owner
                                .runtime
                                .monitor
                                .lock()
                                .map_err(failure)?
                                .wake_sources
                                .clone();
                            crate::monitor_continuation::publish_monitor_resume(
                                &owner.api, &due, &sources,
                            )?;
                            // A wake source armed during the grace owns the resumption: wait on it.
                            if due.path == GoalContinuationPath::UserGrace
                                && sources.values().any(|count| *count > 0.0)
                            {
                                owner.backstop(&ctx, &due.goal, None).await?;
                                owner.spawn_reconcile(ctx);
                                return Ok(());
                            }
                            owner.queue(&ctx, &due.goal, due.path).await?;
                            owner.wait.lock().await.stop().await?;
                        }
                        Ok(())
                    })
                }),
            )
            .await?;
        let (timer, counts) = {
            let monitor = self.runtime.monitor.lock().map_err(failure)?;
            (
                monitor.next_fire().and(monitor.armed_timer),
                monitor.wake_sources.clone(),
            )
        };
        self.render_goal_wake_footer(ctx)?;
        let mut wait = self.wait.lock().await;
        if let Some(timer) = timer.filter(|_| ctx.has_ui) {
            wait.sync(
                ctx.clone(),
                crate::wait_progress::GoalWaitLabelInput {
                    kind: timer.kind,
                    remaining_ms: (timer.due_at_ms - (self.now)()).max(0.0),
                    total_ms: timer.total_ms,
                    channel_counts: counts,
                },
            )
            .await?;
        } else {
            wait.stop().await?;
        }
        Ok(())
    }
    /// Arms the timer from inside its own delivery, which `reconcile` would otherwise cancel and wait for.
    fn spawn_reconcile(self: &Arc<Self>, ctx: ExtensionContext) {
        let owner = self.clone();
        tokio::spawn(async move {
            if let Err(error) = owner.reconcile(&ctx).await
                && !crate::stale_context::is_stale_extension_context_error(&error)
            {
                ctx.ui
                    .notify(&error.message, maho_ext_api::NotificationType::Error);
            }
        });
    }
    fn subscribe(self: &Arc<Self>, ctx: &ExtensionContext) {
        *self
            .context
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ctx.clone());
        let executor = tokio::runtime::Handle::current();
        let mut subscriptions = self
            .subscriptions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        subscriptions.clear();
        for event in [
            "terminal_monitor_state",
            "wake_source_state",
            "continuation_hold_state",
            crate::store_changed_event::GOAL_STORE_CHANGED_EVENT,
        ] {
            let owner = Arc::downgrade(self);
            let executor = executor.clone();
            subscriptions.push(self.api.events.on(
                event,
                Arc::new(move |data| {
                    let Some(owner) = owner.upgrade() else {
                        return;
                    };
                    let context = owner
                        .context
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    let data = data.clone();
                    executor.spawn(async move {
                        let Some(ctx) = context else {
                            return;
                        };
                        if owner
                            .context
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .as_ref()
                            .is_none_or(|active| {
                                active.session_manager.session_id()
                                    != ctx.session_manager.session_id()
                            })
                        {
                            return;
                        }
                        let result = async {
                            if event == crate::store_changed_event::GOAL_STORE_CHANGED_EVENT
                                && crate::store_changed_event::is_goal_store_changed_event(&data)
                                && let Some(goal) = owner
                                    .runtime
                                    .store_changed_with_context(
                                        &crate::store_changed_event::GoalStoreChangedEvent {
                                            thread_id: data["threadId"]
                                                .as_str()
                                                .unwrap_or("")
                                                .into(),
                                            ctx: Some(ctx.clone()),
                                        },
                                    )
                                    .await?
                            {
                                owner
                                    .queue(&ctx, &goal, GoalContinuationPath::SessionStart)
                                    .await?;
                            }
                            owner.reconcile(&ctx).await
                        }
                        .await;
                        if let Err(error) = result
                            && !crate::stale_context::is_stale_extension_context_error(&error)
                        {
                            ctx.ui
                                .notify(&error.message, maho_ext_api::NotificationType::Error);
                        }
                    });
                }),
            ));
        }
    }
    pub async fn event(
        self: &Arc<Self>,
        event: &ExtensionEvent,
        ctx: &ExtensionContext,
        goal: Option<&Goal>,
    ) -> Result<(), ExtensionFailure> {
        // Pin goal/index.ts session_start/session_tree/agent_start: the todo-waiting footer status
        // describes only the turn that just ended, so every new turn or branch change clears it.
        if matches!(
            event,
            ExtensionEvent::SessionStart(_)
                | ExtensionEvent::SessionTree { .. }
                | ExtensionEvent::AgentStart
        ) {
            ctx.ui.set_status(TODO_WAITING_STATUS_KEY, None);
        }
        match event {
            ExtensionEvent::SessionTree { .. } => {
                self.todo_backstop.lock().map_err(failure)?.reset_chain();
                *self.todo_free_through.lock().map_err(failure)? = None;
                return Ok(());
            }
            ExtensionEvent::SessionStart(start) => {
                let mode = crate::goal_wake::read_goal_wake_mode_from_session(
                    ctx.session_manager.as_ref(),
                    ctx.session_manager.session_id(),
                );
                self.runtime
                    .monitor
                    .lock()
                    .map_err(failure)?
                    .set_goal_wake_mode(mode, (self.now)());
                let neutral = maho_ext_api::goal_lifecycle::goal_lifecycle_service(
                    ctx.session_manager.session_id(),
                );
                let publish = neutral.clone();
                let events = self.api.events.clone();
                let session_id = ctx.session_manager.session_id().to_owned();
                self.lifecycle
                    .on_goal_lifecycle_change(Arc::new(move |goal| {
                        publish.transition(goal.map(|goal| {
                            maho_ext_api::goal_lifecycle::LifecycleGoal {
                                id: goal.id.clone(),
                                status: match goal.status {
                                    GoalStatus::Active => "active",
                                    GoalStatus::Paused => "paused",
                                    GoalStatus::Blocked => "blocked",
                                    GoalStatus::Complete => "complete",
                                }
                                .into(),
                                continuation_stopped: goal.continuation_stopped_at.is_some(),
                            }
                        }));
                        events.emit(
                            "goal_lifecycle_facts",
                            &serde_json::json!({"sessionId":session_id,"goal":goal}),
                        );
                    }));
                *self.neutral_lifecycle.lock().map_err(failure)? = Some(neutral);
                self.lifecycle.goal_lifecycle_changed(goal);
                crate::lifecycle_facts::bind_session_lifecycle(
                    &(self.reference)(ctx),
                    &self.lifecycle,
                );
                self.todo_backstop.lock().map_err(failure)?.reset_chain();
                *self.todo_free_through.lock().map_err(failure)? = None;
                *self
                    .last_agent_end
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                *self
                    .last_todo_outcome
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                *self
                    .last_facts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                let reference = self.reference.clone();
                let context = ctx.clone();
                let monitor = self.runtime.monitor.clone();
                let pending = self.pending.clone();
                let now = self.now.clone();
                let last_agent_end = self.last_agent_end.clone();
                let last_todo_outcome = self.last_todo_outcome.clone();
                self.lifecycle.register_goal_lifecycle_collector(Arc::new(
                    move |restored_end: Option<
                        &maho_core::agent_abort_provenance::AgentEndEvent,
                    >,
                          changed_goal: Option<Option<&Goal>>| {
                        let goal = match changed_goal {
                            Some(None) => None,
                            Some(Some(goal)) => Some(goal.clone()),
                            None => crate::store::read_goal(&reference(&context)).unwrap_or_else(
                                |error| {
                                    maho_ext_api::diagnostic(&format!(
                                        "goal lifecycle read failed: {error}"
                                    ));
                                    None
                                },
                            ),
                        };
                        let last_end = last_agent_end
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clone();
                        let end = last_end.or_else(|| restored_end.cloned());
                        let todo_outcome = last_todo_outcome
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clone();
                        let input = if let Some(ref end_event) = end {
                            let monitor = monitor
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            let branch = context.session_manager.get_branch();
                            match crate::turn_end_liveness_report::collect_turn_end_liveness_input(
                                &context,
                                (end_event, &branch),
                                goal.as_ref(),
                                todo_outcome.as_deref(),
                                (
                                    crate::turn_end_liveness_report::deadline_stop_pending(&branch),
                                    pending.load(Ordering::Acquire),
                                ),
                                &monitor,
                                now() as i64,
                            ) {
                                Ok(input) => Some(input),
                                Err(error) => {
                                    maho_ext_api::diagnostic(&format!(
                                        "goal lifecycle collection failed: {error}"
                                    ));
                                    None
                                }
                            }
                        } else {
                            None
                        };
                        crate::lifecycle_facts::GoalLifecycleFacts {
                            goal,
                            input,
                            todo_outcome,
                        }
                    },
                ));
                self.pending.store(false, Ordering::Release);
                self.subscribe(ctx);
                if let Some(goal) = goal {
                    let reason = if start.reason == maho_ext_api::SessionReason::Resume {
                        "resume"
                    } else {
                        "startup"
                    };
                    if !self
                        .runtime
                        .maybe_prompt_resume_stopped_goal(
                            ctx,
                            reason,
                            Some(goal),
                            &self.queue_callback(),
                        )
                        .await?
                    {
                        let active = self
                            .runtime
                            .monitor
                            .lock()
                            .map_err(failure)?
                            .has_active_wake_sources();
                        if start.reason == maho_ext_api::SessionReason::Reload && active {
                            let parked = crate::parked_wait::find_parked_goal_wait(
                                &ctx.session_manager.get_branch(),
                                &goal.id,
                            );
                            self.backstop(ctx, goal, parked.as_ref()).await?;
                        } else {
                            let branch = ctx.session_manager.get_branch();
                            let trailing =
                                crate::session_start_continuation::read_trailing_goal_continuations(
                                    &branch,
                                );
                            if usize::try_from(GOAL_CONTINUATION_CAP)
                                .is_ok_and(|cap| trailing.counted >= cap)
                            {
                                self.runtime.arm_suppressed_load_resume().await;
                                ctx.ui.notify(&format!("Goal auto-continuation suppressed for this resumed session ({} historical continuations). Send a message to resume.", trailing.counted),maho_ext_api::NotificationType::Info);
                            } else {
                                // A run that ended on a provider error was waiting out its retry backoff, not cut by
                                // the restart: resume that wait, so the restart neither asks the provider again at
                                // once nor wakes every such session together (senpi#7449). Held engine turns ask
                                // nothing anyway; they keep the held wake the queue path records (senpi#3853).
                                let provider_failure = if matches!(
                                    start.reason,
                                    maho_ext_api::SessionReason::Startup
                                        | maho_ext_api::SessionReason::Resume
                                ) && !ctx.engine_turns_held()?
                                {
                                    crate::session_start_continuation::read_trailing_provider_failure(
                                        &branch,
                                    )
                                } else {
                                    None
                                };
                                if let Some(provider_failure) = provider_failure {
                                    self.runtime
                                        .monitor
                                        .lock()
                                        .map_err(failure)?
                                        .resume_provider_retry_after_restart(
                                            goal,
                                            &provider_failure,
                                            ctx.session_manager.session_id(),
                                            (self.now)(),
                                        );
                                } else {
                                    self.queue_waiting_out_limit(
                                        ctx,
                                        goal,
                                        GoalContinuationPath::SessionStart,
                                        trailing.waiting_out_limit,
                                    )
                                    .await?;
                                }
                            }
                        }
                    }
                }
            }
            ExtensionEvent::AgentStart if self.pending.swap(false, Ordering::AcqRel) => {
                self.runtime
                    .monitor
                    .lock()
                    .map_err(failure)?
                    .note_continuation_started();
            }
            ExtensionEvent::AgentEnd {
                messages,
                aborted,
                abort_source,
                will_retry,
            } => {
                let ended = maho_core::agent_abort_provenance::AgentEndEvent {
                    messages: messages.clone(),
                    aborted: aborted.unwrap_or(false),
                    abort_source: *abort_source,
                    will_retry: will_retry.unwrap_or(false),
                };
                if ended.aborted
                    && ended.abort_source == Some(maho_ext_api::AbortSource::User)
                    && crate::stop_pause::stop_hold_live(ctx)
                    && let Some(goal) = goal.filter(|goal| goal.status == GoalStatus::Paused)
                {
                    crate::stop_pause::mark_stop_paused(&self.api, &goal.id)?;
                }
                if crate::agent_end_continuation::goal_agent_end_route(goal, &ended)
                    == crate::agent_end_continuation::GoalAgentEndRoute::AgentEnd
                    && should_queue_goal_continuation_after_agent_end(
                        goal,
                        ctx.has_pending_messages()?,
                        messages,
                    )
                    && let Some(goal) = goal.filter(|goal| goal.status == GoalStatus::Active)
                {
                    let (sources, user, (tool_effect, human_input)) = {
                        let mut monitor = self.runtime.monitor.lock().map_err(failure)?;
                        (
                            monitor.has_active_wake_sources(),
                            monitor.ended_turn_was_user_initiated,
                            std::mem::take(&mut monitor.last_turn_progress),
                        )
                    };
                    let branch = ctx.session_manager.get_branch();
                    let todos = crate::todo_gate::branch_todos(&branch);
                    let open = todos
                        .iter()
                        .filter(|todo| maho_ext_todotools::todo_format::is_incomplete_todo(todo))
                        .count();
                    let signature = build_goal_continuation_signature(
                        goal,
                        open,
                        todos.len(),
                        &hash_assistant_text(&crate::lifecycle_helpers::last_assistant_text(
                            messages,
                        )),
                    );
                    // omo#10280: progress is a new tool effect, a todo change, or human input;
                    // varied narration still resets the consecutive streak but not the no-progress count.
                    let signature_changed = goal
                        .last_continuation_signature
                        .as_ref()
                        .is_some_and(|previous| previous != &signature);
                    let todo_progress = crate::continuation::has_goal_todo_progress(
                        goal.last_continuation_signature.as_deref(),
                        Some(&signature),
                    );
                    if todo_progress {
                        self.runtime
                            .monitor
                            .lock()
                            .map_err(failure)?
                            .note_todo_progress();
                    }
                    let made_progress = tool_effect || human_input || todo_progress;
                    let reset = !user && (made_progress || signature_changed);
                    let refreshed = if reset {
                        crate::store::reset_continuation_streak_with_progress(
                            &(self.reference)(ctx),
                            human_input,
                            made_progress,
                        )
                        .await
                        .map_err(failure)?
                    } else {
                        None
                    };
                    let goal = refreshed.as_ref().unwrap_or(goal);
                    if user {
                        self.runtime
                            .monitor
                            .lock()
                            .map_err(failure)?
                            .ended_turn_was_user_initiated = false;
                    }
                    if sources {
                        self.backstop(ctx, goal, None).await?;
                    } else if user {
                        let mut monitor = self.runtime.monitor.lock().map_err(failure)?;
                        monitor.arm_timer(
                            crate::wait_progress::GoalWaitKind::UserGrace,
                            10000.0,
                            10000.0,
                            false,
                            (self.now)(),
                        );
                    } else {
                        self.queue(ctx, goal, GoalContinuationPath::Immediate)
                            .await?;
                    }
                }
                let sources = self
                    .runtime
                    .monitor
                    .lock()
                    .map_err(failure)?
                    .live_wake_sources();
                // PERF-DIVERGENCE(goal/todo-owed-backstop.ts, goal/turn-end-liveness-report.ts):
                // upstream reads the branch separately for the backstop, the deadline-stop check,
                // the open-todo count and the repeated-stall check; this port reads once here, and
                // only the newest part of the branch those checks look at (`agent_end_branch`).
                // Nothing between those reads appends to the session synchronously: the backstop
                // reminder is a trigger-turn follow-up that is queued or spawned, never appended
                // inline, and entries the liveness event may add are skipped by the stall scan.
                // The todo state is read only when the backstop or the open-todo count uses it:
                // the count only without an active goal, the backstop only past its early reasons.
                let todo_state = goal.is_none_or(|goal| goal.status != GoalStatus::Active)
                    || crate::todo_owed_backstop::suppressed_before_todo_state(ctx, &ended)
                        .is_none();
                let todo_free_through = self.todo_free_through.lock().map_err(failure)?.clone();
                let (branch, todo_free_through) = agent_end_branch(
                    ctx.session_manager.as_ref(),
                    todo_state,
                    todo_free_through.as_deref(),
                );
                *self.todo_free_through.lock().map_err(failure)? = todo_free_through;
                let outcome = self
                    .todo_backstop
                    .lock()
                    .map_err(failure)?
                    .after_agent_end(
                        &self.api,
                        ctx,
                        (&ended, &branch),
                        goal,
                        (self.pending.load(Ordering::Acquire), &sources),
                        ctx.todo_turn_end_backstop_enabled()?,
                    )?;
                let input = crate::turn_end_liveness_report::collect_turn_end_liveness_input(
                    ctx,
                    (&ended, &branch),
                    goal,
                    Some(&outcome),
                    (
                        crate::turn_end_liveness_report::deadline_stop_pending(&branch),
                        self.pending.load(Ordering::Acquire),
                    ),
                    &*self.runtime.monitor.lock().map_err(failure)?,
                    (self.now)() as i64,
                )?;
                crate::turn_end_liveness_report::report_turn_end_liveness(
                    &self.api, ctx, &input, &branch,
                );
                if let Some(service) = self.neutral_lifecycle.lock().map_err(failure)?.as_ref() {
                    service.turn_end(serde_json::to_value(&input).map_err(failure)?);
                }
                *self
                    .last_agent_end
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ended.clone());
                *self
                    .last_todo_outcome
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(outcome.clone());
                *self.last_facts.lock().map_err(failure)? =
                    Some(crate::lifecycle_facts::GoalLifecycleFacts {
                        goal: goal.cloned(),
                        input: Some(input),
                        todo_outcome: Some(outcome.clone()),
                    });
                self.lifecycle.goal_lifecycle_changed(goal);
            }
            ExtensionEvent::HeldWakesReleased { sources } => {
                if let Some(goal) = goal.filter(|goal| {
                    goal.status == GoalStatus::Active
                        && crate::stop_pause::paused_by_stop(ctx, &goal.id)
                }) {
                    crate::stop_pause::mark_stop_resumed(&self.api, &goal.id)?;
                    self.queue_released_wake(ctx, goal).await?;
                    return self.reconcile(ctx).await;
                }
                if !sources.contains_key("goal") {
                    return Ok(());
                }
                let current = crate::store::read_goal(&(self.reference)(ctx)).map_err(failure)?;
                let Some(goal) = current.filter(|goal| goal.status == GoalStatus::Active) else {
                    return Ok(());
                };
                self.runtime
                    .monitor
                    .lock()
                    .map_err(failure)?
                    .note_continuation_started();
                self.queue_released_wake(ctx, &goal).await?;
            }
            ExtensionEvent::AgentSettled { fallback_exhausted } => {
                // A provider failure backs off into an armed `providerRetry` timer instead of
                // sealing the turn; `reconcile` below arms it and its delivery queues the recovery.
                // A run whose fallback ladder ran out parks on its reset the same way (senpi#3709).
                let (recovery, parked, pause_at) = {
                    let mut monitor = self.runtime.monitor.lock().map_err(failure)?;
                    let recovery = monitor.after_agent_settled((self.now)(), *fallback_exhausted);
                    (
                        recovery,
                        monitor.take_limit_wait_parked(),
                        monitor.take_provider_pause_notice(),
                    )
                };
                if let Some(goal_id) = parked {
                    self.announce_limit_wait_parked(ctx, &goal_id);
                }
                if let Some(retry_at) = pause_at
                    && ctx.has_ui
                {
                    ctx.ui.notify(
                        &crate::monitor_continuation::provider_pause_notice(retry_at),
                        maho_ext_api::NotificationType::Info,
                    );
                }
                if let Some((path, recovery)) = recovery {
                    self.queue(ctx, &recovery.goal, path).await?;
                }
            }
            ExtensionEvent::InputDisposition {
                disposition:
                    maho_ext_api::InputDisposition::Started | maho_ext_api::InputDisposition::Queued,
                ..
            } => {
                self.todo_backstop.lock().map_err(failure)?.reset_chain();
                self.pending.store(false, Ordering::Release);
            }
            ExtensionEvent::SessionAbort => {
                if let Some(goal) = goal.filter(|goal| goal.status == GoalStatus::Paused)
                    && crate::stop_pause::stop_hold_live(ctx)
                {
                    crate::stop_pause::mark_stop_paused(&self.api, &goal.id)?;
                }
                self.pending.store(false, Ordering::Release);
            }
            ExtensionEvent::SessionShutdown(_) => {
                self.lifecycle.retire();
                if self.goal_wake_footer.swap(false, Ordering::AcqRel) && ctx.has_ui {
                    ctx.ui
                        .set_status(crate::goal_wake::GOAL_WAKE_STATUS_KEY, None);
                }
                self.neutral_lifecycle.lock().map_err(failure)?.take();
                *self.last_facts.lock().map_err(failure)? = None;
                *self.todo_free_through.lock().map_err(failure)? = None;
                *self
                    .last_agent_end
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                *self
                    .last_todo_outcome
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                self.pending.store(false, Ordering::Release);
                self.subscriptions.lock().map_err(failure)?.clear();
                *self.context.lock().map_err(failure)? = None;
                self.timer.lock().await.cancel().await?;
                self.wait.lock().await.stop().await?;
                return Ok(());
            }
            _ => {}
        }
        self.reconcile(ctx).await
    }
}
fn failure(error: impl std::fmt::Display) -> ExtensionFailure {
    ExtensionFailure::new(error.to_string())
}
/// The newest part of the branch the `agent_end` checks read: back to the newest user message,
/// where the deadline-stop and repeated-stall scans stop, and, with `todo_state`, back to the
/// newest entry holding a non-empty todo state, which is the state the backstop and the open-todo
/// count parse (`todo_gate::entry_sets_todo_state`), or back to `todo_free_through`, an entry up to
/// which the branch holds no such state, whichever comes first. Without either bound it is the
/// whole branch, as before. Without `todo_state` the suffix may miss the todo state, so the
/// backstop must return one of its early reasons and the open-todo count must go unused.
///
/// Also returns the entry to pass as `todo_free_through` next time: the leaf when no non-empty
/// todo state lies on the branch, else the one passed in. A claim about the path up to an entry
/// stays true while that path is unchanged: entries are immutable and appends only add newer
/// ones. The path changes only when a compaction trims the mirror (it re-parents the retained
/// entries), which appends the compaction entry at the leaf, so a claim older than a walked
/// `compaction` entry is ignored; a later move off that compaction's subtree is a tree navigation
/// or a session replacement, which clear the claim (`SessionTree`, `SessionStart`).
fn agent_end_branch(
    session_manager: &dyn maho_ext_api::SessionManager,
    todo_state: bool,
    todo_free_through: Option<&str>,
) -> (Vec<maho_ext_api::SessionEntry>, Option<String>) {
    let mut user_message = false;
    let mut todo_found = false;
    let mut todo_free = false;
    let mut compaction = false;
    let (len, tail) = session_manager.get_branch_tail(0, &mut |data: &serde_json::Value| {
        let kind = data["type"].as_str().unwrap_or_default();
        if !todo_found && !todo_free {
            if !compaction && todo_free_through.is_some_and(|id| data["id"] == id) {
                todo_free = true;
            } else {
                todo_found = crate::todo_gate::entry_sets_todo_state(kind, data);
                compaction = compaction || kind == "compaction";
            }
        }
        if !user_message {
            user_message = kind == "message" && data["message"]["role"] == "user";
        }
        user_message && (!todo_state || todo_found || todo_free)
    });
    let todo_free_through = if !todo_found && (todo_free || tail.len() == len) {
        tail.last()
            .and_then(|entry| entry.data["id"].as_str())
            .map(str::to_owned)
    } else {
        todo_free_through.map(str::to_owned)
    };
    (tail, todo_free_through)
}
#[cfg(test)]
mod tests {
    use super::*;
    struct Capture(Mutex<Vec<maho_ext_api::CustomMessage>>);
    impl maho_ext_api::ExtensionActions for Capture {
        fn send_message(
            &self,
            message: maho_ext_api::CustomMessage,
            _: maho_ext_api::SendMessageOptions,
        ) -> Result<(), ExtensionFailure> {
            self.0.lock().unwrap().push(message);
            Ok(())
        }
        fn send_user_message(
            &self,
            _: maho_ext_api::UserMessageContent,
            _: maho_ext_api::SendUserMessageOptions,
        ) -> Result<(), ExtensionFailure> {
            panic!("unexpected user message")
        }
        fn append_entry(
            &self,
            _: &str,
            _: Option<serde_json::Value>,
        ) -> Result<(), ExtensionFailure> {
            Ok(())
        }
        fn get_all_tools(&self) -> Result<Vec<maho_ext_api::ToolInfo>, ExtensionFailure> {
            Ok(Vec::new())
        }
    }
    #[tokio::test]
    async fn backstop_real_branch_delivers_caps_and_resets_on_progress() {
        use maho_ext_api::*;
        struct Branch {
            entries: Mutex<Vec<SessionEntry>>,
            actions: Arc<dyn ExtensionContextActions>,
        }
        impl ToolSessionManager for Branch {
            fn session_id(&self) -> &str {
                "backstop"
            }
            fn session_file(&self) -> Option<&std::path::Path> {
                None
            }
        }
        impl SessionManager for Branch {
            fn get_entries(&self) -> Vec<SessionEntry> {
                self.entries.lock().unwrap().clone()
            }
            fn get_branch(&self) -> Vec<SessionEntry> {
                self.get_entries()
            }
            fn get_leaf_id(&self) -> Option<String> {
                None
            }
            fn get_session_name(&self) -> Option<String> {
                None
            }
            fn extension_context_actions(&self) -> Option<&dyn ExtensionContextActions> {
                Some(self.actions.as_ref())
            }
        }
        let mut ctx = crate::test_context::context();
        let session = crate::test_context::bind_session(&mut ctx);
        let entry = |remaining: bool| SessionEntry {
            id: "todo".into(),
            parent_id: None,
            timestamp: String::new(),
            kind: "message".into(),
            data: serde_json::json!({"message":{"role":"toolResult","toolName":"todo","details":{"op":"init","phases":[{"name":"Build","tasks":[{"content":"Write parser","status":if remaining {"in_progress"}else{"completed"}},{"content":"Wire parser","status":"pending"}]}],"storage":"memory"}}}),
        };
        let branch = Arc::new(Branch {
            entries: Mutex::new(vec![entry(true)]),
            actions: session.extension_context_actions(),
        });
        ctx.session_manager = branch.clone();
        let capture = Arc::new(Capture(Mutex::new(Vec::new())));
        let transport = ExtensionRuntime::default();
        transport.bind(capture.clone());
        let api = ExtensionApi::new(
            LoadedExtension::new("goal", "/tmp".into(), Default::default()),
            Default::default(),
            Default::default(),
            transport,
        );
        let event = maho_core::agent_abort_provenance::AgentEndEvent {
            messages: vec![maho_agent::types::AgentMessage::Llm(
                maho_ai::types::Message::Assistant(std::sync::Arc::new(
                    maho_ai::providers::faux::faux_assistant_message(
                        "Continuing parser work.",
                        Default::default(),
                    ),
                )),
            )],
            aborted: false,
            abort_source: None,
            will_retry: false,
        };
        let mut backstop = crate::todo_owed_backstop::TodoOwedBackstop::default();
        assert_eq!(
            backstop
                .after_agent_end(
                    &api,
                    &ctx,
                    (&event, &ctx.session_manager.get_branch()),
                    None,
                    (false, &["child".into()]),
                    true
                )
                .unwrap(),
            "waiting"
        );
        assert!(capture.0.lock().unwrap().is_empty());
        for expected in ["delivered", "delivered", "capped", "cap"] {
            assert_eq!(
                backstop
                    .after_agent_end(
                        &api,
                        &ctx,
                        (&event, &ctx.session_manager.get_branch()),
                        None,
                        (false, &[]),
                        true
                    )
                    .unwrap(),
                expected
            );
        }
        assert_eq!(capture.0.lock().unwrap().len(), 2);
        branch.entries.lock().unwrap()[0] = entry(false);
        assert_eq!(
            backstop
                .after_agent_end(
                    &api,
                    &ctx,
                    (&event, &ctx.session_manager.get_branch()),
                    None,
                    (false, &[]),
                    true
                )
                .unwrap(),
            "delivered"
        );
        assert_eq!(capture.0.lock().unwrap().len(), 3);
        backstop.reset_chain();
        assert_eq!(
            backstop
                .after_agent_end(
                    &api,
                    &ctx,
                    (&event, &ctx.session_manager.get_branch()),
                    None,
                    (false, &[]),
                    false
                )
                .unwrap(),
            "disabled"
        );
        let mut aborted = event.clone();
        aborted.aborted = true;
        assert_eq!(
            backstop
                .after_agent_end(
                    &api,
                    &ctx,
                    (&aborted, &ctx.session_manager.get_branch()),
                    None,
                    (false, &[]),
                    true
                )
                .unwrap(),
            "not-clean"
        );
        let mut question = event.clone();
        question.messages = vec![maho_agent::types::AgentMessage::Llm(
            maho_ai::types::Message::Assistant(std::sync::Arc::new(
                maho_ai::providers::faux::faux_assistant_message(
                    "Which parser?",
                    Default::default(),
                ),
            )),
        )];
        assert_eq!(
            backstop
                .after_agent_end(
                    &api,
                    &ctx,
                    (&question, &ctx.session_manager.get_branch()),
                    None,
                    (false, &[]),
                    true
                )
                .unwrap(),
            "question"
        );
        ctx.mode = ExtensionMode::Print;
        assert_eq!(
            backstop
                .after_agent_end(
                    &api,
                    &ctx,
                    (&event, &ctx.session_manager.get_branch()),
                    None,
                    (false, &[]),
                    true
                )
                .unwrap(),
            "non-interactive"
        );
        ctx.mode = ExtensionMode::Tui;
        branch.entries.lock().unwrap().clear();
        assert_eq!(
            backstop
                .after_agent_end(
                    &api,
                    &ctx,
                    (&event, &ctx.session_manager.get_branch()),
                    None,
                    (false, &[]),
                    true
                )
                .unwrap(),
            "no-open-tasks"
        );
        session.dispose().await;
    }
    struct FixedBranch(Vec<maho_ext_api::SessionEntry>);
    impl maho_ext_api::ToolSessionManager for FixedBranch {
        fn session_id(&self) -> &str {
            "s"
        }
        fn session_file(&self) -> Option<&std::path::Path> {
            None
        }
    }
    impl maho_ext_api::SessionManager for FixedBranch {
        fn get_entries(&self) -> Vec<maho_ext_api::SessionEntry> {
            self.0.clone()
        }
        fn get_branch(&self) -> Vec<maho_ext_api::SessionEntry> {
            self.0.clone()
        }
        fn get_leaf_id(&self) -> Option<String> {
            None
        }
        fn get_session_name(&self) -> Option<String> {
            None
        }
    }
    /// A branch entry whose kind and id are its payload's `type` and `id`, as the session hosts build
    /// it.
    fn branch_entry(index: usize, mut data: serde_json::Value) -> maho_ext_api::SessionEntry {
        data["id"] = index.to_string().into();
        maho_ext_api::SessionEntry {
            id: index.to_string(),
            parent_id: None,
            timestamp: String::new(),
            kind: data["type"].as_str().unwrap_or_default().to_owned(),
            data,
        }
    }
    fn branch_of(pool: &[serde_json::Value], picks: &[usize]) -> Vec<maho_ext_api::SessionEntry> {
        picks
            .iter()
            .enumerate()
            .map(|(index, &pick)| branch_entry(index, pool[pick].clone()))
            .collect()
    }
    fn stalled_verdict() -> crate::turn_end_liveness::TurnEndLivenessVerdict {
        crate::turn_end_liveness::TurnEndLivenessVerdict::Stalled {
            reason: "open-work".into(),
            retry_at_ms: None,
            abort_source: None,
        }
    }
    /// Every check of the agent_end handler gives the same answer on `tail` as on the whole branch.
    fn assert_matches_whole_branch(
        tail: &[maho_ext_api::SessionEntry],
        full: &[maho_ext_api::SessionEntry],
        todo_state: bool,
        label: &str,
    ) {
        let stalled = stalled_verdict();
        assert_eq!(tail, &full[full.len() - tail.len()..], "{label}");
        assert_eq!(
            crate::turn_end_liveness_report::deadline_stop_pending(tail),
            crate::turn_end_liveness_report::deadline_stop_pending(full),
            "{label}"
        );
        assert_eq!(
            crate::turn_end_liveness::repeats_last_stall(tail, &stalled),
            crate::turn_end_liveness::repeats_last_stall(full, &stalled),
            "{label}"
        );
        if todo_state {
            assert_eq!(
                crate::todo_gate::branch_todo_state(tail),
                crate::todo_gate::branch_todo_state(full),
                "{label}"
            );
        }
    }
    /// 0 user, 1 assistant, 2 open todos, 3 completed todos, 4 empty todo state, 5 malformed todo
    /// result, 6 deadline stop, 7 stall record for `stalled_verdict()`, 8 compaction.
    fn agent_end_branch_pool() -> [serde_json::Value; 9] {
        let todo_state = maho_ext_todotools::todo_types::TODO_STATE_ENTRY_TYPE;
        [
            serde_json::json!({"type":"message","message":{"role":"user","content":"go"}}),
            serde_json::json!({"type":"message","message":{"role":"assistant","content":[]}}),
            serde_json::json!({"type":"message","message":{"role":"toolResult","toolName":"todo","details":{
                "op":"init","storage":"memory","phases":[{"name":"Build","tasks":[
                    {"content":"Write parser","status":"in_progress"},
                    {"content":"Wire parser","status":"pending"}]}]}}}),
            serde_json::json!({"type":"custom","customType":todo_state,"data":{"schema":"v2",
                "phases":[{"name":"Build","tasks":[{"content":"Write parser","status":"completed"}]}]}}),
            serde_json::json!({"type":"custom","customType":todo_state,"data":{"schema":"v2","phases":[]}}),
            serde_json::json!({"type":"message","message":{"role":"toolResult","toolName":"todo","details":"nope"}}),
            serde_json::json!({"type":"custom","customType":"deadline-stop",
                "data":{"kind":"inactivity","limitMs":1,"elapsedMs":2,"at":3}}),
            serde_json::json!({"type":"custom",
                "customType":crate::turn_end_liveness::TURN_END_LIVENESS_ENTRY_TYPE,
                "data":{"verdict":stalled_verdict()}}),
            serde_json::json!({"type":"compaction","summary":"digest","firstKeptEntryId":"0"}),
        ]
    }
    fn sets_todo_state(entry: &maho_ext_api::SessionEntry) -> bool {
        crate::todo_gate::entry_sets_todo_state(&entry.kind, &entry.data)
    }
    #[test]
    fn agent_end_branch_gives_every_check_the_whole_branch_result() {
        let pool = agent_end_branch_pool();
        // Every branch of up to four entries drawn from the pool.
        let mut picks = vec![Vec::new()];
        let mut frontier: Vec<Vec<usize>> = vec![Vec::new()];
        for _ in 0..4 {
            frontier = frontier
                .iter()
                .flat_map(|prefix| {
                    (0..pool.len()).map(move |next| {
                        let mut picked = prefix.clone();
                        picked.push(next);
                        picked
                    })
                })
                .collect();
            picks.extend(frontier.iter().cloned());
        }
        for picked in &picks {
            let full = branch_of(&pool, picked);
            let manager = FixedBranch(full.clone());
            let todo_free = !full.iter().any(sets_todo_state);
            // No claim, and a claim at every entry: a true one (no todo state up to it) or a stale
            // one that a newer compaction entry voids. A stale claim with no newer compaction
            // cannot arise (see agent_end_branch).
            let claims = std::iter::once(None).chain((0..full.len()).filter_map(|at| {
                let true_claim = !full[..=at].iter().any(sets_todo_state);
                let voided = full[at + 1..]
                    .iter()
                    .any(|entry| entry.kind == "compaction");
                (true_claim || voided).then(|| Some(full[at].id.clone()))
            }));
            for claim in claims {
                for todo_state in [false, true] {
                    let label = format!("{picked:?} claim {claim:?} todo_state {todo_state}");
                    let (tail, next) = agent_end_branch(&manager, todo_state, claim.as_deref());
                    assert_matches_whole_branch(&tail, &full, todo_state, &label);
                    // The claim handed back is the one passed in or a true one for the leaf.
                    assert!(
                        next == claim
                            || (todo_free && next.as_deref() == full.last().map(|e| e.id.as_str())),
                        "{label}: {next:?}"
                    );
                }
            }
        }
        // The tail stops at the newest user message, or at the todo state when that is older.
        let manager = FixedBranch(branch_of(&pool, &[0, 2, 0, 1]));
        assert_eq!(agent_end_branch(&manager, false, None).0.len(), 2);
        assert_eq!(agent_end_branch(&manager, true, None).0.len(), 3);
        // Without a todo state and a claim the whole branch is read once, and the claim then
        // bounds the tail at the old leaf.
        let manager = FixedBranch(branch_of(&pool, &[0, 1, 0, 1]));
        assert_eq!(agent_end_branch(&manager, false, None).0.len(), 2);
        assert_eq!(
            agent_end_branch(&manager, true, None),
            (manager.0.clone(), Some("3".to_owned()))
        );
        assert_eq!(agent_end_branch(&manager, true, Some("1")).0.len(), 3);
        // A compaction newer than the claim voids it.
        let manager = FixedBranch(branch_of(&pool, &[0, 1, 8, 0, 1]));
        assert_eq!(agent_end_branch(&manager, true, Some("1")).0.len(), 5);
    }
    /// A host-like manager that materializes an entry only when the tail walk reaches it, and
    /// counts those materializations.
    struct CountingBranch {
        entries: Vec<maho_ext_api::SessionEntry>,
        materialized: std::sync::atomic::AtomicUsize,
    }
    impl maho_ext_api::ToolSessionManager for CountingBranch {
        fn session_id(&self) -> &str {
            "s"
        }
        fn session_file(&self) -> Option<&std::path::Path> {
            None
        }
    }
    impl maho_ext_api::SessionManager for CountingBranch {
        fn get_entries(&self) -> Vec<maho_ext_api::SessionEntry> {
            self.get_branch()
        }
        fn get_branch(&self) -> Vec<maho_ext_api::SessionEntry> {
            self.materialized
                .fetch_add(self.entries.len(), Ordering::Relaxed);
            self.entries.clone()
        }
        fn get_branch_tail(
            &self,
            min_entries: usize,
            satisfied: &mut dyn FnMut(&serde_json::Value) -> bool,
        ) -> (usize, Vec<maho_ext_api::SessionEntry>) {
            let len = self.entries.len();
            let mut start = len;
            let mut done = false;
            while start > 0 && (len - start < min_entries || !done) {
                start -= 1;
                self.materialized.fetch_add(1, Ordering::Relaxed);
                if !done {
                    done = satisfied(&self.entries[start].data);
                }
            }
            (len, self.entries[start..].to_vec())
        }
        fn get_leaf_id(&self) -> Option<String> {
            None
        }
        fn get_session_name(&self) -> Option<String> {
            None
        }
    }
    #[test]
    fn agent_end_branch_without_todo_state_reads_only_the_new_turn_after_the_first() {
        let pool = agent_end_branch_pool();
        // Twenty turns of user and assistant messages, no todo state anywhere.
        let earlier: Vec<usize> = [0, 1].repeat(20);
        let first = CountingBranch {
            entries: branch_of(&pool, &earlier),
            materialized: Default::default(),
        };
        let (tail, claim) = agent_end_branch(&first, true, None);
        assert_matches_whole_branch(&tail, &first.entries, true, "first turn");
        assert_eq!(first.materialized.load(Ordering::Relaxed), 40);
        assert_eq!(claim.as_deref(), Some("39"));
        // The next turn appends a user message and two assistant messages.
        let next = CountingBranch {
            entries: branch_of(&pool, &[earlier.as_slice(), &[0, 1, 1]].concat()),
            materialized: Default::default(),
        };
        let (tail, claim) = agent_end_branch(&next, true, claim.as_deref());
        assert_matches_whole_branch(&tail, &next.entries, true, "next turn");
        // The new turn and the old leaf; nothing older is materialized.
        assert_eq!(tail.len(), 4);
        assert_eq!(next.materialized.load(Ordering::Relaxed), 4);
        assert_eq!(claim.as_deref(), Some("42"));
    }
    /// The goal extension's view of a real session, built like the session hosts build it.
    struct HostBranch<'a>(&'a maho_core::agent_session::AgentSession);
    fn host_entry(data: serde_json::Value) -> maho_ext_api::SessionEntry {
        maho_ext_api::SessionEntry {
            id: data["id"].as_str().unwrap_or_default().to_owned(),
            parent_id: data["parentId"].as_str().map(str::to_owned),
            timestamp: data["timestamp"].as_str().unwrap_or_default().to_owned(),
            kind: data["type"].as_str().unwrap_or_default().to_owned(),
            data,
        }
    }
    impl maho_ext_api::ToolSessionManager for HostBranch<'_> {
        fn session_id(&self) -> &str {
            "s"
        }
        fn session_file(&self) -> Option<&std::path::Path> {
            None
        }
    }
    impl maho_ext_api::SessionManager for HostBranch<'_> {
        fn get_entries(&self) -> Vec<maho_ext_api::SessionEntry> {
            self.0
                .with_session_manager(|manager| manager.entries())
                .into_iter()
                .map(host_entry)
                .collect()
        }
        fn get_branch(&self) -> Vec<maho_ext_api::SessionEntry> {
            self.0
                .with_session_manager(|manager| manager.current_branch())
                .into_iter()
                .map(host_entry)
                .collect()
        }
        fn get_branch_tail(
            &self,
            min_entries: usize,
            satisfied: &mut dyn FnMut(&serde_json::Value) -> bool,
        ) -> (usize, Vec<maho_ext_api::SessionEntry>) {
            let (len, tail) = self.0.with_session_manager(|manager| {
                manager.current_branch_tail(min_entries, satisfied)
            });
            (len, tail.into_iter().map(host_entry).collect())
        }
        fn get_leaf_id(&self) -> Option<String> {
            None
        }
        fn get_session_name(&self) -> Option<String> {
            None
        }
    }
    #[tokio::test]
    async fn agent_end_branch_reads_a_tokenized_todo_payload_like_the_whole_branch() {
        let mut ctx = crate::test_context::context();
        let session = crate::test_context::bind_session(&mut ctx);
        let task = "x".repeat(40 * 1024);
        session.with_session_manager_mut(|manager| {
            manager.append_message(serde_json::json!({"role":"user","content":"go","timestamp":1}));
            manager.append_message(serde_json::json!({"role":"toolResult","toolCallId":"c1",
                "toolName":"todo","content":[],"isError":false,"timestamp":2,"details":{
                    "op":"init","storage":"memory","phases":[{"name":"Build","tasks":[
                        {"content":task,"status":"pending"}]}]}}));
            for n in 0..5 {
                manager.append_message(
                    serde_json::json!({"role":"user","content":"more","timestamp":3 + n}),
                );
                manager.append_message(
                    serde_json::json!({"role":"assistant","content":[],"timestamp":3 + n}),
                );
            }
        });
        // The resident form holds the large task text as a token.
        let tokenized = session.with_session_manager(|manager| {
            let mut tokenized = false;
            manager.visit_branch_unmaterialized(&mut |entry| {
                tokenized = tokenized || maho_ext_api::contains_resident_token(entry);
            });
            tokenized
        });
        assert!(tokenized);
        let host = HostBranch(&session);
        let full = maho_ext_api::SessionManager::get_branch(&host);
        assert_eq!(full.len(), 12);
        for todo_state in [false, true] {
            let (tail, claim) = agent_end_branch(&host, todo_state, None);
            assert_matches_whole_branch(&tail, &full, todo_state, "host");
            assert_eq!(claim, None);
        }
        let (tail, _) = agent_end_branch(&host, true, None);
        // Back to the todo result, materialized with its full task text.
        assert_eq!(tail.len(), 11);
        assert_eq!(crate::todo_gate::open_todo_task_contents(&tail), [task]);
        session.dispose().await;
    }
    #[test]
    fn backstop_reasons_decided_before_the_todo_state_ignore_the_branch() {
        let capture = Arc::new(Capture(Mutex::new(Vec::new())));
        let transport = maho_ext_api::ExtensionRuntime::default();
        transport.bind(capture.clone());
        let api = ExtensionApi::new(
            maho_ext_api::LoadedExtension::new("goal", "/tmp".into(), Default::default()),
            Default::default(),
            Default::default(),
            transport,
        );
        let full = branch_of(&agent_end_branch_pool(), &[2, 0, 1]);
        let empty: &[maho_ext_api::SessionEntry] = &[];
        let clean = maho_core::agent_abort_provenance::AgentEndEvent {
            messages: vec![maho_agent::types::AgentMessage::Llm(
                maho_ai::types::Message::Assistant(Arc::new(
                    maho_ai::providers::faux::faux_assistant_message(
                        "Continuing parser work.",
                        Default::default(),
                    ),
                )),
            )],
            aborted: false,
            abort_source: None,
            will_retry: false,
        };
        let mut aborted = clean.clone();
        aborted.aborted = true;
        let mut ctx = crate::test_context::context();
        assert_eq!(
            crate::todo_owed_backstop::suppressed_before_todo_state(&ctx, &clean),
            None
        );
        for (mode, event, reason) in [
            (
                maho_ext_api::ExtensionMode::Print,
                &clean,
                "non-interactive",
            ),
            (maho_ext_api::ExtensionMode::Json, &clean, "non-interactive"),
            (maho_ext_api::ExtensionMode::Tui, &aborted, "not-clean"),
        ] {
            ctx.mode = mode;
            assert_eq!(
                crate::todo_owed_backstop::suppressed_before_todo_state(&ctx, event),
                Some(reason)
            );
            for branch in [full.as_slice(), empty] {
                let outcome = crate::todo_owed_backstop::TodoOwedBackstop::default()
                    .after_agent_end(&api, &ctx, (event, branch), None, (false, &[]), true)
                    .unwrap();
                assert_eq!(outcome, reason);
            }
        }
        assert!(capture.0.lock().unwrap().is_empty());
    }
    #[tokio::test]
    async fn concurrent_admission_delivers_once_and_records_before_followup() {
        let dir = tempfile::tempdir().unwrap();
        let reference = crate::types::GoalStoreRef {
            base_dir: dir.path().into(),
            thread_id: "s".into(),
        };
        let stored = reference.clone();
        let resolver: crate::accounting_hooks::GoalStoreReference =
            Arc::new(move |_| stored.clone());
        let runtime = Arc::new(GoalRuntime::new(resolver.clone(), Arc::new(|| 0.0)));
        let capture = Arc::new(Capture(Mutex::new(Vec::new())));
        let transport = maho_ext_api::ExtensionRuntime::default();
        transport.bind(capture.clone());
        let api = ExtensionApi::new(
            maho_ext_api::LoadedExtension::new("goal", "/tmp".into(), Default::default()),
            Default::default(),
            Default::default(),
            transport,
        );
        let owner = Arc::new(GoalDelivery::new(
            runtime.clone(),
            resolver,
            Arc::new(|| 0.0),
            &api,
        ));
        let mut ctx = crate::test_context::context();
        let session = crate::test_context::bind_session(&mut ctx);
        ctx.has_ui = false;
        let goal = crate::store::create_goal(&reference, "work", None, 0)
            .await
            .unwrap();
        let (first, second) = tokio::join!(
            owner.queue(&ctx, &goal, GoalContinuationPath::SessionStart),
            owner.queue(&ctx, &goal, GoalContinuationPath::SessionStart)
        );
        first.unwrap();
        second.unwrap();
        assert_eq!(capture.0.lock().unwrap().len(), 1);
        assert_eq!(
            crate::store::read_goal(&reference)
                .unwrap()
                .unwrap()
                .consecutive_continuations,
            Some(1)
        );
        assert!(!capture.0.lock().unwrap()[0].display);
        runtime
            .event(
                &ExtensionEvent::SessionShutdown(maho_ext_api::SessionShutdownEvent {
                    reason: maho_ext_api::SessionReason::Quit,
                    target_session_file: None,
                    signal: None,
                }),
                &ctx,
            )
            .await
            .unwrap();
        session.dispose().await;
    }
    #[tokio::test]
    async fn agent_settled_delivers_staged_provider_recovery() {
        use maho_ext_api::*;
        let dir = tempfile::tempdir().unwrap();
        let reference = crate::types::GoalStoreRef {
            base_dir: dir.path().into(),
            thread_id: "s".into(),
        };
        let stored = reference.clone();
        let resolver: crate::accounting_hooks::GoalStoreReference =
            Arc::new(move |_| stored.clone());
        let runtime = Arc::new(GoalRuntime::new(resolver.clone(), Arc::new(|| 2000.0)));
        let goal = crate::store::create_goal(&reference, "work", None, 0)
            .await
            .unwrap();
        let capture = Arc::new(Capture(Mutex::new(Vec::new())));
        let transport = ExtensionRuntime::default();
        transport.bind(capture.clone());
        let api = ExtensionApi::new(
            LoadedExtension::new("goal", "/tmp".into(), Default::default()),
            Default::default(),
            Default::default(),
            transport,
        );
        let owner = Arc::new(GoalDelivery::new(
            runtime.clone(),
            resolver,
            Arc::new(|| 2000.0),
            &api,
        ));
        let mut context = crate::test_context::context();
        let session = crate::test_context::bind_session(&mut context);
        context.has_ui = false;
        let mut assistant =
            maho_ai::providers::faux::faux_assistant_message("", Default::default());
        assistant.stop_reason = maho_ai::types::StopReason::Error;
        assistant.error_message = Some("provider transport unavailable".into());
        let message = maho_agent::types::AgentMessage::Llm(maho_ai::types::Message::Assistant(
            std::sync::Arc::new(assistant),
        ));
        runtime
            .event(
                &ExtensionEvent::AgentEnd {
                    messages: vec![message],
                    aborted: Some(false),
                    abort_source: None,
                    will_retry: Some(false),
                },
                &context,
            )
            .await
            .unwrap();
        owner
            .event(
                &ExtensionEvent::AgentSettled {
                    fallback_exhausted: None,
                },
                &context,
                Some(&goal),
            )
            .await
            .unwrap();
        assert_eq!(capture.0.lock().unwrap().len(), 1);
        // A provider recovery is delivered but spends nothing of the continuation cap.
        assert_eq!(
            crate::store::read_goal(&reference)
                .unwrap()
                .unwrap()
                .consecutive_continuations,
            Some(0)
        );
        runtime
            .event(
                &ExtensionEvent::SessionShutdown(SessionShutdownEvent {
                    reason: SessionReason::Quit,
                    target_session_file: None,
                    signal: None,
                }),
                &context,
            )
            .await
            .unwrap();
        session.dispose().await;
    }
    /// A goal on a fresh store and a delivery owner over it, with the transport its continuations go through.
    async fn settle_fixture(
        dir: &tempfile::TempDir,
    ) -> (
        Arc<GoalRuntime>,
        Arc<GoalDelivery>,
        Arc<Capture>,
        maho_ext_api::ExtensionApi,
        crate::types::GoalStoreRef,
        Goal,
    ) {
        use maho_ext_api::*;
        let reference = crate::types::GoalStoreRef {
            base_dir: dir.path().into(),
            thread_id: "s".into(),
        };
        let stored = reference.clone();
        let resolver: crate::accounting_hooks::GoalStoreReference =
            Arc::new(move |_| stored.clone());
        let runtime = Arc::new(GoalRuntime::new(resolver.clone(), Arc::new(|| 2000.0)));
        let goal = crate::store::create_goal(&reference, "work", None, 0)
            .await
            .unwrap();
        let capture = Arc::new(Capture(Mutex::new(Vec::new())));
        let transport = ExtensionRuntime::default();
        transport.bind(capture.clone());
        let api = ExtensionApi::new(
            LoadedExtension::new("goal", "/tmp".into(), Default::default()),
            Default::default(),
            Default::default(),
            transport,
        );
        let owner = Arc::new(GoalDelivery::new(
            runtime.clone(),
            resolver,
            Arc::new(|| 2000.0),
            &api,
        ));
        (runtime, owner, capture, api, reference, goal)
    }
    fn shutdown_event() -> ExtensionEvent {
        ExtensionEvent::SessionShutdown(maho_ext_api::SessionShutdownEvent {
            reason: maho_ext_api::SessionReason::Quit,
            target_session_file: None,
            signal: None,
        })
    }
    // senpi#3709: a run whose fallback ladder ran out parks the goal on its reset: the provider recovery its failure
    // staged is not delivered, and the armed wake is the reset plus the margin.
    #[tokio::test]
    async fn agent_settled_parks_a_spent_ladder_on_its_reset_instead_of_recovering() {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, owner, capture, _api, _reference, goal) = settle_fixture(&dir).await;
        let mut context = crate::test_context::context();
        let session = crate::test_context::bind_session(&mut context);
        context.has_ui = false;
        let mut assistant =
            maho_ai::providers::faux::faux_assistant_message("", Default::default());
        assistant.stop_reason = maho_ai::types::StopReason::Error;
        assistant.error_message = Some("provider transport unavailable".into());
        let message = maho_agent::types::AgentMessage::Llm(maho_ai::types::Message::Assistant(
            std::sync::Arc::new(assistant),
        ));
        runtime
            .event(
                &ExtensionEvent::AgentEnd {
                    messages: vec![message],
                    aborted: Some(false),
                    abort_source: None,
                    will_retry: Some(false),
                },
                &context,
            )
            .await
            .unwrap();
        let resets_at = 2000 + 3_600_000;
        owner
            .event(
                &ExtensionEvent::AgentSettled {
                    fallback_exhausted: Some(maho_ext_api::FallbackExhausted {
                        resume_at: Some(resets_at),
                    }),
                },
                &context,
                Some(&goal),
            )
            .await
            .unwrap();
        assert!(capture.0.lock().unwrap().is_empty());
        let timer = runtime.monitor.lock().unwrap().armed_timer.unwrap();
        assert_eq!(
            timer.kind,
            crate::wait_progress::GoalWaitKind::ProviderRetry
        );
        assert_eq!(timer.due_at_ms, (resets_at + 1_000) as f64);
        owner
            .event(&shutdown_event(), &context, Some(&goal))
            .await
            .unwrap();
        session.dispose().await;
    }
    // senpi#4085: a limit that outlasts its re-checks parks the goal until input, and says so once it does.
    #[tokio::test]
    async fn agent_settled_announces_a_limit_wait_that_outlasted_its_rechecks() {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, owner, capture, api, _reference, goal) = settle_fixture(&dir).await;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let captured = seen.clone();
        let _subscription = api.events.on(
            crate::monitor_continuation::GOAL_LIMIT_WAIT_PARKED_EVENT,
            Arc::new(move |data| captured.lock().unwrap().push(data.clone())),
        );
        let mut context = crate::test_context::context();
        let session = crate::test_context::bind_session(&mut context);
        context.has_ui = false;
        runtime.monitor.lock().unwrap().sync_goal(Some(&goal));
        let exhausted = ExtensionEvent::AgentSettled {
            fallback_exhausted: Some(maho_ext_api::FallbackExhausted { resume_at: None }),
        };
        let rechecks = crate::provider_retry::GOAL_LIMIT_WAIT_WAKE_LIMIT;
        for _ in 0..rechecks {
            owner
                .event(&exhausted, &context, Some(&goal))
                .await
                .unwrap();
        }
        assert!(seen.lock().unwrap().is_empty());
        assert!(runtime.monitor.lock().unwrap().armed_timer.is_some());
        owner
            .event(&exhausted, &context, Some(&goal))
            .await
            .unwrap();
        assert_eq!(
            *seen.lock().unwrap(),
            vec![serde_json::json!({"goalId": goal.id, "wakes": rechecks})]
        );
        assert!(runtime.monitor.lock().unwrap().armed_timer.is_none());
        assert!(capture.0.lock().unwrap().is_empty());
        owner
            .event(&shutdown_event(), &context, Some(&goal))
            .await
            .unwrap();
        session.dispose().await;
    }
    // senpi#4085: the wake of a limit wait is admitted although the stall budget is spent, and spends none of it.
    #[tokio::test]
    async fn a_limit_wait_wake_is_admitted_with_the_stall_budget_spent() {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, owner, capture, _api, reference, mut goal) = settle_fixture(&dir).await;
        let spent = crate::continuation::GOAL_NO_PROGRESS_CONTINUATION_LIMIT;
        goal.no_progress_continuations = Some(spent);
        crate::store::write_goal(&reference, Some(&goal))
            .await
            .unwrap();
        runtime.monitor.lock().unwrap().limit_wait = true;
        let mut context = crate::test_context::context();
        let session = crate::test_context::bind_session(&mut context);
        context.has_ui = false;
        owner
            .queue(
                &context,
                &goal,
                crate::continuation::GoalContinuationPath::ProviderRecovery,
            )
            .await
            .unwrap();
        assert_eq!(capture.0.lock().unwrap().len(), 1);
        let recorded = crate::store::read_goal(&reference).unwrap().unwrap();
        assert_eq!(recorded.status, crate::types::GoalStatus::Active);
        assert_eq!(recorded.no_progress_continuations, Some(spent));
        owner
            .event(&shutdown_event(), &context, Some(&goal))
            .await
            .unwrap();
        session.dispose().await;
    }
    /// An answer the provider refused for a rate limit, at `timestamp`, naming `resets_at` when given.
    fn limit_refusal(timestamp: i64, resets_at: Option<i64>) -> maho_ai::types::AssistantMessage {
        let mut assistant =
            maho_ai::providers::faux::faux_assistant_message("", Default::default());
        assistant.stop_reason = maho_ai::types::StopReason::Error;
        assistant.timestamp = timestamp;
        assistant.provider_diagnostic = Some(maho_ai::types::ProviderDiagnostic {
            category: maho_ai::types::ProviderDiagnosticCategory::RateLimit,
            http_status: Some(429),
            code: None,
            evidence: maho_ai::types::ProviderDiagnosticEvidence::StructuredStatus,
            resets_at,
        });
        assistant
    }
    fn kind_entry(kind: &str, data: serde_json::Value) -> maho_ext_api::SessionEntry {
        maho_ext_api::SessionEntry {
            id: String::new(),
            parent_id: None,
            timestamp: String::new(),
            kind: kind.into(),
            data,
        }
    }
    fn refused_continuation(
        timestamp: i64,
        resets_at: Option<i64>,
    ) -> [maho_ext_api::SessionEntry; 2] {
        [
            kind_entry(
                "custom_message",
                serde_json::json!({"customType":"goal-continuation"}),
            ),
            kind_entry(
                "message",
                serde_json::json!({"message": serde_json::to_value(limit_refusal(timestamp, resets_at)).unwrap()}),
            ),
        ]
    }
    fn session_start(reason: maho_ext_api::SessionReason) -> ExtensionEvent {
        ExtensionEvent::SessionStart(maho_ext_api::SessionStartEvent {
            sizes_only: false,
            reason,
            initial_model_provenance: None,
            previous_session_file: None,
            attended: None,
        })
    }
    // senpi#4085: arming a limit wait on a named reset tells the person when the goal resumes, once.
    #[tokio::test]
    async fn agent_settled_names_the_reset_when_it_arms_a_limit_wait() {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, owner, capture, _api, _reference, goal) = settle_fixture(&dir).await;
        let mut context = crate::test_context::context();
        let session = crate::test_context::bind_session(&mut context);
        let ui = Arc::new(crate::test_context::Ui::default());
        context.ui = ui.clone();
        context.has_ui = true;
        let resets_at = 2000 + 600_000;
        let ended = maho_core::agent_abort_provenance::AgentEndEvent {
            messages: vec![maho_agent::types::AgentMessage::Llm(
                maho_ai::types::Message::Assistant(Arc::new(limit_refusal(2000, Some(resets_at)))),
            )],
            aborted: false,
            abort_source: None,
            will_retry: false,
        };
        runtime
            .monitor
            .lock()
            .unwrap()
            .after_provider_failure(&context, Some(&goal), &ended);
        owner
            .event(
                &ExtensionEvent::AgentSettled {
                    fallback_exhausted: None,
                },
                &context,
                Some(&goal),
            )
            .await
            .unwrap();
        assert!(capture.0.lock().unwrap().is_empty());
        let timer = runtime.monitor.lock().unwrap().armed_timer.unwrap();
        assert_eq!(
            timer.kind,
            crate::wait_progress::GoalWaitKind::ProviderRetry
        );
        assert_eq!(timer.due_at_ms, (resets_at + 1_000) as f64);
        let notices = ui.notices.lock().unwrap().clone();
        assert_eq!(
            notices,
            vec![(
                crate::monitor_continuation::provider_pause_notice(resets_at),
                maho_ext_api::NotificationType::Info
            )]
        );
        assert!(notices[0].0.contains("(1970-01-01T00:10:02.000Z)"));
        assert_eq!(
            runtime.monitor.lock().unwrap().take_provider_pause_notice(),
            None
        );
        owner
            .event(&shutdown_event(), &context, Some(&goal))
            .await
            .unwrap();
        session.dispose().await;
    }
    // senpi#7449: a restart that reopens a goal whose newest run the provider refused re-arms that run's retry wait,
    // measured from the refused answer, instead of asking the provider again during start; the wake is a limit wait.
    #[tokio::test]
    async fn session_start_resumes_the_provider_retry_wait_a_restart_cut() {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, owner, capture, _api, _reference, goal) = settle_fixture(&dir).await;
        let mut context = crate::test_context::context();
        let session = crate::test_context::bind_session(&mut context);
        context.has_ui = false;
        let mut branch = vec![kind_entry(
            "message",
            serde_json::json!({"message":{"role":"user","content":"go","timestamp":1}}),
        )];
        branch.extend(refused_continuation(1_000, Some(1_000 + 3_600_000)));
        crate::test_context::set_branch(&mut context, &session, branch);
        let start = session_start(maho_ext_api::SessionReason::Startup);
        runtime.event(&start, &context).await.unwrap();
        owner.event(&start, &context, Some(&goal)).await.unwrap();
        assert!(capture.0.lock().unwrap().is_empty());
        {
            let monitor = runtime.monitor.lock().unwrap();
            let timer = monitor.armed_timer.unwrap();
            assert_eq!(
                timer.kind,
                crate::wait_progress::GoalWaitKind::ProviderRetry
            );
            // The rest of the named reset from the refused answer, plus the per-session offset of session "s".
            assert_eq!(timer.due_at_ms, (2000 + 3_600_000 + 14_362) as f64);
            assert!(monitor.limit_wait);
        }
        owner
            .event(&shutdown_event(), &context, Some(&goal))
            .await
            .unwrap();
        session.dispose().await;
    }
    // senpi#4085: limit-refused continuations ran no turn, so a session reopened in the middle of a limit wait is not
    // a flood; its first wake re-checks the limit and spends no budget even when the stall budget is spent.
    #[tokio::test]
    async fn a_session_reopened_in_a_limit_wait_resumes_past_the_flood_guard() {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, owner, capture, _api, reference, mut goal) = settle_fixture(&dir).await;
        let spent = crate::continuation::GOAL_NO_PROGRESS_CONTINUATION_LIMIT;
        goal.no_progress_continuations = Some(spent);
        crate::store::write_goal(&reference, Some(&goal))
            .await
            .unwrap();
        let mut context = crate::test_context::context();
        let session = crate::test_context::bind_session(&mut context);
        context.has_ui = false;
        let mut branch = vec![kind_entry(
            "message",
            serde_json::json!({"message":{"role":"user","content":"go","timestamp":1}}),
        )];
        for _ in 0..crate::continuation::GOAL_CONTINUATION_CAP + 2 {
            branch.extend(refused_continuation(1_000, None));
        }
        crate::test_context::set_branch(&mut context, &session, branch);
        // A reload keeps the queue path: only a startup or a resume re-arms the provider retry.
        let start = session_start(maho_ext_api::SessionReason::Reload);
        runtime.event(&start, &context).await.unwrap();
        owner.event(&start, &context, Some(&goal)).await.unwrap();
        assert_eq!(capture.0.lock().unwrap().len(), 1);
        let recorded = crate::store::read_goal(&reference).unwrap().unwrap();
        assert_eq!(recorded.status, crate::types::GoalStatus::Active);
        assert_eq!(recorded.no_progress_continuations, Some(spent));
        owner
            .event(&shutdown_event(), &context, Some(&goal))
            .await
            .unwrap();
        session.dispose().await;
    }
    /// A goal whose continuation cap and stall budget are both spent, and the branch of a session whose newest
    /// continuations the provider refused for a limit: the goal is waiting that limit out.
    async fn spent_goal_in_a_limit_wait(
        reference: &crate::types::GoalStoreRef,
        mut goal: Goal,
    ) -> (Goal, Vec<maho_ext_api::SessionEntry>) {
        goal.consecutive_continuations = Some(crate::continuation::GOAL_CONTINUATION_CAP);
        goal.no_progress_continuations =
            Some(crate::continuation::GOAL_NO_PROGRESS_CONTINUATION_LIMIT);
        crate::store::write_goal(reference, Some(&goal))
            .await
            .unwrap();
        let mut branch = vec![kind_entry(
            "message",
            serde_json::json!({"message":{"role":"user","content":"go","timestamp":1}}),
        )];
        for _ in 0..2 {
            branch.extend(refused_continuation(1_000, None));
        }
        (goal, branch)
    }
    // senpi#4085 (83b8fc2bb9): a wake held while the goal waited out a limit still waits it out once the hold is
    // released: the release reads the branch again and the wake re-checks the limit, spending neither the continuation
    // cap nor the stall budget, although both are spent.
    #[tokio::test]
    async fn a_hold_released_in_a_limit_wait_queues_its_wake_without_spending_budget() {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, owner, capture, _api, reference, goal) = settle_fixture(&dir).await;
        let (goal, branch) = spent_goal_in_a_limit_wait(&reference, goal).await;
        let mut context = crate::test_context::context();
        let session = crate::test_context::bind_session(&mut context);
        context.has_ui = false;
        crate::test_context::set_branch(&mut context, &session, branch);
        // The session opens held, so its start wake is recorded in the hold's ledger instead of being delivered.
        session.hold_for_close();
        let start = session_start(maho_ext_api::SessionReason::Resume);
        runtime.event(&start, &context).await.unwrap();
        owner.event(&start, &context, Some(&goal)).await.unwrap();
        assert!(capture.0.lock().unwrap().is_empty());
        assert_eq!(
            session.holds()[0].source_counts,
            std::collections::BTreeMap::from([("goal".to_owned(), 1)])
        );
        session.release_close_hold();
        let released = ExtensionEvent::HeldWakesReleased {
            sources: std::collections::BTreeMap::from([("goal".to_owned(), 1)]),
        };
        owner.event(&released, &context, Some(&goal)).await.unwrap();
        assert_eq!(capture.0.lock().unwrap().len(), 1);
        let recorded = crate::store::read_goal(&reference).unwrap().unwrap();
        assert_eq!(recorded.status, crate::types::GoalStatus::Active);
        assert_eq!(
            recorded.consecutive_continuations,
            goal.consecutive_continuations
        );
        assert_eq!(
            recorded.no_progress_continuations,
            goal.no_progress_continuations
        );
        owner
            .event(&shutdown_event(), &context, Some(&goal))
            .await
            .unwrap();
        session.dispose().await;
    }
    // The wake that follows the release of a Stop is queued the same way: the goal it resumes was waiting out a limit
    // when the Stop paused it.
    #[tokio::test]
    async fn a_stop_released_in_a_limit_wait_queues_its_wake_without_spending_budget() {
        let dir = tempfile::tempdir().unwrap();
        let (_runtime, owner, capture, _api, reference, goal) = settle_fixture(&dir).await;
        let (goal, mut branch) = spent_goal_in_a_limit_wait(&reference, goal).await;
        branch.push(kind_entry(
            "custom",
            serde_json::json!({
                "customType": crate::stop_pause::GOAL_STOP_PAUSED_ENTRY,
                "data": {"goalId": goal.id},
            }),
        ));
        let mut context = crate::test_context::context();
        let session = crate::test_context::bind_session(&mut context);
        context.has_ui = false;
        crate::test_context::set_branch(&mut context, &session, branch);
        let released = ExtensionEvent::HeldWakesReleased {
            sources: Default::default(),
        };
        owner.event(&released, &context, Some(&goal)).await.unwrap();
        assert_eq!(capture.0.lock().unwrap().len(), 1);
        let recorded = crate::store::read_goal(&reference).unwrap().unwrap();
        assert_eq!(recorded.status, crate::types::GoalStatus::Active);
        assert_eq!(
            recorded.consecutive_continuations,
            goal.consecutive_continuations
        );
        assert_eq!(
            recorded.no_progress_continuations,
            goal.no_progress_continuations
        );
        owner
            .event(&shutdown_event(), &context, Some(&goal))
            .await
            .unwrap();
        session.dispose().await;
    }
    #[tokio::test]
    async fn session_start_queues_active_goal_and_suppresses_continuation_flood() {
        use maho_ext_api::*;
        let dir = tempfile::tempdir().unwrap();
        let reference = crate::types::GoalStoreRef {
            base_dir: dir.path().into(),
            thread_id: "s".into(),
        };
        let stored = reference.clone();
        let resolver: crate::accounting_hooks::GoalStoreReference =
            Arc::new(move |_| stored.clone());
        let runtime = Arc::new(GoalRuntime::new(resolver.clone(), Arc::new(|| 0.0)));
        let goal = crate::store::create_goal(&reference, "work", None, 0)
            .await
            .unwrap();
        let capture = Arc::new(Capture(Mutex::new(Vec::new())));
        let transport = ExtensionRuntime::default();
        transport.bind(capture.clone());
        let api = ExtensionApi::new(
            LoadedExtension::new("goal", "/tmp".into(), Default::default()),
            Default::default(),
            Default::default(),
            transport,
        );
        let owner = Arc::new(GoalDelivery::new(
            runtime.clone(),
            resolver,
            Arc::new(|| 0.0),
            &api,
        ));
        let mut context = crate::test_context::context();
        let session = crate::test_context::bind_session(&mut context);
        context.has_ui = false;
        runtime
            .event(
                &ExtensionEvent::SessionStart(SessionStartEvent {
                    sizes_only: false,
                    reason: SessionReason::Startup,
                    initial_model_provenance: None,
                    previous_session_file: None,
                    attended: None,
                }),
                &context,
            )
            .await
            .unwrap();
        owner
            .event(
                &ExtensionEvent::SessionStart(SessionStartEvent {
                    sizes_only: false,
                    reason: SessionReason::Startup,
                    initial_model_provenance: None,
                    previous_session_file: None,
                    attended: None,
                }),
                &context,
                Some(&goal),
            )
            .await
            .unwrap();
        assert_eq!(capture.0.lock().unwrap().len(), 1);
        let flood = vec![
            SessionEntry {
                id: "c".into(),
                parent_id: None,
                timestamp: String::new(),
                kind: "custom_message".into(),
                data: serde_json::json!({"customType":"goal-continuation"})
            };
            usize::try_from(crate::continuation::GOAL_CONTINUATION_CAP).unwrap()
        ];
        struct Flood(Vec<SessionEntry>);
        impl ToolSessionManager for Flood {
            fn session_id(&self) -> &str {
                "s"
            }
            fn session_file(&self) -> Option<&std::path::Path> {
                None
            }
        }
        impl SessionManager for Flood {
            fn get_entries(&self) -> Vec<SessionEntry> {
                self.0.clone()
            }
            fn get_branch(&self) -> Vec<SessionEntry> {
                self.0.clone()
            }
            fn get_leaf_id(&self) -> Option<String> {
                None
            }
            fn get_session_name(&self) -> Option<String> {
                None
            }
        }
        context.session_manager = Arc::new(Flood(flood));
        owner
            .event(
                &ExtensionEvent::SessionStart(SessionStartEvent {
                    sizes_only: false,
                    reason: SessionReason::Startup,
                    initial_model_provenance: None,
                    previous_session_file: None,
                    attended: None,
                }),
                &context,
                Some(&goal),
            )
            .await
            .unwrap();
        assert_eq!(capture.0.lock().unwrap().len(), 1);
        runtime
            .event(
                &ExtensionEvent::SessionShutdown(SessionShutdownEvent {
                    reason: SessionReason::Quit,
                    target_session_file: None,
                    signal: None,
                }),
                &context,
            )
            .await
            .unwrap();
        session.dispose().await;
    }
    mod no_progress_guard {
        //! Port of test/suite/regressions/omo-10280-goal-no-progress-guard.test.ts (senpi 903b8336),
        //! driven through the real agent_start/agent_end handlers of the runtime and delivery owner.
        use super::*;
        use maho_agent::types::{AgentMessage, CustomAgentMessage};
        use maho_ai::types::{Message, StopReason};
        use maho_ext_api::{
            ExtensionContextActions, ExtensionRuntime, LoadedExtension, SessionEntry,
            SessionManager, SessionReason, SessionShutdownEvent, ToolSessionManager,
        };
        struct Branch {
            entries: Mutex<Vec<SessionEntry>>,
            actions: Arc<dyn ExtensionContextActions>,
        }
        impl ToolSessionManager for Branch {
            fn session_id(&self) -> &str {
                "no-progress"
            }
            fn session_file(&self) -> Option<&std::path::Path> {
                None
            }
        }
        impl SessionManager for Branch {
            fn get_entries(&self) -> Vec<SessionEntry> {
                self.entries.lock().unwrap().clone()
            }
            fn get_branch(&self) -> Vec<SessionEntry> {
                self.get_entries()
            }
            fn get_leaf_id(&self) -> Option<String> {
                None
            }
            fn get_session_name(&self) -> Option<String> {
                None
            }
            fn extension_context_actions(&self) -> Option<&dyn ExtensionContextActions> {
                Some(self.actions.as_ref())
            }
        }
        fn assistant(text: &str) -> maho_ai::types::AssistantMessage {
            maho_ai::providers::faux::faux_assistant_message(text, Default::default())
        }
        fn narration(text: &str) -> Vec<AgentMessage> {
            vec![AgentMessage::Llm(Message::Assistant(std::sync::Arc::new(
                assistant(text),
            )))]
        }
        fn tool_turn(
            turn: usize,
            name: &str,
            arguments: serde_json::Value,
            text: &str,
            is_error: bool,
        ) -> Vec<AgentMessage> {
            let serde_json::Value::Object(arguments) = arguments else {
                panic!("arguments must be an object")
            };
            let call = maho_ai::providers::faux::faux_assistant_message(
                vec![maho_ai::providers::faux::faux_tool_call(
                    name,
                    arguments,
                    Some("call"),
                )],
                maho_ai::providers::faux::FauxAssistantMessageOptions {
                    stop_reason: Some(StopReason::ToolUse),
                    ..Default::default()
                },
            );
            let result = serde_json::from_value(serde_json::json!({
                "role": "toolResult", "toolCallId": "call", "toolName": name,
                "content": [{"type": "text", "text": text}], "isError": is_error, "timestamp": 0
            }))
            .unwrap();
            let mut messages = vec![
                AgentMessage::Llm(Message::Assistant(std::sync::Arc::new(call))),
                AgentMessage::Llm(Message::ToolResult(result)),
            ];
            messages.extend(narration(&format!(
                "step {turn} ({name}): looked at the result again"
            )));
            messages
        }
        fn edit_turn(turn: usize) -> Vec<AgentMessage> {
            tool_turn(
                turn,
                "edit",
                serde_json::json!({"path": format!("src/step-{turn}.ts"), "newText": format!("export const step = {turn};")}),
                &format!("Edited src/step-{turn}.ts"),
                false,
            )
        }
        fn test_run_output(turn: usize) -> String {
            format!(
                "(fail) parser > rejects empty input [0.41ms]\n 0 pass\n 1 fail\nRan 1 test across 1 file. [{:.2}ms]\nstarted 2026-10-17T18:{:02}:07Z pid {} run {:x}",
                40.0 + turn as f64 * 0.37,
                turn % 60,
                4100 + turn,
                0x9f3a_2b10_usize + turn
            )
        }
        fn same_failing_test_turn(turn: usize) -> Vec<AgentMessage> {
            tool_turn(
                turn,
                "bash",
                serde_json::json!({"command": "bun test src/parser.test.ts"}),
                &test_run_output(turn),
                true,
            )
        }
        fn swallowed_exit_with_counter_arg_turn(turn: usize) -> Vec<AgentMessage> {
            tool_turn(
                turn,
                "bash",
                serde_json::json!({"command": format!("bun test src/parser.test.ts --bail={turn}; true")}),
                &test_run_output(turn),
                false,
            )
        }
        fn advancing_poll_turn(turn: usize) -> Vec<AgentMessage> {
            tool_turn(
                turn,
                "bash_output",
                serde_json::json!({"bash_id": "bash_3"}),
                &format!("building {turn}/200 modules [{:.1}s]", turn as f64 * 1.7),
                false,
            )
        }
        fn monitor_notification(human_input: bool) -> AgentMessage {
            let mut monitor = serde_json::json!({"id":"bash_7","description":"team chat","eventCount":1,"kinds":["line"]});
            if human_input {
                monitor["humanInput"] = true.into();
            }
            AgentMessage::Custom(CustomAgentMessage::Custom(
                serde_json::from_value(serde_json::json!({
                    "role": "custom",
                    "customType": crate::continuation::MONITOR_NOTIFICATION_CUSTOM_TYPE,
                    "content": "<system-reminder>Monitor event(team chat): can you also check the logs?</system-reminder>",
                    "display": false,
                    "details": {"monitors": [monitor]},
                    "timestamp": 1
                }))
                .unwrap(),
            ))
        }
        struct Harness {
            reference: crate::types::GoalStoreRef,
            runtime: Arc<GoalRuntime>,
            owner: Arc<GoalDelivery>,
            capture: Arc<Capture>,
            branch: Arc<Branch>,
            context: ExtensionContext,
            session: maho_core::agent_session::AgentSession,
            _dir: tempfile::TempDir,
        }
        impl Harness {
            async fn start() -> Self {
                let dir = tempfile::tempdir().unwrap();
                let reference = crate::types::GoalStoreRef {
                    base_dir: dir.path().into(),
                    thread_id: "s".into(),
                };
                let stored = reference.clone();
                let resolver: crate::accounting_hooks::GoalStoreReference =
                    Arc::new(move |_| stored.clone());
                let runtime = Arc::new(GoalRuntime::new(resolver.clone(), Arc::new(|| 0.0)));
                let capture = Arc::new(Capture(Mutex::new(Vec::new())));
                let transport = ExtensionRuntime::default();
                transport.bind(capture.clone());
                let api = ExtensionApi::new(
                    LoadedExtension::new("goal", "/tmp".into(), Default::default()),
                    Default::default(),
                    Default::default(),
                    transport,
                );
                let owner = Arc::new(GoalDelivery::new(
                    runtime.clone(),
                    resolver,
                    Arc::new(|| 0.0),
                    &api,
                ));
                let mut context = crate::test_context::context();
                let session = crate::test_context::bind_session(&mut context);
                context.has_ui = false;
                let branch = Arc::new(Branch {
                    entries: Mutex::new(Vec::new()),
                    actions: session.extension_context_actions(),
                });
                context.session_manager = branch.clone();
                crate::store::create_goal(&reference, "Keep working", None, 0)
                    .await
                    .unwrap();
                Self {
                    reference,
                    runtime,
                    owner,
                    capture,
                    branch,
                    context,
                    session,
                    _dir: dir,
                }
            }
            async fn dispatch(&self, event: ExtensionEvent) {
                let goal = self.runtime.event(&event, &self.context).await.unwrap();
                self.owner
                    .event(&event, &self.context, goal.as_ref())
                    .await
                    .unwrap();
            }
            async fn turn(&self, messages: Vec<AgentMessage>) {
                self.dispatch(ExtensionEvent::AgentStart).await;
                let last = messages
                    .iter()
                    .rev()
                    .find_map(AgentMessage::as_assistant)
                    .unwrap();
                self.branch.entries.lock().unwrap().push(SessionEntry {
                    id: "a".into(),
                    parent_id: None,
                    timestamp: String::new(),
                    kind: "message".into(),
                    data: serde_json::json!({"message": last}),
                });
                self.dispatch(ExtensionEvent::AgentEnd {
                    messages,
                    aborted: Some(false),
                    abort_source: None,
                    will_retry: Some(false),
                })
                .await;
            }
            fn sent(&self) -> usize {
                self.capture.0.lock().unwrap().len()
            }
            fn goal(&self) -> Goal {
                crate::store::read_goal(&self.reference).unwrap().unwrap()
            }
            async fn finish(self) {
                self.dispatch(ExtensionEvent::SessionShutdown(SessionShutdownEvent {
                    reason: SessionReason::Quit,
                    target_session_file: None,
                    signal: None,
                }))
                .await;
                self.session.dispose().await;
            }
        }
        const LIMIT: usize = crate::continuation::GOAL_NO_PROGRESS_CONTINUATION_LIMIT as usize;
        fn assert_blocked_no_progress(goal: &Goal) {
            assert_eq!(goal.status, GoalStatus::Blocked);
            assert_eq!(
                goal.blocked_reason.as_deref(),
                Some(crate::continuation_recovery::NO_PROGRESS_BLOCKED_REASON)
            );
        }
        #[tokio::test]
        async fn a_varied_narration_loop_waits_for_input_after_the_idle_streak() {
            let harness = Harness::start().await;
            let idle = crate::continuation::GOAL_IDLE_REPLY_STREAK as usize;
            for index in 1..=idle {
                harness
                    .turn(narration(&format!("still thinking about it, take {index}")))
                    .await;
            }
            assert_eq!(harness.sent(), idle - 1);
            let goal = harness.goal();
            assert_eq!(goal.status, GoalStatus::Active);
            assert!(goal.continuation_stopped_at.is_some());
            // `/goal resume` gives the goal its replies back.
            (harness.owner.queue_callback())(&harness.context, &goal)
                .await
                .unwrap();
            harness.turn(narration("back at it")).await;
            assert_eq!(harness.sent(), idle + 1);
            assert_eq!(harness.goal().continuation_stopped_at, None);
            harness.finish().await;
        }
        #[tokio::test]
        async fn a_user_turn_that_leaves_a_channel_live_waits_on_it_instead_of_the_grace() {
            let harness = Harness::start().await;
            {
                let mut monitor = harness.runtime.monitor.lock().unwrap();
                monitor.set_wake_source_count("terminal-monitors", 1.0, &[], 0.0, 1000.0);
                monitor.ended_turn_was_user_initiated = true;
            }
            harness.turn(narration("the build is still running")).await;
            assert_eq!(harness.sent(), 0);
            assert_eq!(
                harness
                    .runtime
                    .monitor
                    .lock()
                    .unwrap()
                    .scheduled_continuation(),
                Some(crate::wait_progress::GoalWaitKind::Monitor)
            );
            harness.finish().await;
        }
        #[tokio::test]
        async fn an_unanswered_question_stops_the_goal_after_two_reminders() {
            let harness = Harness::start().await;
            let goal = harness.goal();
            {
                let mut monitor = harness.runtime.monitor.lock().unwrap();
                monitor.sync_goal(Some(&goal));
                monitor.set_wake_source_count("ask-user", 1.0, &[], 0.0, 1000.0);
            }
            for _ in 0..3 {
                harness
                    .owner
                    .queue(
                        &harness.context,
                        &goal,
                        GoalContinuationPath::MonitorDelayed,
                    )
                    .await
                    .unwrap();
                harness.owner.pending.store(false, Ordering::Release);
            }
            assert_eq!(harness.sent(), 2);
            let goal = harness.goal();
            assert_eq!(goal.status, GoalStatus::Active);
            assert!(goal.awaits_input());
            // A reload starts with fresh counters and still sends no further reminder.
            harness
                .runtime
                .monitor
                .lock()
                .unwrap()
                .reset_continuation_state();
            for path in [
                GoalContinuationPath::SessionStart,
                GoalContinuationPath::MonitorDelayed,
            ] {
                harness
                    .owner
                    .queue(&harness.context, &goal, path)
                    .await
                    .unwrap();
            }
            assert_eq!(harness.sent(), 2);
            assert!(harness.goal().awaits_input());
            // Input resumes it.
            crate::store::reset_continuation_streak(&harness.reference, true)
                .await
                .unwrap();
            harness
                .owner
                .queue(&harness.context, &goal, GoalContinuationPath::SessionStart)
                .await
                .unwrap();
            assert_eq!(harness.sent(), 3);
            harness.finish().await;
        }
        #[tokio::test]
        async fn never_stops_a_session_that_keeps_making_real_edits() {
            let harness = Harness::start().await;
            let turns = LIMIT + 20;
            for index in 1..=turns {
                harness.turn(edit_turn(index)).await;
            }
            assert_eq!(harness.sent(), turns);
            let goal = harness.goal();
            assert_eq!(goal.status, GoalStatus::Active);
            assert_eq!(goal.no_progress_continuations, Some(1));
            harness.finish().await;
        }
        #[tokio::test]
        async fn stops_tool_loops_that_fail_or_only_vary_noise_at_the_guard() {
            for loop_turn in [
                same_failing_test_turn as fn(usize) -> Vec<AgentMessage>,
                swallowed_exit_with_counter_arg_turn,
            ] {
                let harness = Harness::start().await;
                for index in 1..=LIMIT + 1 {
                    harness.turn(loop_turn(index)).await;
                }
                assert_eq!(harness.sent(), LIMIT);
                assert_blocked_no_progress(&harness.goal());
                harness.finish().await;
            }
        }
        #[tokio::test]
        async fn keeps_counting_a_poll_whose_build_counter_advances_as_progress() {
            let harness = Harness::start().await;
            let turns = LIMIT + 20;
            for index in 1..=turns {
                harness.turn(advancing_poll_turn(index)).await;
            }
            assert_eq!(harness.sent(), turns);
            assert_eq!(harness.goal().status, GoalStatus::Active);
            harness.finish().await;
        }
        #[tokio::test]
        async fn human_input_monitor_delivery_resets_the_guard_and_machine_status_does_not() {
            let harness = Harness::start().await;
            for index in 1..LIMIT {
                harness.turn(same_failing_test_turn(index)).await;
            }
            assert_eq!(
                harness.goal().no_progress_continuations,
                Some(LIMIT as u64 - 1)
            );
            let mut human = vec![monitor_notification(true)];
            human.extend(narration("on it, checking the logs"));
            harness.turn(human).await;
            let goal = harness.goal();
            assert_eq!(goal.status, GoalStatus::Active);
            assert_eq!(goal.no_progress_continuations, Some(1));
            assert_eq!(goal.unattended_continuations, Some(1));
            harness.finish().await;

            let harness = Harness::start().await;
            for index in 1..LIMIT {
                harness.turn(same_failing_test_turn(index)).await;
            }
            let mut machine = vec![monitor_notification(false)];
            machine.extend(narration("build is still running"));
            harness.turn(machine).await;
            assert_eq!(harness.goal().no_progress_continuations, Some(LIMIT as u64));
            harness.turn(narration("still waiting on the build")).await;
            assert_blocked_no_progress(&harness.goal());
            harness.finish().await;
        }
    }
    #[tokio::test]
    async fn restored_end_evaluates_lifecycle_facts_after_session_start_and_prioritizes_live_end() {
        use maho_ext_api::*;
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = crate::test_context::context();
        ctx.cwd = dir.path().into();
        ctx.agent_dir = dir.path().join("agent");
        let session = crate::test_context::bind_session(&mut ctx);
        ctx.goal_store_file = Some(dir.path().join("goal.json"));
        let reference_dir = dir.path().to_path_buf();
        let reference: crate::accounting_hooks::GoalStoreReference =
            Arc::new(move |_| crate::types::GoalStoreRef {
                base_dir: reference_dir.clone(),
                thread_id: "delivery-test".into(),
            });
        let store_ref = reference(&ctx);
        let created = crate::store::create_goal(&store_ref, "build parser", None, 100)
            .await
            .unwrap();
        let runtime = Arc::new(GoalRuntime::new(reference.clone(), Arc::new(|| 1000.0)));
        let transport = ExtensionRuntime::default();
        transport.bind(Arc::new(Capture(Mutex::new(Vec::new()))));
        let api = ExtensionApi::new(
            LoadedExtension::new("goal", dir.path().into(), Default::default()),
            Default::default(),
            Default::default(),
            transport,
        );
        let delivery = Arc::new(GoalDelivery::new(
            runtime,
            reference.clone(),
            Arc::new(|| 1000.0),
            &api,
        ));
        delivery
            .event(
                &ExtensionEvent::SessionStart(SessionStartEvent {
                    sizes_only: false,
                    reason: SessionReason::Startup,
                    initial_model_provenance: None,
                    previous_session_file: None,
                    attended: None,
                }),
                &ctx,
                None,
            )
            .await
            .unwrap();

        let initial_facts = delivery.lifecycle.collect_facts().unwrap();
        assert_eq!(
            initial_facts.goal.as_ref().map(|g| g.id.as_str()),
            Some(created.id.as_str())
        );
        assert!(initial_facts.input.is_none());
        assert!(initial_facts.todo_outcome.is_none());

        let restored_end = maho_core::agent_abort_provenance::AgentEndEvent {
            messages: vec![maho_agent::types::AgentMessage::Llm(
                maho_ai::types::Message::Assistant(Arc::new(
                    maho_ai::providers::faux::faux_assistant_message(
                        "Restored progress",
                        Default::default(),
                    ),
                )),
            )],
            will_retry: false,
            aborted: false,
            abort_source: None,
        };
        let restored_facts = delivery
            .lifecycle
            .collect_goal_lifecycle_facts(Some(&restored_end), None)
            .unwrap();
        assert!(restored_facts.input.is_some());
        let restored_input = restored_facts.input.unwrap();
        assert_eq!(restored_input.ended_by, "clean");

        let custom_goal = Goal {
            id: "override-goal".into(),
            status: GoalStatus::Active,
            ..created.clone()
        };
        let overridden_facts = delivery
            .lifecycle
            .collect_goal_lifecycle_facts(Some(&restored_end), Some(Some(&custom_goal)))
            .unwrap();
        assert_eq!(
            overridden_facts.goal.as_ref().map(|g| g.id.as_str()),
            Some("override-goal")
        );

        let live_end = maho_core::agent_abort_provenance::AgentEndEvent {
            messages: vec![maho_agent::types::AgentMessage::Llm(
                maho_ai::types::Message::Assistant(Arc::new(
                    maho_ai::providers::faux::faux_assistant_message(
                        "Live end turn",
                        Default::default(),
                    ),
                )),
            )],
            will_retry: false,
            aborted: true,
            abort_source: Some(AbortSource::User),
        };
        delivery
            .event(
                &ExtensionEvent::AgentEnd {
                    messages: live_end.messages.clone(),
                    aborted: Some(true),
                    abort_source: Some(AbortSource::User),
                    will_retry: Some(false),
                },
                &ctx,
                None,
            )
            .await
            .unwrap();

        let live_facts = delivery
            .lifecycle
            .collect_goal_lifecycle_facts(Some(&restored_end), None)
            .unwrap();
        assert_eq!(live_facts.input.expect("live input").ended_by, "user-abort");
        assert!(live_facts.todo_outcome.is_some());

        delivery
            .event(
                &ExtensionEvent::SessionShutdown(SessionShutdownEvent {
                    reason: SessionReason::Quit,
                    target_session_file: None,
                    signal: None,
                }),
                &ctx,
                None,
            )
            .await
            .expect("shutdown delivery");
        session.dispose().await;
    }
}
