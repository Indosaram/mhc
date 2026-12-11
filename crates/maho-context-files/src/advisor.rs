//! The session-start init-deep advisor (spec profile-config-onboarding.md §6.2): when a repository
//! lacks AGENTS.md coverage or its context files drifted from the code, offer to run the shipped
//! `init-deep` skill once per HEAD, with skip, cooldown and decline choices.

use crate::advisor_state::AdvisorState;
use crate::coverage::{Coverage, coverage};
use crate::repo::{
    Drift, drift, head, is_commit, repository_key, root_agents_tracked, work_tree_root,
};
use crate::snapshot::{Snapshot, read_snapshot};
use maho_ext_api::UiFuture;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

/// Hidden message that starts the skill (interface fact).
pub const RUN_TYPE: &str = "omo-init-deep-advisor:run";
/// Session entry recording an accepted proposal (interface fact).
pub const PROPOSED_TYPE: &str = "omo-init-deep-advisor:proposed";
/// Command-line switch that turns the advisor off (interface fact).
pub const DISABLE_FLAG: &str = "omo-senpi-init-deep-advisor-disabled";
/// Session-log event name.
pub const LOG_EVENT: &str = "init_deep_advisor";

pub const SELECT_TIMEOUT_MS: u64 = 45_000;
pub const COOLDOWN_MS: i64 = 5 * 86_400_000;
const MIN_COMMITS: u64 = 25;
const MIN_TOUCHED_RATIO: f64 = 0.2;
const MIN_CHURN_RATIO: f64 = 0.3;
const MAX_AGE_DAYS: f64 = 120.0;

/// Why a proposal is made (names are interface facts).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    CoverageGap,
    SnapshotInvalid,
    CommitAndTouch,
    LocChurn,
    SnapshotAge,
}

impl Trigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Trigger::CoverageGap => "coverage-gap",
            Trigger::SnapshotInvalid => "snapshot-invalid",
            Trigger::CommitAndTouch => "commit-and-touch",
            Trigger::LocChurn => "loc-churn",
            Trigger::SnapshotAge => "snapshot-age",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum DriftReport {
    None,
    Stale,
    Measured(Drift),
}

/// An eligible repository: the trigger and the measurements behind it.
#[derive(Clone, Debug, PartialEq)]
pub struct Proposal {
    pub trigger: Trigger,
    pub coverage: Option<Coverage>,
    pub drift: DriftReport,
}

/// Steps 2 to 4 of the eligibility rules for the repository at `root`.
pub fn evaluate(root: &Path, now_ms: i64) -> Option<Proposal> {
    match read_snapshot(root) {
        Snapshot::Missing => {
            let coverage = coverage(root);
            coverage.has_gap().then_some(Proposal {
                trigger: Trigger::CoverageGap,
                coverage: Some(coverage),
                drift: DriftReport::None,
            })
        }
        Snapshot::Valid(snapshot) if is_commit(root, &snapshot.commit_sha) => {
            let measured = drift(root, &snapshot, now_ms)?;
            let trigger = if measured.commits_since >= MIN_COMMITS
                && measured.touched_ratio >= MIN_TOUCHED_RATIO
            {
                Trigger::CommitAndTouch
            } else if measured.churn_loc_ratio >= MIN_CHURN_RATIO {
                Trigger::LocChurn
            } else if measured.days_since >= MAX_AGE_DAYS {
                Trigger::SnapshotAge
            } else {
                return None;
            };
            Some(Proposal {
                trigger,
                coverage: None,
                drift: DriftReport::Measured(measured),
            })
        }
        Snapshot::Valid(_) | Snapshot::Invalid => Some(Proposal {
            trigger: Trigger::SnapshotInvalid,
            coverage: None,
            drift: DriftReport::Stale,
        }),
    }
}

/// A proposal ready to be shown, already recorded for its HEAD.
#[derive(Clone, Debug, PartialEq)]
pub struct Prepared {
    pub root: PathBuf,
    pub key: String,
    pub head: String,
    pub proposal: Proposal,
    pub suggested_mode: &'static str,
}

/// Finds the repository of `cwd`, applies the eligibility rules and, when eligible, records the
/// proposal for the current HEAD before any UI is shown.
///
/// # Errors
/// The proposal record could not be written.
pub fn prepare(cwd: &Path, state: &AdvisorState, now_ms: i64) -> Result<Option<Prepared>, String> {
    let Some(root) = work_tree_root(cwd) else {
        return Ok(None);
    };
    let (Some(key), Some(head)) = (repository_key(&root), head(&root)) else {
        return Ok(None);
    };
    if state.blocks(&key, &head, now_ms) {
        return Ok(None);
    }
    let Some(proposal) = evaluate(&root, now_ms) else {
        return Ok(None);
    };
    state
        .record_proposal(&key, &head, now_ms)
        .map_err(|error| format!("cannot record the proposal: {error}"))?;
    let suggested_mode = if root_agents_tracked(&root) {
        "committed"
    } else {
        "local"
    };
    Ok(Some(Prepared {
        root,
        key,
        head,
        proposal,
        suggested_mode,
    }))
}

