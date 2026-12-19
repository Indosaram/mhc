// Port of `prompt-preset/rule-table.ts` (senpi 35b6f67742, senpi#8563): the renderer the rule-table presets
// share. Each preset owns its rule data, and this file turns a table into the core.
//
// Upstream also returns `renderedRuleIds` for a host to ask whether a core states a rule; nothing in mhc reads
// it, so the renderer returns only the prompt.

use maho_core::dynamic_prompt::{
    PromptSurface,
    build::{
        BuildDynamicSystemPromptOptions, DynamicPromptCoreContext, build_dynamic_system_prompt,
    },
    workstation::WorkstationDialect,
};

pub struct PromptRule {
    pub id: &'static str,
    pub section: &'static str,
    pub directive: String,
    /// Rendered only when the session has one of these tools; `None` means always.
    pub requires_tool: Option<&'static [&'static str]>,
    /// Rendered only on these surfaces; `None` means every surface.
    pub surfaces: Option<&'static [PromptSurface]>,
}

pub struct RuleTable<'a> {
    pub rules: &'a [PromptRule],
    pub sections: &'a [&'static str],
    /// Sections rendered as a "- " list; every other section renders one paragraph per rule.
    pub list_sections: &'a [&'static str],
    /// The sentence the core opens with, given the host's app name.
    pub opening: fn(&str) -> String,
}

fn active_rules<'a>(
    table: &RuleTable<'a>,
    tool_names: &[&str],
    surface: PromptSurface,
) -> Vec<&'a PromptRule> {
    table
        .rules
        .iter()
        .filter(|rule| {
            let has_tool = rule
                .requires_tool
                .is_none_or(|tools| tools.iter().any(|name| tool_names.contains(name)));
            has_tool
                && rule
                    .surfaces
                    .is_none_or(|surfaces| surfaces.contains(&surface))
        })
        .collect()
}

fn render_core(table: &RuleTable<'_>, context: &DynamicPromptCoreContext) -> String {
    let tool_names: Vec<&str> = context
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    let rules = active_rules(table, &tool_names, context.surface);
    let mut sections: Vec<String> = table
        .sections
        .iter()
        .filter_map(|section| {
            let directives: Vec<&str> = rules
                .iter()
                .filter(|rule| rule.section == *section)
                .map(|rule| rule.directive.as_str())
                .collect();
            // A section whose rules are all bound to tools the session lacks renders nothing.
            if directives.is_empty() {
                return None;
            }
            let body = if table.list_sections.contains(section) {
                directives
                    .iter()
                    .map(|directive| format!("- {directive}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                directives.join("\n\n")
            };
            Some(format!("## {section}\n\n{body}"))
        })
        .collect();
    // Only the guidelines: the provider request carries every tool schema, so the core renders no tool list.
    if let Some(guidelines_at) = context.tool_section.find("## Tool Guidelines") {
        sections.push(context.tool_section[guidelines_at..].to_owned());
    }
    let app_name = maho_core::config::app_name();
    format!(
        "{}\n\n{}",
        (table.opening)(&app_name),
        sections.join("\n\n")
    )
}

pub fn build_rule_table_prompt(
    options: BuildDynamicSystemPromptOptions<'_>,
    table: &RuleTable<'_>,
) -> String {
    let core = |context: &DynamicPromptCoreContext| render_core(table, context);
    let options = BuildDynamicSystemPromptOptions {
        core_prompt: Some(&core),
        workstation_dialect: Some(WorkstationDialect::Codex),
        ..options
    };
    build_dynamic_system_prompt(&options)
}
