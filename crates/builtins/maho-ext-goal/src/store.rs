use crate::goal_file_lock::with_goal_file_lock;
pub use crate::persistence::goal_file_path;
use crate::{
    errors::GoalError,
    persistence::{encoded_thread_id, read_goal_file},
    transitions::transition_goal_status,
    types::{
        Goal, GoalAccountingMode, GoalStatus, GoalStoreRef, GoalUpdate, GoalUpdateSource,
        TokenUsageSnapshot,
    },
    validation::{resolve_token_budget, validate_objective},
};
use std::{fs, io::Write, path::PathBuf};
pub fn goal_history_file_path(reference: &GoalStoreRef) -> PathBuf {
    reference
        .base_dir
        .join(format!("{}.history.jsonl", encoded_thread_id(reference)))
}
pub fn objective_full_text_file_name(reference: &GoalStoreRef) -> String {
    format!("{}.objective-full.txt", encoded_thread_id(reference))
}
pub fn objective_full_text_file_path(reference: &GoalStoreRef) -> PathBuf {
    reference
        .base_dir
        .join(objective_full_text_file_name(reference))
}
pub fn read_goal(reference: &GoalStoreRef) -> Result<Option<Goal>, GoalError> {
    read_goal_file(reference)
}
/// Imports a legacy pi-goal store under the goal lock, so a concurrent mutation cannot overwrite the import.
pub async fn migrate_legacy_goal(reference: &GoalStoreRef) -> Result<Option<Goal>, GoalError> {
    with_goal_file_lock(reference, |_held| async {
        crate::persistence::migrate_legacy_goal_file_default(reference)
    })
    .await
}
/// `migrateLegacyGoal` with an explicit standalone agent dir, under the same goal lock.
pub async fn migrate_legacy_goal_from(
    reference: &GoalStoreRef,
    standalone_agent_dir: &std::path::Path,
) -> Result<Option<Goal>, GoalError> {
    with_goal_file_lock(reference, |_held| async {
        crate::persistence::migrate_legacy_goal_file(reference, standalone_agent_dir)
    })
    .await
}
pub async fn write_goal(reference: &GoalStoreRef, goal: Option<&Goal>) -> Result<(), GoalError> {
    with_goal_file_lock(reference, |held| async move {
        held.write(goal)?;
        crate::lifecycle_facts::notify_transition(reference, goal);
        Ok(())
    })
    .await
}
fn fresh_goal(
    reference: &GoalStoreRef,
    objective: String,
    status: GoalStatus,
    token_budget: Option<u64>,
    now: u64,
) -> Goal {
    Goal {
        id: uuid::Uuid::new_v4().to_string(),
        thread_id: reference.thread_id.clone(),
        objective,
        status,
        token_budget,
        tokens_used: 0,
        time_used_seconds: 0.0,
        consecutive_continuations: Some(0),
        unattended_continuations: Some(0),
        no_progress_continuations: Some(0),
        last_continuation_signature: None,
        continuation_stopped_at: None,
        continuation_stopped_detail: None,
        created_at: now,
        updated_at: now,
        last_started_at: (status == GoalStatus::Active).then_some(now),
        blocked_reason: None,
        blocked_at: None,
        completed_at: (status == GoalStatus::Complete).then_some(now),
    }
}
pub async fn create_goal(
    reference: &GoalStoreRef,
    objective: &str,
    token_budget: Option<f64>,
    now: u64,
) -> Result<Goal, GoalError> {
    with_goal_file_lock(reference, |held| async move {
        let validated = validate_objective(objective, &objective_full_text_file_name(reference))?;
        let current = read_goal_file(reference)?;
        if current
            .as_ref()
            .is_some_and(|g| g.status != GoalStatus::Complete)
        {
            return Err(GoalError::AlreadyExists(
                "cannot create a new goal because this thread already has a goal".into(),
            ));
        }
        if validated.truncated {
            held.assert_held()?;
            write_full_objective_text(reference, objective)?;
        }
        if let Some(current) = current {
            held.assert_held()?;
            archive_goal(reference, &current)?;
        }
        let goal = fresh_goal(
            reference,
            validated.objective,
            GoalStatus::Active,
            resolve_token_budget(None, token_budget.map(Some))?,
            now,
        );
        held.write(Some(&goal))?;
        crate::lifecycle_facts::notify_transition(reference, Some(&goal));
        Ok(goal)
    })
    .await
}
pub async fn update_goal(
    reference: &GoalStoreRef,
    update: &GoalUpdate,
    source: GoalUpdateSource,
    now: u64,
) -> Result<Goal, GoalError> {
    with_goal_file_lock(reference, |held| async move {
        let current = read_goal_file(reference)?
            .ok_or_else(|| GoalError::NotFound("cannot update goal: no goal exists".into()))?;
        let validated = update
            .objective
            .as_ref()
            .map(|value| validate_objective(value, &objective_full_text_file_name(reference)))
            .transpose()?;
        let objective = validated
            .as_ref()
            .map_or_else(|| current.objective.clone(), |v| v.objective.clone());
        let token_budget = resolve_token_budget(current.token_budget, update.token_budget)?;
        let now = now.max(current.updated_at.saturating_add(1));
        let replaces = update.objective.is_some()
            && (objective != current.objective || current.status == GoalStatus::Complete);
        let requested_status = update
            .status
            .or_else(|| update.objective.as_ref().map(|_| GoalStatus::Active));
        let next = if replaces {
            let status = requested_status.unwrap_or(GoalStatus::Active);
            if status == GoalStatus::Blocked {
                return Err(GoalError::InvalidMutation(
                    "objective replacement cannot create a blocked goal".into(),
                ));
            }
            fresh_goal(reference, objective, status, token_budget, now)
        } else {
            let previous_status = current.status;
            let mut current = current;
            current.objective = objective;
            let mut next = transition_goal_status(
                &current,
                requested_status.unwrap_or(current.status),
                source,
                update.reason.as_deref(),
                now,
            )?;
            if next.status != previous_status {
                next.consecutive_continuations = Some(0);
                next.unattended_continuations = Some(0);
                next.no_progress_continuations = Some(0);
                next.last_continuation_signature = None;
                next.continuation_stopped_at = None;
                next.continuation_stopped_detail = None;
            }
            if source == GoalUpdateSource::User && requested_status == Some(GoalStatus::Active) {
                next.consecutive_continuations = Some(0);
                next.unattended_continuations = Some(0);
                next.no_progress_continuations = Some(0);
                next.last_continuation_signature = None;
                next.continuation_stopped_at = None;
                next.continuation_stopped_detail = None;
                next.last_started_at.get_or_insert(now);
            }
            next.token_budget = token_budget;
            next
        };
        if validated.as_ref().is_some_and(|v| v.truncated) {
            held.assert_held()?;
            write_full_objective_text(reference, update.objective.as_deref().unwrap_or(""))?;
        }
        held.write(Some(&next))?;
        crate::lifecycle_facts::notify_transition(reference, Some(&next));
        Ok(next)
    })
    .await
}
pub fn archive_goal(reference: &GoalStoreRef, goal: &Goal) -> Result<(), GoalError> {
    fs::create_dir_all(&reference.base_dir).map_err(|e| GoalError::Io(e.to_string()))?;
    let line = serde_json::to_string(goal).map_err(|e| GoalError::Json(e.to_string()))?;
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(goal_history_file_path(reference))
        .map_err(|e| GoalError::Io(e.to_string()))?;
    writeln!(file, "{line}").map_err(|e| GoalError::Io(e.to_string()))
}
/// `nowSeconds()`: upstream stamps `lastStartedAt` with whole epoch seconds.
fn now_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}
fn write_full_objective_text(reference: &GoalStoreRef, objective: &str) -> Result<(), GoalError> {
    fs::create_dir_all(&reference.base_dir)
        .and_then(|()| fs::write(objective_full_text_file_path(reference), objective))
        .map_err(|e| GoalError::Io(e.to_string()))
}
pub async fn clear_goal(reference: &GoalStoreRef) -> Result<bool, GoalError> {
    with_goal_file_lock(reference, |held| async move {
        let existed = read_goal_file(reference)?.is_some();
        held.write(None)?;
        crate::lifecycle_facts::notify_transition(reference, None);
        Ok(existed)
    })
    .await
}
pub async fn account_goal_usage(
    reference: &GoalStoreRef,
    usage: &TokenUsageSnapshot,
    elapsed_seconds: f64,
    mode: GoalAccountingMode,
    expected_goal_id: Option<&str>,
    now: u64,
) -> Result<Option<Goal>, GoalError> {
    with_goal_file_lock(reference, |held| async move {
        let Some(mut goal) = read_goal_file(reference)? else {
            return Ok(None);
        };
        let can_account = match mode {
            GoalAccountingMode::Active => goal.status == GoalStatus::Active,
            GoalAccountingMode::ActiveOrBlocked => {
                matches!(goal.status, GoalStatus::Active | GoalStatus::Blocked)
            }
            GoalAccountingMode::ActiveOrComplete => {
                matches!(goal.status, GoalStatus::Active | GoalStatus::Complete)
            }
        };
        if expected_goal_id.is_some_and(|id| id != goal.id) || !can_account {
            return Ok(Some(goal));
        }
        goal.tokens_used = goal
            .tokens_used
            .saturating_add(usage.input)
            .saturating_add(usage.output)
            .min(9_007_199_254_740_991);
        goal.time_used_seconds += elapsed_seconds.trunc().max(0.0);
        // Upstream `accountGoalUsage` restarts the elapsed window each pass; without it the later
        // stop re-adds the whole goal duration from the original start.
        if goal.status == GoalStatus::Active && goal.last_started_at.is_some() {
            goal.last_started_at = Some(now);
        }
        goal.updated_at = now.max(goal.updated_at.saturating_add(1));
        held.write(Some(&goal))?;
        Ok(Some(goal))
    })
    .await
}
pub async fn record_continuation_delivered(
    reference: &GoalStoreRef,
    signature: &str,
    expected_goal_id: Option<&str>,
    count_unattended: bool,
    count_streak: bool,
) -> Result<Option<Goal>, GoalError> {
    with_goal_file_lock(reference, |held| async move {
        let Some(mut goal) = read_goal_file(reference)? else {
            return Ok(None);
        };
        if expected_goal_id.is_some_and(|id| id != goal.id) {
            return Ok(None);
        }
        // A timer can hold a snapshot from before another caller persisted the stop; only input or a resume may
        // clear it, never delivery of the old wake.
        if goal.awaits_input() {
            return Ok(None);
        }
        goal.consecutive_continuations = Some(
            goal.consecutive_continuations
                .unwrap_or(0)
                .saturating_add(u64::from(count_streak)),
        );
        goal.unattended_continuations = Some(
            goal.unattended_continuations
                .unwrap_or(0)
                .saturating_add(u64::from(count_unattended)),
        );
        goal.no_progress_continuations = Some(
            goal.no_progress_continuations
                .unwrap_or(0)
                .saturating_add(u64::from(count_unattended)),
        );
        goal.last_continuation_signature = Some(signature.into());
        goal.continuation_stopped_at = None;
        goal.continuation_stopped_detail = None;
        // Upstream `recordContinuationDelivered` restarts the elapsed window of an active goal, so a
        // stop after a cleared window charges only the interval since this delivery.
        if goal.status == GoalStatus::Active && goal.last_started_at.is_none() {
            goal.last_started_at = Some(now_seconds());
        }
        held.write(Some(&goal))?;
        Ok(Some(goal))
    })
    .await
}
/// `resetContinuationStreak(ref, { unattended, progress })`: `unattended` (human input) clears both
/// the unattended and no-progress counters; `progress` clears only the no-progress counter.
pub async fn reset_continuation_streak(
    reference: &GoalStoreRef,
    unattended: bool,
) -> Result<Option<Goal>, GoalError> {
    reset_continuation_streak_with_progress(reference, unattended, false).await
}
pub async fn reset_continuation_streak_with_progress(
    reference: &GoalStoreRef,
    unattended: bool,
    progress: bool,
) -> Result<Option<Goal>, GoalError> {
    with_goal_file_lock(reference, |held| async move {
        let Some(mut goal) = read_goal_file(reference)? else {
            return Ok(None);
        };
        goal.consecutive_continuations = Some(0);
        if unattended {
            goal.unattended_continuations = Some(0);
        }
        if unattended || progress {
            goal.no_progress_continuations = Some(0);
        }
        goal.last_continuation_signature = None;
        goal.continuation_stopped_at = None;
        goal.continuation_stopped_detail = None;
        // Upstream `resetContinuationStreak` restarts the elapsed window on human input only.
        if unattended && goal.status == GoalStatus::Active && goal.last_started_at.is_none() {
            goal.last_started_at = Some(now_seconds());
        }
        held.write(Some(&goal))?;
        Ok(Some(goal))
    })
    .await
}
/// Records an automatic-continuation stop once per active snapshot (`recordGoalContinuationStopped`).
/// A guard `blocked_reason` blocks the goal and clears its continuation counters; `None` only closes
/// elapsed accounting. Returns the current goal and whether this call recorded the stop.
pub async fn record_goal_continuation_stopped(
    reference: &GoalStoreRef,
    expected: &Goal,
    at: u64,
    blocked_reason: Option<&str>,
    stop_reason: &str,
) -> Result<(Option<Goal>, bool), GoalError> {
    with_goal_file_lock(reference, |held| async move {
        let current = read_goal_file(reference)?;
        let Some(goal) = current.as_ref().filter(|goal| {
            goal.id == expected.id
                && goal.status == GoalStatus::Active
                && !(blocked_reason.is_none() && goal.continuation_stopped_at.is_some())
                && goal.last_continuation_signature == expected.last_continuation_signature
                && goal.consecutive_continuations == expected.consecutive_continuations
        }) else {
            return Ok((current, false));
        };
        let updated_at = goal.updated_at.saturating_add(1).max(at / 1000);
        let mut next = match blocked_reason {
            None => {
                let mut next = goal.clone();
                next.updated_at = updated_at;
                if let Some(started) = next.last_started_at {
                    next.time_used_seconds += (at / 1000).saturating_sub(started) as f64;
                }
                next
            }
            Some(reason) => {
                let mut next = transition_goal_status(
                    goal,
                    GoalStatus::Blocked,
                    GoalUpdateSource::Model,
                    Some(reason),
                    updated_at,
                )?;
                next.consecutive_continuations = Some(0);
                next.unattended_continuations = Some(0);
                next.no_progress_continuations = Some(0);
                next.last_continuation_signature = None;
                next
            }
        };
        next.last_started_at = None;
        next.continuation_stopped_at = Some(at);
        next.continuation_stopped_detail = Some(crate::types::GoalContinuationStoppedDetail {
            reason: stop_reason.into(),
            consecutive_continuations: expected.consecutive_continuations.unwrap_or(0),
            unattended_continuations: expected.unattended_continuations.unwrap_or(0),
            no_progress_continuations: expected.no_progress_continuations.unwrap_or(0),
        });
        held.write(Some(&next))?;
        if blocked_reason.is_some() {
            crate::lifecycle_facts::notify_transition(reference, Some(&next));
        }
        Ok((Some(next), true))
    })
    .await
}
#[cfg(test)]
mod tests {
    use super::*;
    fn reference(dir: &tempfile::TempDir) -> GoalStoreRef {
        GoalStoreRef {
            base_dir: dir.path().join("goal"),
            thread_id: "thread".into(),
        }
    }
    #[tokio::test]
    async fn upstream_status_updates_preserve_usage_and_replacement_clears_it() {
        let dir = tempfile::tempdir().unwrap();
        let reference = reference(&dir);
        let original = create_goal(&reference, "Original", None, 1).await.unwrap();
        account_goal_usage(
            &reference,
            &TokenUsageSnapshot {
                input: 23,
                output: 2,
                cache_read: 0,
                cache_write: 4,
                total_tokens: 25,
            },
            70.0,
            GoalAccountingMode::Active,
            None,
            2,
        )
        .await
        .unwrap();
        let paused = update_goal(
            &reference,
            &GoalUpdate {
                status: Some(GoalStatus::Paused),
                ..Default::default()
            },
            GoalUpdateSource::User,
            3,
        )
        .await
        .unwrap();
        assert_eq!(paused.id, original.id);
        assert_eq!(paused.tokens_used, 25);
        assert_eq!(paused.time_used_seconds, 70.0);
        let replaced = update_goal(
            &reference,
            &GoalUpdate {
                objective: Some("Replacement".into()),
                ..Default::default()
            },
            GoalUpdateSource::User,
            4,
        )
        .await
        .unwrap();
        assert_ne!(replaced.id, original.id);
        assert_eq!(replaced.tokens_used, 0);
        assert_eq!(replaced.time_used_seconds, 0.0);
        assert_eq!(replaced.status, GoalStatus::Active);
    }
    #[tokio::test]
    async fn upstream_new_goal_and_objective_replacement_reset_all_tracking() {
        let dir = tempfile::tempdir().unwrap();
        let reference = reference(&dir);
        let original = create_goal(&reference, "First", None, 1).await.unwrap();
        assert_eq!(original.consecutive_continuations, Some(0));
        assert_eq!(original.unattended_continuations, Some(0));
        assert!(original.last_continuation_signature.is_none());
        record_continuation_delivered(&reference, "signature", Some(&original.id), true, true)
            .await
            .unwrap();
        let next = update_goal(
            &reference,
            &GoalUpdate {
                objective: Some("Second".into()),
                ..Default::default()
            },
            GoalUpdateSource::User,
            2,
        )
        .await
        .unwrap();
        assert_ne!(next.id, original.id);
        assert_eq!(next.consecutive_continuations, Some(0));
        assert_eq!(next.unattended_continuations, Some(0));
        assert!(next.last_continuation_signature.is_none());
    }
    #[tokio::test]
    async fn upstream_clear_preserves_versioned_null_envelope() {
        let dir = tempfile::tempdir().unwrap();
        let reference = reference(&dir);
        create_goal(&reference, "Work", None, 1).await.unwrap();
        clear_goal(&reference).await.unwrap();
        let envelope: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(goal_file_path(&reference)).unwrap()).unwrap();
        assert_eq!(envelope, serde_json::json!({"version":1,"goal":null}));
    }
    #[tokio::test]
    async fn upstream_delivery_roundtrip_keeps_signature_and_both_counters() {
        let dir = tempfile::tempdir().unwrap();
        let reference = reference(&dir);
        let original = create_goal(&reference, "Work", None, 1).await.unwrap();
        record_continuation_delivered(&reference, "first", Some(&original.id), true, true)
            .await
            .unwrap();
        let delivered =
            record_continuation_delivered(&reference, "second", Some(&original.id), true, true)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(read_goal(&reference).unwrap(), Some(delivered.clone()));
        assert_eq!(delivered.consecutive_continuations, Some(2));
        assert_eq!(delivered.unattended_continuations, Some(2));
        assert_eq!(
            delivered.last_continuation_signature.as_deref(),
            Some("second")
        );
    }
    #[tokio::test]
    async fn upstream_replaced_goal_rejects_stale_continuation_admission() {
        let dir = tempfile::tempdir().unwrap();
        let reference = reference(&dir);
        let original = create_goal(&reference, "Original", None, 1).await.unwrap();
        let replacement = update_goal(
            &reference,
            &GoalUpdate {
                objective: Some("Replacement".into()),
                ..Default::default()
            },
            GoalUpdateSource::User,
            2,
        )
        .await
        .unwrap();
        assert!(
            record_continuation_delivered(&reference, "stale", Some(&original.id), true, true)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(read_goal(&reference).unwrap(), Some(replacement));
    }
    #[tokio::test]
    async fn upstream_completion_stamps_time_and_user_resume_retains_identity() {
        let dir = tempfile::tempdir().unwrap();
        let reference = reference(&dir);
        let first = create_goal(&reference, "Finish", None, 1).await.unwrap();
        let completed = update_goal(
            &reference,
            &GoalUpdate {
                status: Some(GoalStatus::Complete),
                ..Default::default()
            },
            GoalUpdateSource::Model,
            2,
        )
        .await
        .unwrap();
        assert_eq!(completed.completed_at, Some(2));
        assert!(completed.last_started_at.is_none());
        record_continuation_delivered(&reference, "completed", Some(&first.id), true, true)
            .await
            .unwrap();
        assert!(
            update_goal(
                &reference,
                &GoalUpdate {
                    status: Some(GoalStatus::Paused),
                    ..Default::default()
                },
                GoalUpdateSource::User,
                3
            )
            .await
            .is_err()
        );
        let resumed = update_goal(
            &reference,
            &GoalUpdate {
                status: Some(GoalStatus::Active),
                ..Default::default()
            },
            GoalUpdateSource::User,
            3,
        )
        .await
        .unwrap();
        assert_eq!(resumed.id, first.id);
        assert_eq!(resumed.status, GoalStatus::Active);
        assert!(resumed.completed_at.is_none());
        assert_eq!(resumed.objective, first.objective);
        assert_eq!(resumed.consecutive_continuations, Some(0));
        assert!(resumed.last_continuation_signature.is_none());
        assert!(resumed.last_started_at.unwrap() > completed.updated_at);
        assert_eq!(read_goal(&reference).unwrap(), Some(resumed));
    }
    #[tokio::test]
    async fn upstream_matching_objective_resumes_same_nonterminal_identity() {
        let dir = tempfile::tempdir().unwrap();
        let reference = reference(&dir);
        let first = create_goal(&reference, "Same", None, 1).await.unwrap();
        let paused = update_goal(
            &reference,
            &GoalUpdate {
                status: Some(GoalStatus::Paused),
                ..Default::default()
            },
            GoalUpdateSource::User,
            2,
        )
        .await
        .unwrap();
        let resumed = update_goal(
            &reference,
            &GoalUpdate {
                objective: Some("Same".into()),
                ..Default::default()
            },
            GoalUpdateSource::User,
            3,
        )
        .await
        .unwrap();
        assert_eq!(paused.id, first.id);
        assert_eq!(resumed.id, first.id);
        assert_eq!(resumed.status, GoalStatus::Active);
    }
    #[tokio::test]
    async fn upstream_large_accounting_never_changes_status() {
        let dir = tempfile::tempdir().unwrap();
        let reference = reference(&dir);
        create_goal(&reference, "Tracked", None, 1).await.unwrap();
        let usage = TokenUsageSnapshot {
            input: 10_000_000,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            total_tokens: 10_000_000,
        };
        let goal = account_goal_usage(&reference, &usage, 4.0, GoalAccountingMode::Active, None, 2)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(goal.status, GoalStatus::Active);
        assert_eq!(goal.tokens_used, 10_000_000);
        assert_eq!(goal.time_used_seconds, 4.0);
    }
    #[tokio::test]
    async fn upstream_paused_goal_does_not_account_active_usage() {
        let dir = tempfile::tempdir().unwrap();
        let reference = reference(&dir);
        create_goal(&reference, "Tracked", None, 1).await.unwrap();
        update_goal(
            &reference,
            &GoalUpdate {
                status: Some(GoalStatus::Paused),
                ..Default::default()
            },
            GoalUpdateSource::User,
            2,
        )
        .await
        .unwrap();
        let usage = TokenUsageSnapshot {
            input: 25,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            total_tokens: 25,
        };
        let goal = account_goal_usage(&reference, &usage, 3.0, GoalAccountingMode::Active, None, 3)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(goal.status, GoalStatus::Paused);
        assert_eq!(goal.tokens_used, 0);
        assert_eq!(goal.time_used_seconds, 0.0);
    }
    #[tokio::test]
    async fn upstream_delivery_and_reset_preserve_updated_at() {
        let dir = tempfile::tempdir().unwrap();
        let reference = reference(&dir);
        let original = create_goal(&reference, "Steady", None, 7).await.unwrap();
        let delivered =
            record_continuation_delivered(&reference, "signature", Some(&original.id), true, true)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(delivered.updated_at, original.updated_at);
        assert_eq!(
            read_goal(&reference).unwrap().unwrap().updated_at,
            original.updated_at
        );
        let reset = reset_continuation_streak(&reference, true)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reset.updated_at, original.updated_at);
        assert_eq!(reset.consecutive_continuations, Some(0));
        assert!(reset.last_continuation_signature.is_none());
    }
    #[tokio::test]
    async fn upstream_absent_goal_streak_helpers_return_none() {
        let dir = tempfile::tempdir().unwrap();
        let reference = reference(&dir);
        assert!(
            record_continuation_delivered(&reference, "signature", None, true, true)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            reset_continuation_streak(&reference, true)
                .await
                .unwrap()
                .is_none()
        );
    }
    #[tokio::test]
    async fn stopped_continuation_is_durable_cleared_on_delivery_and_resume() {
        let dir = tempfile::tempdir().unwrap();
        let reference = reference(&dir);
        let goal = create_goal(&reference, "work", None, 1).await.unwrap();
        let (stopped, recorded) =
            record_goal_continuation_stopped(&reference, &goal, 5000, None, "stale")
                .await
                .unwrap();
        assert!(recorded);
        let stopped = stopped.unwrap();
        assert_eq!(stopped.continuation_stopped_at, Some(5000));
        assert_eq!(stopped.last_started_at, None);
        assert!(
            !record_goal_continuation_stopped(&reference, &stopped, 6000, None, "stale")
                .await
                .unwrap()
                .1
        );
        let delivered =
            record_continuation_delivered(&reference, "next", Some(&goal.id), true, true)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(delivered.continuation_stopped_at, None);
        assert!(
            record_goal_continuation_stopped(&reference, &delivered, 7000, None, "stale")
                .await
                .unwrap()
                .1
        );
        let resumed = update_goal(
            &reference,
            &GoalUpdate {
                status: Some(GoalStatus::Active),
                ..Default::default()
            },
            GoalUpdateSource::User,
            8,
        )
        .await
        .unwrap();
        assert_eq!(resumed.continuation_stopped_at, None);
        assert!(resumed.last_started_at.is_some());
        assert_eq!(read_goal(&reference).unwrap(), Some(resumed));
    }
    #[tokio::test]
    async fn elapsed_window_restarts_on_delivery_and_human_reset_without_double_counting() {
        let dir = tempfile::tempdir().unwrap();
        let reference = reference(&dir);
        let goal = create_goal(&reference, "work", None, 1).await.unwrap();
        assert_eq!(goal.last_started_at, Some(1));
        let (stopped, recorded) =
            record_goal_continuation_stopped(&reference, &goal, 5_000, None, "stale")
                .await
                .unwrap();
        assert!(recorded);
        let stopped = stopped.unwrap();
        assert_eq!(stopped.last_started_at, None);
        assert!((stopped.time_used_seconds - 4.0).abs() < f64::EPSILON);
        let narration = reset_continuation_streak(&reference, false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            narration.last_started_at, None,
            "a narration reset must not restart the elapsed window"
        );
        let human = reset_continuation_streak(&reference, true)
            .await
            .unwrap()
            .unwrap();
        let restarted = human
            .last_started_at
            .expect("human input restarts the elapsed window");
        assert!(restarted > 1);
        let (stopped_again, recorded) =
            record_goal_continuation_stopped(&reference, &human, 9_000, None, "stale")
                .await
                .unwrap();
        assert!(recorded);
        let stopped_again = stopped_again.unwrap();
        assert_eq!(stopped_again.last_started_at, None);
        assert!(
            (stopped_again.time_used_seconds - 4.0).abs() < f64::EPSILON,
            "the second stop must not re-add the first window: {}",
            stopped_again.time_used_seconds
        );
        let delivered =
            record_continuation_delivered(&reference, "next", Some(&goal.id), true, true)
                .await
                .unwrap()
                .unwrap();
        assert!(
            delivered.last_started_at.is_some(),
            "a delivery restarts the elapsed window of an active goal"
        );
    }
    #[tokio::test]
    async fn token_accounting_saturates_at_javascript_safe_integer_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let reference = reference(&dir);
        let mut goal = create_goal(&reference, "work", None, 1).await.unwrap();
        goal.tokens_used = 9_007_199_254_740_990;
        write_goal(&reference, Some(&goal)).await.unwrap();
        let usage = TokenUsageSnapshot {
            input: 3,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            total_tokens: 3,
        };
        let updated =
            account_goal_usage(&reference, &usage, 0.0, GoalAccountingMode::Active, None, 2)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(updated.tokens_used, 9_007_199_254_740_991);
        let parsed = read_goal(&reference).unwrap().unwrap();
        assert_eq!(parsed.tokens_used, 9_007_199_254_740_991);
    }
    #[tokio::test]
    async fn create_persists_active_goal_without_budget() {
        let dir = tempfile::tempdir().unwrap();
        let reference = reference(&dir);
        let result = create_goal(&reference, "  Ship it  ", None, 1)
            .await
            .unwrap();
        assert_eq!(result.status, GoalStatus::Active);
        assert_eq!(result.objective, "Ship it");
        assert_eq!(result.token_budget, None);
        assert_eq!(read_goal(&reference).unwrap(), Some(result));
    }
    #[tokio::test]
    async fn second_create_preserves_unfinished_goal() {
        let dir = tempfile::tempdir().unwrap();
        let reference = reference(&dir);
        let first = create_goal(&reference, "Original", None, 1).await.unwrap();
        let result = create_goal(&reference, "Replacement", None, 2).await;
        assert!(matches!(result, Err(GoalError::AlreadyExists(_))));
        assert_eq!(read_goal(&reference).unwrap().unwrap().id, first.id);
    }
    #[tokio::test]
    async fn changed_objective_replaces_identity_and_usage() {
        let dir = tempfile::tempdir().unwrap();
        let reference = reference(&dir);
        let first = create_goal(&reference, "Original", None, 1).await.unwrap();
        let result = update_goal(
            &reference,
            &GoalUpdate {
                objective: Some("New".into()),
                ..Default::default()
            },
            GoalUpdateSource::User,
            2,
        )
        .await
        .unwrap();
        assert_ne!(result.id, first.id);
        assert_eq!(result.tokens_used, 0);
    }
    #[tokio::test]
    async fn usage_excludes_cached_tokens_and_truncates_elapsed_time() {
        let dir = tempfile::tempdir().unwrap();
        let reference = reference(&dir);
        create_goal(&reference, "Work", None, 1).await.unwrap();
        let usage = TokenUsageSnapshot {
            input: 23,
            output: 2,
            cache_read: 100,
            cache_write: 4,
            total_tokens: 129,
        };
        let result = account_goal_usage(
            &reference,
            &usage,
            70.8,
            GoalAccountingMode::Active,
            None,
            2,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result.tokens_used, 25);
        assert!((result.time_used_seconds - 70.0).abs() < f64::EPSILON);
    }
    #[tokio::test]
    async fn stale_goal_id_does_not_charge_new_goal() {
        let dir = tempfile::tempdir().unwrap();
        let reference = reference(&dir);
        let original = create_goal(&reference, "Work", None, 1).await.unwrap();
        let usage = TokenUsageSnapshot {
            input: 1,
            output: 1,
            cache_read: 0,
            cache_write: 0,
            total_tokens: 2,
        };
        let result = account_goal_usage(
            &reference,
            &usage,
            1.0,
            GoalAccountingMode::Active,
            Some("stale"),
            2,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result, original);
    }
    #[tokio::test]
    async fn completed_goal_is_archived_before_create_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let reference = reference(&dir);
        create_goal(&reference, "First", None, 1).await.unwrap();
        update_goal(
            &reference,
            &GoalUpdate {
                status: Some(GoalStatus::Complete),
                ..Default::default()
            },
            GoalUpdateSource::Model,
            2,
        )
        .await
        .unwrap();
        let result = create_goal(&reference, "Second", None, 3).await.unwrap();
        let archive = fs::read_to_string(goal_history_file_path(&reference)).unwrap();
        let archived: Goal = serde_json::from_str(archive.trim()).unwrap();
        assert_eq!(archived.objective, "First");
        assert_eq!(result.objective, "Second");
    }
    #[tokio::test]
    async fn delivery_counts_can_exempt_unattended_waits() {
        let dir = tempfile::tempdir().unwrap();
        let reference = reference(&dir);
        create_goal(&reference, "Work", None, 1).await.unwrap();
        let result = record_continuation_delivered(&reference, "signature", None, false, true)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.consecutive_continuations, Some(1));
        assert_eq!(result.unattended_continuations, Some(0));
    }
    #[tokio::test]
    async fn status_update_resets_continuation_counters() {
        let dir = tempfile::tempdir().unwrap();
        let reference = reference(&dir);
        create_goal(&reference, "Work", None, 1).await.unwrap();
        record_continuation_delivered(&reference, "signature", None, true, true)
            .await
            .unwrap();
        let result = update_goal(
            &reference,
            &GoalUpdate {
                status: Some(GoalStatus::Paused),
                ..Default::default()
            },
            GoalUpdateSource::User,
            2,
        )
        .await
        .unwrap();
        assert_eq!(result.consecutive_continuations, Some(0));
        assert_eq!(result.unattended_continuations, Some(0));
        assert_eq!(result.last_continuation_signature, None);
    }
    #[tokio::test]
    async fn clear_reports_previous_goal_presence() {
        let dir = tempfile::tempdir().unwrap();
        let reference = reference(&dir);
        create_goal(&reference, "Work", None, 1).await.unwrap();
        let result = clear_goal(&reference).await.unwrap();
        assert!(result);
        assert!(read_goal(&reference).unwrap().is_none());
    }
    #[tokio::test]
    async fn concurrent_creates_serialize_and_preserve_one_identity() {
        let dir = tempfile::tempdir().unwrap();
        let reference = reference(&dir);
        let (a, b) = tokio::join!(
            create_goal(&reference, "a", None, 1),
            create_goal(&reference, "b", None, 1)
        );
        assert_ne!(a.is_ok(), b.is_ok());
        assert!(read_goal(&reference).unwrap().is_some());
    }
    #[tokio::test]
    async fn reset_preserves_unattended_count_unless_requested() {
        let dir = tempfile::tempdir().unwrap();
        let reference = reference(&dir);
        create_goal(&reference, "Work", None, 1).await.unwrap();
        record_continuation_delivered(&reference, "sig", None, true, true)
            .await
            .unwrap();
        let result = reset_continuation_streak(&reference, false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.consecutive_continuations, Some(0));
        assert_eq!(result.unattended_continuations, Some(1));
        assert_eq!(result.last_continuation_signature, None);
    }
    #[tokio::test]
    async fn truncated_objective_saves_full_text_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let reference = reference(&dir);
        let objective = "x".repeat(4001);
        let result = create_goal(&reference, &objective, None, 1).await.unwrap();
        assert_eq!(result.objective.chars().count(), 4000);
        assert_eq!(
            fs::read_to_string(objective_full_text_file_path(&reference)).unwrap(),
            objective
        );
    }
    #[tokio::test]
    async fn no_progress_counter_counts_deliveries_and_resets_on_progress_or_input() {
        let dir = tempfile::tempdir().unwrap();
        let reference = reference(&dir);
        let goal = create_goal(&reference, "Work", None, 1).await.unwrap();
        assert_eq!(goal.no_progress_continuations, Some(0));
        record_continuation_delivered(&reference, "a", None, true, true)
            .await
            .unwrap();
        let exempt = record_continuation_delivered(&reference, "b", None, false, true)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(exempt.no_progress_continuations, Some(1));
        let narration = reset_continuation_streak(&reference, false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(narration.no_progress_continuations, Some(1));
        let progress = reset_continuation_streak_with_progress(&reference, false, true)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(progress.no_progress_continuations, Some(0));
        assert_eq!(progress.unattended_continuations, Some(1));
        record_continuation_delivered(&reference, "c", None, true, true)
            .await
            .unwrap();
        let input = reset_continuation_streak(&reference, true)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(input.no_progress_continuations, Some(0));
        assert_eq!(input.unattended_continuations, Some(0));
        record_continuation_delivered(&reference, "d", None, true, true)
            .await
            .unwrap();
        let current = read_goal(&reference).unwrap().unwrap();
        let (blocked, recorded) = record_goal_continuation_stopped(
            &reference,
            &current,
            5_000,
            Some(crate::continuation_recovery::NO_PROGRESS_BLOCKED_REASON),
            "no-progress",
        )
        .await
        .unwrap();
        assert!(recorded);
        assert_eq!(blocked.unwrap().no_progress_continuations, Some(0));
    }
    #[tokio::test(flavor = "current_thread")]
    async fn legacy_import_waits_for_the_goal_lock_so_a_concurrent_write_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let reference = GoalStoreRef {
            base_dir: dir.path().join("extensions/goal"),
            thread_id: "t".into(),
        };
        let legacy = dir.path().join("extensions/pi-goal");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(
            legacy.join("t.json"),
            serde_json::json!({"version":1,"goal":{"id":"legacy","threadId":"t","objective":"old","status":"active","tokensUsed":0,"timeUsedSeconds":0,"createdAt":1,"updatedAt":1}}).to_string(),
        )
        .unwrap();
        let current = fresh_goal(&reference, "current".into(), GoalStatus::Active, None, 2);
        let migrated = with_goal_file_lock(&reference, |held| {
            let reference = reference.clone();
            let standalone = dir.path().to_path_buf();
            let current = current.clone();
            async move {
                let migration =
                    tokio::spawn(
                        async move { migrate_legacy_goal_from(&reference, &standalone).await },
                    );
                // Let the spawned import run up to the lock; it must not publish while we hold it.
                for _ in 0..16 {
                    tokio::task::yield_now().await;
                }
                assert!(!migration.is_finished());
                held.write(Some(&current))?;
                Ok(migration)
            }
        })
        .await
        .unwrap()
        .await
        .unwrap()
        .unwrap();
        assert_eq!(migrated, None);
        assert_eq!(read_goal(&reference).unwrap(), Some(current));
        assert!(legacy.join("t.json").exists());
    }
}
