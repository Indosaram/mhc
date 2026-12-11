//! Claim receipts: after a finished answer, record whether each result claim in it is backed by a
//! check that ran earlier in the session branch (`docs/cleanroom/specs/ulw-loop-and-continuation.md`
//! §5). Shadow mode only records; the nudge flag also tells the model and gate reviewers.

mod classify;
mod evidence;
mod extension;
mod matching;

pub use classify::{Claim, ClaimKind, ClaimStrength, classify_claims, mask_foreign_regions};
pub use evidence::{
    Check, CheckKind, Edit, Outcome, Timeline, build_timeline, classify_command, classify_outcome,
    is_relevant_path,
};
pub use extension::{
    DISABLE_FLAG, FLAGGED_KEEP, LEGACY_DISABLE_FLAG, LEGACY_NUDGE_FLAG, NUDGE_FLAG, NUDGE_TYPE,
    ReceiptCheckExtension, VERDICT_TYPE, add_gate_block, gate_block, is_gate_review_task,
    nudge_text, verdict_record,
};
pub use matching::{UnsupportedReason, Verdict, VerdictStatus, evaluate_claim, evaluate_claims};
