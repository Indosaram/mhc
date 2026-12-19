// Port of `prompt-preset/gpt-6.3.ts` (senpi 35b6f67742, senpi#8563). GPT-6.3 Astra preset: the gpt-6.2 core's
// shape with its own rule table (`GPT63_RULES` in gpt_6_3_rules.rs), rendered by the shared rule-table renderer
// once per rule under its section.
//
// What differs from gpt-6.2, rule by rule (each change measured in o200k tokens on every surface):
// - The opening drops the "You are" form: "This is <app>, a coding agent session in the user's workspace".
// - The Code section is dissolved. `follow-code` (Understand first) takes the one `follow-codebase`
//   sentence that still changed behavior, `test-decision` moves to Done means verified with its text
//   unchanged, and the first `follow-codebase` sentence and `small-change` are deleted.
// - `subagents` is removed, so no rule is bound to the `task` tool and the terminal core is the same with
//   or without it.
// - New: `own-judgment` (Intent Gate) and `writing-for-others` (Reporting). `reader-first` loses a clause
//   and a sentence and gets a chat wording of its own (`reader-first-in-chat`).
// - Changed: `read-the-request` (one word), `edit-condition` (restating clause removed), `no-early-stop`
//   (a keep-going check; the duplicate disclosure clause removed), `obstacles` (approach change merged
//   into its second sentence), `refusal-is-final` (closing clause), `user-stops` (one more case and a
//   partial-blocker sentence), `proactive-updates`.
// Every other rule keeps the gpt-6.2 text. Like gpt-6.2, the core owns the goal and todo rules, defines no
// handoff block and no stop-condition template, and spends no bold or capitalized emphasis.
//
// The comparison above is against upstream's gpt-6.2 second edition (senpi#7101); mhc's gpt_6_2.rs is still
// the first edition (senpi#6979).

use crate::gpt_6_3_rules::{GPT63_RULES, GPT63_SECTIONS};
use crate::rule_table::{RuleTable, build_rule_table_prompt};
use maho_core::dynamic_prompt::build::BuildDynamicSystemPromptOptions;

fn gpt63_opening(app_name: &str) -> String {
    format!(
        "This is {app_name}, a coding agent session in the user's workspace. You carry the user's goal to a finished, verified result: they hand you a problem and come back to find it solved."
    )
}

pub fn build_gpt63_prompt(options: BuildDynamicSystemPromptOptions<'_>) -> String {
    let table = RuleTable {
        rules: GPT63_RULES.as_slice(),
        sections: GPT63_SECTIONS,
        list_sections: &["Limits"],
        opening: gpt63_opening,
    };
    build_rule_table_prompt(options, &table)
}