/// The session-start conditions besides the repository itself.
#[derive(Clone, Copy, Debug, Default)]
pub struct Gates {
    pub has_ui: bool,
    pub startup: bool,
    pub advise: bool,
    pub disabled_by_flag: bool,
    pub onboarded_earlier: bool,
    pub skill_shipped: bool,
}

pub fn gates_open(gates: &Gates) -> bool {
    gates.has_ui
        && gates.startup
        && gates.advise
        && !gates.disabled_by_flag
        && gates.onboarded_earlier
        && gates.skill_shipped
}

/// The onboarding claim marker and completion record (names from the onboarding state).
pub const ONBOARDING_MARKERS: [&str; 2] = ["onboarding-completed", "onboarding-completion"];

/// Whether onboarding happened in an earlier process: a marker exists and was last modified
/// before `started`.
pub fn onboarded_before(agent_dir: &Path, started: SystemTime) -> bool {
    let dir = agent_dir.join("omo-senpi").join("omo-native");
    ONBOARDING_MARKERS.iter().any(|name| {
        std::fs::metadata(dir.join(name))
            .and_then(|meta| meta.modified())
            .is_ok_and(|modified| modified < started)
    })
}

/// What the advisor needs from the session.
pub trait AdvisorHost: Send + Sync {
    fn editor_text(&self) -> String;
    fn select<'a>(
        &'a self,
        title: &'a str,
        options: &'a [String],
        timeout_ms: u64,
    ) -> UiFuture<'a, Option<String>>;
    /// Sends the hidden run message (triggers a turn, follow-up delivery).
    fn send_run(&self, text: String, details: Value) -> Result<(), String>;
    fn append_proposed(&self, data: Value) -> Result<(), String>;
}

pub const SELECT_TITLE: &str = "init-deep: refresh this repository's AGENTS.md files?";

/// The four choices, in the order the spec fixes: run now, skip, never here, never anywhere.
pub fn choices() -> [String; 4] {
    [
        "Run init-deep now".to_owned(),
        "Not now (ask again in a few days)".to_owned(),
        "Never for this project".to_owned(),
        "Never for any project".to_owned(),
    ]
}

fn run_text(skill: &Path, prepared: &Prepared) -> String {
    format!(
        "The user asked to refresh the AGENTS.md context files of {root} now. Use the read tool on \
         {skill} and follow that skill from the start (suggested mode: {mode}).",
        root = prepared.root.display(),
        skill = skill.display(),
        mode = prepared.suggested_mode,
    )
}

/// The `omo-init-deep-advisor:proposed` entry.
pub fn proposed_entry(prepared: &Prepared) -> Value {
    let proposal = &prepared.proposal;
    let coverage = proposal.coverage.as_ref().map(|coverage| {
        json!({
            "missingRatio": coverage.missing_ratio,
            "candidateDirs": coverage.candidate_dirs,
            "coveredDirs": coverage.covered_dirs,
        })
    });
    let drift = match &proposal.drift {
        DriftReport::None => Value::Null,
        DriftReport::Stale => json!({ "stale": true }),
        DriftReport::Measured(drift) => json!({
            "commitsSince": drift.commits_since,
            "touchedRatio": drift.touched_ratio,
            "churnLocRatio": drift.churn_loc_ratio,
            "daysSince": drift.days_since,
        }),
    };
    json!({
        "repo": prepared.key,
        "trigger": proposal.trigger.as_str(),
        "coverage": coverage,
        "drift": drift,
        "suggestedMode": prepared.suggested_mode,
    })
}

fn has_draft(host: &dyn AdvisorHost) -> bool {
    !host.editor_text().trim().is_empty()
}

/// The proposal flow. `clock` gives the current time in ms.
///
/// # Errors
/// A state file or the run message could not be written.
pub async fn run(
    host: Arc<dyn AdvisorHost>,
    cwd: PathBuf,
    state: AdvisorState,
    skill: PathBuf,
    clock: fn() -> i64,
) -> Result<(), String> {
    if has_draft(host.as_ref()) {
        return Ok(());
    }
    let blocking_state = state.clone();
    let prepared = tokio::task::spawn_blocking(move || prepare(&cwd, &blocking_state, clock()))
        .await
        .map_err(|error| error.to_string())??;
    let Some(prepared) = prepared else {
        return Ok(());
    };
    tokio::task::yield_now().await;
    if has_draft(host.as_ref()) {
        return Ok(());
    }
    let options = choices();
    let answer = host.select(SELECT_TITLE, &options, SELECT_TIMEOUT_MS).await;
    let now = clock();
    let index = answer.and_then(|answer| options.iter().position(|option| *option == answer));
    let written = match index {
        Some(0) => {
            host.send_run(
                run_text(&skill, &prepared),
                json!({
                    "trigger": prepared.proposal.trigger.as_str(),
                    "skillPath": skill.to_string_lossy(),
                }),
            )?;
            return host.append_proposed(proposed_entry(&prepared));
        }
        Some(2) => state.decline_project(&prepared.key, now),
        Some(3) => state.decline_globally(now),
        _ => state.set_cooldown(&prepared.key, now + COOLDOWN_MS),
    };
    written.map_err(|error| error.to_string())
}

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}
