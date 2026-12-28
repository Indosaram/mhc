//! Port of `permission-system/internal-tools.ts` (senpi 903b8336).

/// Harness state and observation tools, not general code or filesystem access.
pub const INTERNAL_PERMISSION_TOOLS: &[&str] = &[
    "todo",
    "tool_search",
    "ask_user",
    "request_user_input",
    "ask_user_question",
    "memory",
    "monitor",
    "create_goal",
    "update_goal",
    "get_goal",
    "bash_output",
    "bash_resize",
    "kill_bash",
];

/// Tools of the agy set (`maho-ext-agy-tools`) that keep session state, or that reach files and the
/// web only through mhc's own tools, whose nested calls are authorized themselves.
const AGY_INTERNAL_TOOLS: &[&str] = &[
    "read_file",
    "write_file",
    "edit_file",
    "search_web",
    "update_steps",
    "ask_question",
    // The MCP tools they run are authorized as nested calls.
    "call_mcp_tool",
    "list_resources",
    "read_resource",
    "schedule",
    "send_message",
    "define_subagent",
    "manage_subagents",
    "post_message",
    "read_board",
    "swarm_wait",
    "finish",
];

pub fn is_internal_permission_tool(tool_name: &str) -> bool {
    INTERNAL_PERMISSION_TOOLS.contains(&tool_name) || AGY_INTERNAL_TOOLS.contains(&tool_name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn internal_tools_are_exactly_the_upstream_thirteen() {
        let mut names = INTERNAL_PERMISSION_TOOLS.to_vec();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "ask_user",
                "ask_user_question",
                "bash_output",
                "bash_resize",
                "create_goal",
                "get_goal",
                "kill_bash",
                "memory",
                "monitor",
                "request_user_input",
                "todo",
                "tool_search",
                "update_goal",
            ]
        );
    }

    #[test]
    fn membership_covers_harness_tools_and_excludes_code_and_filesystem_tools() {
        for name in INTERNAL_PERMISSION_TOOLS {
            assert!(is_internal_permission_tool(name), "{name}");
        }
        for name in [
            "bash",
            "eval",
            "read",
            "write",
            "edit",
            "apply_patch",
            "grep",
            "ls",
            "Todo",
            "todo ",
            "",
        ] {
            assert!(!is_internal_permission_tool(name), "{name:?}");
        }
    }
}
