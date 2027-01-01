//! Port of `goal/goal-wake.ts` and `goal/goal-wake-command.ts`: `/goal-wake lanes` parks the periodic goal monitor while
//! a notifying child lane is live; `default` keeps the configured backstop. The mode belongs to the session: a fork or
//! a new session never inherits it.
use crate::{delivery::GoalDelivery, wait_progress::GoalWaitKind};
use maho_ext_api::{ExtensionApi, NotificationType, SessionEntry};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

pub const GOAL_WAKE_MODE_ENTRY_TYPE: &str = "goal-wake-mode";
pub const GOAL_WAKE_STATUS_KEY: &str = "goal-wake";
pub const GOAL_WAKE_USAGE: &str = "Usage: /goal-wake [lanes|default|status]";
const LANES_ENABLED_NOTICE: &str = "Goal wake mode: lanes (this session). While child lanes are live, periodic Goal monitor turns are paused; lane deliveries still wake the goal. Prompt cache may expire, so the next resume can cost more.";
const DEFAULT_ENABLED_NOTICE: &str = "Goal wake mode: default (this session). Periodic Goal monitor turns follow the configured backstop again.";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GoalWakeMode {
    #[default]
    Default,
    Lanes,
}
impl GoalWakeMode {
    fn name(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Lanes => "lanes",
        }
    }
}
#[derive(Debug, PartialEq, Eq)]
pub enum ParsedGoalWakeCommand {
    Show,
    Set(GoalWakeMode),
    Help,
}
/// Extra words are rejected instead of becoming an objective: this command must never mutate a goal.
pub fn parse_goal_wake_command(args: &str) -> ParsedGoalWakeCommand {
    match args.trim().to_lowercase().as_str() {
        "" | "status" => ParsedGoalWakeCommand::Show,
        "lanes" => ParsedGoalWakeCommand::Set(GoalWakeMode::Lanes),
        "default" => ParsedGoalWakeCommand::Set(GoalWakeMode::Default),
        _ => ParsedGoalWakeCommand::Help,
    }
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GoalWakeModeEntryData {
    version: u8,
    mode: GoalWakeMode,
    /// Entries copied into a fork carry the parent's id, so the fork reads `default`.
    session_id: String,
}
pub fn goal_wake_mode_entry_data(mode: GoalWakeMode, session_id: &str) -> serde_json::Value {
    serde_json::json!({"version":1,"mode":mode,"sessionId":session_id})
}
/// The last mode `session_id` recorded, on whichever branch.
pub fn read_goal_wake_mode(entries: &[SessionEntry], session_id: &str) -> GoalWakeMode {
    entries
        .iter()
        .rev()
        .filter(|entry| {
            entry.kind == "custom" && entry.data["customType"] == GOAL_WAKE_MODE_ENTRY_TYPE
        })
        .filter_map(|entry| {
            serde_json::from_value::<GoalWakeModeEntryData>(entry.data["data"].clone()).ok()
        })
        .find(|data| data.version == 1 && data.session_id == session_id)
        .map_or(GoalWakeMode::Default, |data| data.mode)
}
/// PERF-DIVERGENCE(goal/goal-wake.ts): upstream reads `getEntries()` into a full slice; on large
/// sessions that materializes every spilled transcript blob at startup just to find the latest
/// `goal-wake-mode` custom entry. Using `find_latest_custom_data` scans newest-first without
/// materializing unrelated entries and returns the exact same mode.
pub fn read_goal_wake_mode_from_session(
    session_manager: &dyn maho_ext_api::SessionManager,
    session_id: &str,
) -> GoalWakeMode {
    let mut pick = |data: &serde_json::Value| {
        let parsed = serde_json::from_value::<GoalWakeModeEntryData>(data.clone()).ok()?;
        (parsed.version == 1 && parsed.session_id == session_id)
            .then(|| serde_json::to_value(parsed.mode).ok())
            .flatten()
    };
    session_manager
        .find_latest_custom_data(GOAL_WAKE_MODE_ENTRY_TYPE, &mut pick)
        .and_then(|value| serde_json::from_value::<GoalWakeMode>(value).ok())
        .unwrap_or(GoalWakeMode::Default)
}
pub struct GoalWakeState {
    pub mode: GoalWakeMode,
    pub goal_active: bool,
    pub child_count: f64,
    pub wake_source_count: f64,
    pub question_pending: bool,
    pub scheduled: Option<GoalWaitKind>,
    /// Lanes mode holds the periodic turns back right now.
    pub effective: bool,
}
fn lane_count_label(count: f64) -> String {
    if count == 1.0 {
        "1 child lane".into()
    } else {
        format!("{count} child lanes")
    }
}
/// Names the cache cost without claiming the producer's counts are a health check.
pub fn format_goal_wake_status(state: &GoalWakeState) -> String {
    let lanes = lane_count_label(state.child_count);
    let effective = if !state.goal_active {
        "Effective: no active goal; the mode applies to this session's next goal.".into()
    } else if state.effective {
        format!("Effective: periodic Goal monitor turns paused while {lanes} live.")
    } else if state.mode == GoalWakeMode::Lanes && state.question_pending {
        "Effective: default scheduling while a question is pending; its deadline is kept.".into()
    } else if state.mode == GoalWakeMode::Lanes {
        "Effective: default scheduling; no live child lanes.".into()
    } else {
        "Effective: default scheduling.".to_owned()
    };
    let live = if state.wake_source_count == 0.0 {
        "Live: no wake sources.".into()
    } else {
        format!(
            "Live: {lanes}, {} wake source{}.",
            state.wake_source_count,
            if state.wake_source_count == 1.0 {
                ""
            } else {
                "s"
            }
        )
    };
    let timer = match state.scheduled {
        Some(GoalWaitKind::Monitor) if state.effective => "parked by /goal-wake lanes",
        Some(GoalWaitKind::Monitor) => "armed (monitor)",
        Some(GoalWaitKind::UserGrace) => "armed (userGrace)",
        Some(GoalWaitKind::ProviderRetry) => "armed (providerRetry)",
        None => "not armed",
    };
    let mut lines = vec![
        format!("Goal wake mode: {}", state.mode.name()),
        effective,
        live,
        format!("Monitor timer: {timer}."),
    ];
    if state.effective {
        lines.push("Deliveries, questions, provider recovery, pause and Stop are unchanged; prompt cache may expire.".into());
    }
    lines.join("\n")
}
pub fn goal_wake_status_text(state: &GoalWakeState) -> Option<String> {
    if state.mode == GoalWakeMode::Default {
        return None;
    }
    Some(if !state.goal_active {
        "Goal wake: lanes".into()
    } else if state.child_count == 0.0 {
        "Goal wake: lanes (no lanes)".into()
    } else if state.question_pending {
        "Goal wake: lanes (question)".into()
    } else {
        format!("Goal wake: lanes ({} waiting)", state.child_count)
    })
}
pub fn register_goal_wake_command(api: &mut ExtensionApi, delivery: Arc<GoalDelivery>) {
    api.register_command(
        "goal-wake",
        Some("Pause periodic Goal monitor turns while task lanes run (session-scoped)".into()),
        None,
        Arc::new(move |args, ctx| {
            let delivery = delivery.clone();
            Box::pin(async move {
                let mode = match parse_goal_wake_command(args) {
                    ParsedGoalWakeCommand::Help => {
                        ctx.ui.notify(GOAL_WAKE_USAGE, NotificationType::Warning);
                        return Ok(());
                    }
                    ParsedGoalWakeCommand::Show => {
                        let status = format_goal_wake_status(&delivery.goal_wake_state()?);
                        ctx.ui.notify(&status, NotificationType::Info);
                        return Ok(());
                    }
                    ParsedGoalWakeCommand::Set(mode) => mode,
                };
                let state = delivery.goal_wake_state()?;
                if state.mode == mode {
                    ctx.ui.notify(
                        &format!(
                            "Goal wake mode is already {}.\n{}",
                            mode.name(),
                            format_goal_wake_status(&state)
                        ),
                        NotificationType::Info,
                    );
                    return Ok(());
                }
                delivery.set_goal_wake_mode(ctx, mode).await?;
                ctx.ui.notify(
                    if mode == GoalWakeMode::Lanes {
                        LANES_ENABLED_NOTICE
                    } else {
                        DEFAULT_ENABLED_NOTICE
                    },
                    NotificationType::Info,
                );
                Ok(())
            })
        }),
    );
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_only_its_own_words() {
        assert_eq!(parse_goal_wake_command(" "), ParsedGoalWakeCommand::Show);
        assert_eq!(
            parse_goal_wake_command("LANES"),
            ParsedGoalWakeCommand::Set(GoalWakeMode::Lanes)
        );
        assert_eq!(
            parse_goal_wake_command("lanes please"),
            ParsedGoalWakeCommand::Help
        );
    }
    #[test]
    fn a_fork_does_not_inherit_the_mode() {
        let entry = SessionEntry {
            id: "e".into(),
            parent_id: None,
            timestamp: String::new(),
            kind: "custom".into(),
            data: serde_json::json!({"customType":GOAL_WAKE_MODE_ENTRY_TYPE,"data":goal_wake_mode_entry_data(GoalWakeMode::Lanes, "parent")}),
        };
        let entries = [entry];
        assert_eq!(read_goal_wake_mode(&entries, "parent"), GoalWakeMode::Lanes);
        assert_eq!(read_goal_wake_mode(&entries, "fork"), GoalWakeMode::Default);
    }

    #[test]
    fn read_goal_wake_mode_from_session_matches_slice_scan() {
        struct FakeSessionManager {
            id: String,
            entries: Vec<SessionEntry>,
            get_entries_calls: std::sync::atomic::AtomicUsize,
        }
        impl maho_ext_api::ToolSessionManager for FakeSessionManager {
            fn session_id(&self) -> &str {
                &self.id
            }
            fn session_file(&self) -> Option<&std::path::Path> {
                None
            }
        }
        impl maho_ext_api::SessionManager for FakeSessionManager {
            fn get_entries(&self) -> Vec<SessionEntry> {
                self.get_entries_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.entries.clone()
            }
            fn get_branch(&self) -> Vec<SessionEntry> {
                Vec::new()
            }
            fn get_leaf_id(&self) -> Option<String> {
                None
            }
            fn get_session_name(&self) -> Option<String> {
                None
            }
            fn find_latest_custom_data(
                &self,
                custom_type: &str,
                pick: &mut maho_ext_api::CustomDataPick<'_>,
            ) -> Option<serde_json::Value> {
                self.entries.iter().rev().find_map(|entry| {
                    (entry.kind == "custom" && entry.data["customType"] == custom_type)
                        .then(|| entry.data.get("data").and_then(&mut *pick))
                        .flatten()
                })
            }
        }
        let entries = vec![
            SessionEntry {
                id: "m1".into(),
                parent_id: None,
                timestamp: String::new(),
                kind: "message".into(),
                data: serde_json::json!({"type":"message","message":{"role":"user","content":"hi"}}),
            },
            SessionEntry {
                id: "c1".into(),
                parent_id: Some("m1".into()),
                timestamp: String::new(),
                kind: "custom".into(),
                data: serde_json::json!({"customType":GOAL_WAKE_MODE_ENTRY_TYPE,"data":goal_wake_mode_entry_data(GoalWakeMode::Lanes, "s1")}),
            },
            SessionEntry {
                id: "c2".into(),
                parent_id: Some("c1".into()),
                timestamp: String::new(),
                kind: "custom".into(),
                data: serde_json::json!({"customType":GOAL_WAKE_MODE_ENTRY_TYPE,"data":goal_wake_mode_entry_data(GoalWakeMode::Default, "other")}),
            },
        ];
        let sm = FakeSessionManager {
            id: "s1".into(),
            entries: entries.clone(),
            get_entries_calls: std::sync::atomic::AtomicUsize::new(0),
        };
        assert_eq!(
            read_goal_wake_mode_from_session(&sm, "s1"),
            read_goal_wake_mode(&entries, "s1")
        );
        assert_eq!(
            read_goal_wake_mode_from_session(&sm, "fork"),
            read_goal_wake_mode(&entries, "fork")
        );
        assert_eq!(
            sm.get_entries_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }
}
