//! Injected texts: contract wrapper, reminder, mass block and the todo advisory.

use crate::variant::Variant;
use maho_ext_api::{CustomMessage, ToolContent};
use serde_json::json;

/// Full core contract, canonical copy under `contract/`.
pub const CORE_CONTRACT: &str = include_str!("../contract/core.md");

pub const DIRECTIVE_OPEN_TAG: &str = "<omo-ultrawork-directive>";
pub const DIRECTIVE_CLOSE_TAG: &str = "</omo-ultrawork-directive>";
pub const DIRECTIVE_MESSAGE_TYPE: &str = "omo-ultrawork:directive";
pub const REMINDER_MESSAGE_TYPE: &str = "omo-ultrawork:reminder";

const REMINDER: &str = "<omo-ultrawork-reminder>\n\
Ultrawork is still active in this conversation. No new contract text follows this notice, \
because the copy delivered earlier in the conversation still applies in full.\n\
</omo-ultrawork-reminder>";

const MASS_BLOCK: &str = "<omo-ultrawork-mass>\n\
Mass mode is on for this task; this block is complete and needs no file reads. Size the run to \
the request: open only the lanes it really has, and add one later when a result shows more work.\n\
\n\
Lanes: split the work into lanes that each own a disjoint write scope, and start them together. \
If two lanes could touch the same file, merge or sequence them. A lane runs only the quick \
checks its own change needs, and returns a compact claim summary of at most 3,500 characters \
with a file, a line and any check result behind every claim.\n\
\n\
Integration: reconcile the results yourself and settle anything that crosses lane boundaries. \
Read the evidence a lane reported; do not repeat its checks on files that have not changed.\n\
\n\
Falsification, on request only: when the user asked for an audit, a thorough review or an \
adversarial check, start separate lanes that try to disprove the claims, and repair what they \
break. Otherwise start no lane whose only job is to verify another lane.\n\
\n\
Final check: once every edit is merged, run the end-to-end check one time on the combined \
result. If it fails, collect all the failures, fix them together with the smallest edits, then \
rerun what failed and what those fixes touched. Report which checks ran and which could not.\n\
</omo-ultrawork-mass>";

const TODO_ADVISORY: &str = "<omo-ultrawork-reminder>\n\
A task list with several items was just created. Before starting the first item, weigh how \
much work the whole list represents: count the items and estimate the effort each one needs. \
Then choose explicitly between handing items to parallel child agents and doing them yourself. \
Base the choice on two things: whether the items can proceed independently of each other, \
and whether parallel work still saves time once the cost of setting it up is counted. Tell \
the user which way you went and why. For the rest of the run, keep the checklist matching \
what is actually done.\n\
</omo-ultrawork-reminder>";

pub fn mass_block() -> &'static str {
    MASS_BLOCK
}

pub fn todo_advisory() -> &'static str {
    TODO_ADVISORY
}

fn wrapped_contract(variant: Variant) -> String {
    let contract = variant.contract();
    format!("{DIRECTIVE_OPEN_TAG}\n{contract}\n{DIRECTIVE_CLOSE_TAG}")
}

/// Hidden custom message that carries the full contract (plus the mass block when asked).
pub(crate) fn directive_message(variant: Variant, revision: u64, mass: bool) -> CustomMessage {
    let mut content = vec![ToolContent::text(wrapped_contract(variant))];
    if mass {
        content.push(ToolContent::text(MASS_BLOCK));
    }
    CustomMessage {
        custom_type: DIRECTIVE_MESSAGE_TYPE.into(),
        content,
        display: false,
        details: Some(json!({"revision": format!("{revision:016x}"), "mass": mass})),
    }
}

/// Hidden custom message that replaces the contract on a re-mention.
pub fn reminder_message(mass: bool) -> CustomMessage {
    let mut content = vec![ToolContent::text(REMINDER)];
    if mass {
        content.push(ToolContent::text(MASS_BLOCK));
    }
    CustomMessage {
        custom_type: REMINDER_MESSAGE_TYPE.into(),
        content,
        display: false,
        details: Some(json!({"mass": mass})),
    }
}

/// The same texts as plain prompt text, for inputs that cannot carry a custom message.
pub(crate) fn inline_block(variant: Variant, full: bool, mass: bool) -> String {
    let mut out = if full {
        wrapped_contract(variant)
    } else {
        REMINDER.to_owned()
    };
    if mass {
        out.push_str("\n\n");
        out.push_str(MASS_BLOCK);
    }
    out
}
