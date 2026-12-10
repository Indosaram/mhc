//! On-disk decisions of the init-deep advisor (spec profile-config-onboarding.md §6.2, file names
//! and JSON keys are interface facts), under
//! `<agent dir>/omo-senpi/omo-native/init-deep-advisor-state/`.

use serde_json::{Value, json};
use std::io;
use std::path::{Path, PathBuf};

const GLOBAL_DECLINE: &str = "init-deep-advisor-declined-global";
const PROJECT_DECLINES: &str = "init-deep-advisor-declined-projects";
const COOLDOWNS: &str = "init-deep-advisor-cooldowns";
const PROPOSALS: &str = "init-deep-advisor-proposals";

/// The advisor's state directory.
#[derive(Clone, Debug)]
pub struct AdvisorState {
    dir: PathBuf,
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

/// Writes one JSON object through a temporary file and a rename.
fn write_json(path: &Path, value: &Value) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("state path has no parent"))?;
    std::fs::create_dir_all(dir)?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temp = dir.join(format!(".{name}.tmp-{}", std::process::id()));
    std::fs::write(&temp, value.to_string())?;
    std::fs::rename(&temp, path)
}

impl AdvisorState {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// The state directory of `agent_dir`.
    pub fn in_agent_dir(agent_dir: &Path) -> Self {
        Self::new(
            agent_dir
                .join("omo-senpi")
                .join("omo-native")
                .join("init-deep-advisor-state"),
        )
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn global_decline_path(&self) -> PathBuf {
        self.dir.join(GLOBAL_DECLINE)
    }

    pub fn project_decline_path(&self, key: &str) -> PathBuf {
        self.dir.join(PROJECT_DECLINES).join(key)
    }

    pub fn cooldown_path(&self, key: &str) -> PathBuf {
        self.dir.join(COOLDOWNS).join(key)
    }

    pub fn proposal_path(&self, key: &str) -> PathBuf {
        self.dir.join(PROPOSALS).join(key)
    }

    pub fn declined_globally(&self) -> bool {
        self.global_decline_path().exists()
    }

    pub fn declined_project(&self, key: &str) -> bool {
        self.project_decline_path(key).exists()
    }

    /// The cooldown end in ms; `None` for a missing or unusable value.
    pub fn cooldown_until(&self, key: &str) -> Option<f64> {
        read_json(&self.cooldown_path(key))?
            .get("until")?
            .as_f64()
            .filter(|until| until.is_finite() && *until >= 0.0)
    }

    pub fn last_proposed_head(&self, key: &str) -> Option<String> {
        read_json(&self.proposal_path(key))?
            .get("lastProposedHead")?
            .as_str()
            .map(str::to_owned)
    }

    pub fn record_proposal(&self, key: &str, head: &str, now_ms: i64) -> io::Result<()> {
        write_json(
            &self.proposal_path(key),
            &json!({ "lastProposedHead": head, "lastProposedAt": now_ms }),
        )
    }

    pub fn set_cooldown(&self, key: &str, until_ms: i64) -> io::Result<()> {
        write_json(&self.cooldown_path(key), &json!({ "until": until_ms }))
    }

    pub fn decline_project(&self, key: &str, now_ms: i64) -> io::Result<()> {
        write_json(
            &self.project_decline_path(key),
            &json!({ "declinedAt": now_ms }),
        )
    }

    pub fn decline_globally(&self, now_ms: i64) -> io::Result<()> {
        write_json(
            &self.global_decline_path(),
            &json!({ "declinedAt": now_ms }),
        )
    }

    /// Step 1 of the eligibility rules: a decline, a running cooldown or an already proposed HEAD.
    pub fn blocks(&self, key: &str, head: &str, now_ms: i64) -> bool {
        self.declined_globally()
            || self.declined_project(key)
            || self
                .cooldown_until(key)
                .is_some_and(|until| (now_ms as f64) < until)
            || self.last_proposed_head(key).as_deref() == Some(head)
    }
}
