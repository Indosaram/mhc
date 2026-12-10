//! Evidence tree binding: `status` warns when a passing criterion's evidence names a git tree
//! (`@tree:<hex>`) that is no longer the tree at `HEAD`.

use crate::model::Plan;
use regex::Regex;
use std::path::Path;
use std::process::Command;
use std::sync::LazyLock;

/// Stable prefix of the warning text.
pub const MISMATCH_PREFIX: &str = "evidence_tree_mismatch:";

static TREE_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"@tree:([0-9a-fA-F]{4,64})").expect("tree token pattern"));

/// The full tree id of `HEAD`; `None` outside a git repository or without a commit.
pub fn head_tree(repo_root: &Path) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["rev-parse", "HEAD^{tree}"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let tree = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    (!tree.is_empty()).then_some(tree)
}

/// The last `@tree:` token of an evidence text, lowercased.
pub fn recorded_tree(evidence: &str) -> Option<String> {
    TREE_TOKEN
        .captures_iter(evidence)
        .last()
        .map(|captures| captures[1].to_ascii_lowercase())
}

/// One warning per passing criterion whose recorded tree is not (a prefix of) `current`.
pub fn warnings(plan: &Plan, current: Option<&str>) -> Vec<String> {
    let Some(current) = current.map(str::to_ascii_lowercase) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for story in &plan.goals {
        for criterion in &story.success_criteria {
            if !criterion.is_pass() {
                continue;
            }
            let Some(recorded) = criterion
                .captured_evidence
                .as_deref()
                .and_then(recorded_tree)
            else {
                continue;
            };
            if !current.starts_with(&recorded) && !recorded.starts_with(&current) {
                out.push(format!(
                    "{MISMATCH_PREFIX} {}/{} passed at tree {recorded} but HEAD is now tree {}; re-run the check and record the evidence again.",
                    story.id,
                    criterion.id,
                    current.chars().take(12).collect::<String>()
                ));
            }
        }
    }
    out
}
