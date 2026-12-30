// Port of `prompt-preset/deepseek-v4-1-flash.ts` (senpi 8e3496ba31, senpi#7100): one standalone core.
//
// V4.1 Flash reacts to conflicting instructions the way the GPT family does, so this core is a
// sibling of the gpt-6.2 one (senpi#7101): the same rules, as this preset's own copy. A cold audit
// of a draft that reworded eleven of them found no reason specific to DeepSeek for any of the
// eleven, so none was kept. It shares no text with the older DeepSeek presets.
//
// Shape:
// - Every sentence is rule data in deepseek_v4_1_flash_rules.rs: an id, the section that owns it,
//   the tools and surfaces it needs. The core renders each rule once, in table order, and drops a
//   section whose rules are all unmounted.
// - The model says how it read the request after it has looked at what the request points to, and
//   names the purpose. That reading is the goal: there is no stop-condition template and no handoff
//   block, so the preset is listed where the todo tool decides whether to cue one.
// - The core owns the todo rules (one item per thing the model will do, each closed on its own
//   result) and ties reports to events the model can observe.
// - The reading and the reasoning stay with the session. With the task tool mounted, one more
//   sentence says when a subagent starts. V4.1 sessions showed no spawn-first habit, so both are
//   preventive.
// - No capitalized or bold emphasis: "Never" appears only in the limits and the refusal rule.
//
// Left out on purpose, so a later edit does not re-add them: the RFC 2119 keyword line and the
// <critical> block, the execution-tooling paragraph (the eval tool description already carries
// batching for this model), the Test Discipline section, and the V4 repairs (directive authority,
// settled reading). Reasoning effort, sampling and the tool-call format are request plumbing and
// never prompt text.

use crate::deepseek_v4_1_flash_rules::{DEEPSEEK_V41_FLASH_RULES, DEEPSEEK_V41_FLASH_SECTIONS};
use crate::rule_table::{RuleTable, build_rule_table_prompt};
use maho_core::dynamic_prompt::build::BuildDynamicSystemPromptOptions;

fn deepseek_v41_flash_opening(app_name: &str) -> String {
    format!(
        "You are {app_name}, a coding agent working in the user's workspace. You carry the user's goal to a finished, verified result: they hand you a problem and come back to find it solved."
    )
}

pub fn build_deepseek_v41_flash_prompt(options: BuildDynamicSystemPromptOptions<'_>) -> String {
    let table = RuleTable {
        rules: DEEPSEEK_V41_FLASH_RULES.as_slice(),
        sections: DEEPSEEK_V41_FLASH_SECTIONS,
        list_sections: &["Code", "Limits"],
        opening: deepseek_v41_flash_opening,
    };
    build_rule_table_prompt(options, &table)
}
