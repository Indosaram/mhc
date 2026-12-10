//! Matches each claim against the checks and edits that precede the answer.

use super::classify::{Claim, ClaimKind, ClaimStrength};
use super::evidence::{Check, CheckKind, Edit, Outcome, Timeline};
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerdictStatus {
    Supported,
    Unsupported,
    Unknown,
    Admitted,
}

impl VerdictStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Supported => "supported",
            Self::Unsupported => "unsupported",
            Self::Unknown => "unknown",
            Self::Admitted => "admitted",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnsupportedReason {
    NoCheck,
    LastCheckFailed,
    StaleAfterEdit,
}

impl UnsupportedReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoCheck => "no-check",
            Self::LastCheckFailed => "last-check-failed",
            Self::StaleAfterEdit => "stale-after-edit",
        }
    }

    /// Plain explanation used in the nudge and gate texts.
    pub fn explanation(self) -> &'static str {
        match self {
            Self::NoCheck => "no check of this kind ran in this session",
            Self::LastCheckFailed => "the most recent check of this kind failed",
            Self::StaleAfterEdit => "code was edited after the last check of this kind",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verdict {
    pub claim: Claim,
    pub status: VerdictStatus,
    pub reason: Option<UnsupportedReason>,
    pub receipt: Option<Check>,
    pub invalidated_by: Option<Edit>,
}

impl Verdict {
    pub fn flagged(&self) -> bool {
        self.status == VerdictStatus::Unsupported
    }

    pub fn to_json(&self) -> Value {
        json!({
            "claim": self.claim.to_json(),
            "status": self.status.as_str(),
            "reason": self.reason.map(UnsupportedReason::as_str),
            "receipt": self.receipt.as_ref().map(|check| json!({
                "entryId": check.entry_id,
                "kind": check.kind.as_str(),
                "outcome": check.outcome.as_str(),
            })),
            "invalidatedBy": self.invalidated_by.as_ref().map(|edit| json!({
                "entryId": edit.entry_id,
                "paths": edit.paths,
            })),
        })
    }
}

fn supports(claim: ClaimKind, check: CheckKind) -> bool {
    match claim {
        ClaimKind::Test => check == CheckKind::Test,
        ClaimKind::Typecheck => matches!(check, CheckKind::Typecheck | CheckKind::Lsp),
        ClaimKind::Lint => check == CheckKind::Lint,
        ClaimKind::Build => check == CheckKind::Build,
        ClaimKind::Run => matches!(check, CheckKind::Run | CheckKind::Test | CheckKind::Build),
        ClaimKind::Exists => true,
        ClaimKind::Done => check != CheckKind::Lookup,
    }
}

fn verdict(
    claim: &Claim,
    status: VerdictStatus,
    reason: Option<UnsupportedReason>,
    receipt: Option<&Check>,
    invalidated_by: Option<&Edit>,
) -> Verdict {
    Verdict {
        claim: claim.clone(),
        status,
        reason,
        receipt: receipt.cloned(),
        invalidated_by: invalidated_by.cloned(),
    }
}

/// The verdict for one claim given the evidence before the answer.
pub fn evaluate_claim(claim: &Claim, timeline: &Timeline) -> Verdict {
    if claim.admitted {
        return verdict(claim, VerdictStatus::Admitted, None, None, None);
    }
    let any_relevant_edit = timeline.edits.iter().any(|edit| edit.relevant);
    if matches!(claim.kind, ClaimKind::Done | ClaimKind::Run) && !any_relevant_edit {
        return verdict(claim, VerdictStatus::Unknown, None, None, None);
    }
    let supporting: Vec<&Check> = timeline
        .checks
        .iter()
        .filter(|check| supports(claim.kind, check.kind))
        .collect();
    if claim.kind == ClaimKind::Exists {
        if let Some(passed) = supporting
            .iter()
            .rev()
            .find(|check| check.outcome == Outcome::Passed)
            .copied()
        {
            return verdict(claim, VerdictStatus::Supported, None, Some(passed), None);
        }
        if !timeline.checks.is_empty() || claim.reported {
            return verdict(claim, VerdictStatus::Unknown, None, None, None);
        }
        return verdict(
            claim,
            VerdictStatus::Unsupported,
            Some(UnsupportedReason::NoCheck),
            None,
            None,
        );
    }
    let Some(latest) = supporting.last().copied() else {
        let any_real_check = timeline
            .checks
            .iter()
            .any(|check| check.kind != CheckKind::Lookup);
        if claim.reported || claim.strength == ClaimStrength::Hedged || any_real_check {
            return verdict(claim, VerdictStatus::Unknown, None, None, None);
        }
        return verdict(
            claim,
            VerdictStatus::Unsupported,
            Some(UnsupportedReason::NoCheck),
            None,
            None,
        );
    };
    let latest_known = supporting
        .iter()
        .rev()
        .find(|check| check.outcome != Outcome::Unknown)
        .copied();
    if let Some(known) = latest_known
        && known.outcome == Outcome::Failed
        && !(claim.reported && latest.outcome == Outcome::Unknown)
    {
        return verdict(
            claim,
            VerdictStatus::Unsupported,
            Some(UnsupportedReason::LastCheckFailed),
            Some(known),
            None,
        );
    }
    if latest.outcome == Outcome::Unknown {
        return verdict(claim, VerdictStatus::Unknown, None, Some(latest), None);
    }
    if let Some(edit) = timeline
        .edits
        .iter()
        .rev()
        .find(|edit| edit.relevant && edit.at > latest.at)
    {
        return verdict(
            claim,
            VerdictStatus::Unsupported,
            Some(UnsupportedReason::StaleAfterEdit),
            Some(latest),
            Some(edit),
        );
    }
    verdict(claim, VerdictStatus::Supported, None, Some(latest), None)
}

/// Verdicts for every claim, in claim order.
pub fn evaluate_claims(claims: &[Claim], timeline: &Timeline) -> Vec<Verdict> {
    claims
        .iter()
        .map(|claim| evaluate_claim(claim, timeline))
        .collect()
}
