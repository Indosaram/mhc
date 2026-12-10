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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Criterion, Story};

    fn plan_with_criterion(status: &str, evidence: &str) -> Plan {
        let criterion = Criterion {
            id: "C001".to_owned(),
            status: status.to_owned(),
            captured_evidence: Some(evidence.to_owned()),
            ..Criterion::default()
        };
        let story = Story {
            id: "G001".to_owned(),
            success_criteria: vec![criterion],
            ..Story::default()
        };
        Plan {
            goals: vec![story],
            ..Plan::default()
        }
    }

    #[test]
    fn the_last_tree_token_is_the_recorded_tree() {
        // Given evidence naming two trees, one naming none and one with a token that is too short.
        // When the recorded tree is read.
        // Then the later token wins, lowercased, and unusable evidence has none.
        assert_eq!(
            recorded_tree("ok @tree:ABC1234 and later @tree:Def5678").as_deref(),
            Some("def5678")
        );
        assert_eq!(recorded_tree("no token here"), None);
        assert_eq!(recorded_tree("@tree:abc"), None);
    }

    #[test]
    fn a_passing_criterion_at_another_tree_warns_and_a_matching_prefix_does_not() {
        // Given the empty tree as HEAD.
        let head = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
        // When one criterion passed at another tree and one at the HEAD tree.
        let stale = warnings(
            &plan_with_criterion("pass", "ok @tree:deadbeef"),
            Some(head),
        );
        let fresh = warnings(&plan_with_criterion("pass", "ok @tree:4b825dc"), Some(head));
        // Then only the first warns, naming the story and criterion.
        assert_eq!(stale.len(), 1);
        assert!(stale[0].starts_with(MISMATCH_PREFIX));
        assert!(stale[0].contains("G001/C001"));
        assert!(fresh.is_empty());
    }

    #[test]
    fn criteria_that_do_not_pass_and_an_unknown_head_never_warn() {
        // Given evidence with an old tree.
        let failing = plan_with_criterion("fail", "ok @tree:deadbeef");
        let passing = plan_with_criterion("pass", "ok @tree:deadbeef");
        // When the criterion failed, or HEAD cannot be read.
        // Then there is nothing to warn about.
        assert!(warnings(&failing, Some("4b825dc")).is_empty());
        assert!(warnings(&passing, None).is_empty());
    }
}
