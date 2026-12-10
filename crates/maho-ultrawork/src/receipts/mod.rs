//! Claim receipts: after a finished answer, record whether each result claim in it is backed by a
//! check that ran earlier in the session branch (`docs/cleanroom/specs/ulw-loop-and-continuation.md`
//! §5). Shadow mode only records; the nudge flag also tells the model and gate reviewers.

mod classify;
mod evidence;
mod extension;
mod matching;

pub use classify::{classify_claims, mask_foreign_regions, Claim, ClaimKind, ClaimStrength};
pub use evidence::{
    build_timeline, classify_command, classify_outcome, is_relevant_path, Check, CheckKind, Edit,
    Outcome, Timeline,
};
pub use extension::{
    add_gate_block, gate_block, is_gate_review_task, nudge_text, verdict_record,
    ReceiptCheckExtension, DISABLE_FLAG, FLAGGED_KEEP, LEGACY_DISABLE_FLAG, LEGACY_NUDGE_FLAG,
    NUDGE_FLAG, NUDGE_TYPE, VERDICT_TYPE,
};
pub use matching::{evaluate_claim, evaluate_claims, UnsupportedReason, Verdict, VerdictStatus};
