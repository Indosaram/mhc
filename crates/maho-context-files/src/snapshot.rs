//! The snapshot the shipped init-deep skill leaves behind (spec profile-config-onboarding.md
//! §6.2): `<root>/.mhc/init-deep.json`, or the legacy `<root>/.omo/init-deep.json` only when the
//! first is absent.

use serde_json::Value;
use std::path::Path;

/// The fields the advisor reads.
#[derive(Clone, Debug, PartialEq)]
pub struct SnapshotData {
    pub commit_sha: String,
    pub file_count: f64,
    pub loc: f64,
    pub timestamp: f64,
    pub mode: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Snapshot {
    Missing,
    Invalid,
    Valid(SnapshotData),
}

fn parse(text: &str) -> Option<SnapshotData> {
    let value: Value = serde_json::from_str(text).ok()?;
    let number = |key: &str| {
        value
            .get(key)?
            .as_f64()
            .filter(|number| number.is_finite() && *number >= 0.0)
    };
    let mode = value.get("mode")?.as_str()?;
    if !matches!(mode, "local" | "committed") {
        return None;
    }
    Some(SnapshotData {
        commit_sha: value.get("commitSha")?.as_str()?.to_owned(),
        file_count: number("fileCount")?,
        loc: number("loc")?,
        timestamp: number("timestamp")?,
        mode: mode.to_owned(),
    })
}

/// Reads the snapshot of `root`.
pub fn read_snapshot(root: &Path) -> Snapshot {
    let current = root.join(".mhc").join("init-deep.json");
    let path = if current.exists() {
        current
    } else {
        let legacy = root.join(".omo").join("init-deep.json");
        if !legacy.exists() {
            return Snapshot::Missing;
        }
        legacy
    };
    match std::fs::read_to_string(path)
        .ok()
        .as_deref()
        .and_then(parse)
    {
        Some(data) => Snapshot::Valid(data),
        None => Snapshot::Invalid,
    }
}
