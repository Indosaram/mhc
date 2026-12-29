//! Which models are served the Antigravity CLI (agy) tool set instead of mhc's own tools.
//!
//! Gemini reaches mhc through several APIs (native Google, OpenAI-compatible gateways), so the
//! model id decides, not the API.

use std::sync::{LazyLock, OnceLock};

use regex::Regex;

static GEMINI_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?:^|[/@:._-])gemini[._-]").expect("literal pattern"));
static IMAGE_OUTPUT_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)[._-]image(?:$|[/@:._-])").expect("literal pattern"));

/// The tools agy 1.6.4 declares to Gemini, in declaration order. The three board tools exist only
/// once a conversation has a swarm, and `finish` only in a workflow's agent.
pub const AGY_TOOL_NAMES: [&str; 22] = [
    "read_file",
    "run_command",
    "manage_task",
    "update_steps",
    "send_message",
    "schedule",
    "invoke_subagent",
    "define_subagent",
    "manage_subagents",
    "write_file",
    "edit_file",
    "search_web",
    "run_workflow",
    "swarm",
    "post_message",
    "read_board",
    "swarm_wait",
    "ask_question",
    "call_mcp_tool",
    "list_resources",
    "read_resource",
    "finish",
];

/// The tools of agy's read-only research agent, in its order.
pub const RESEARCH_TOOL_NAMES: [&str; 9] = [
    "read_file",
    "search_web",
    "run_command",
    "send_message",
    "schedule",
    "call_mcp_tool",
    "list_resources",
    "read_resource",
    "manage_task",
];

/// What agy tells an agent that has a shell but may only read.
pub const READ_ONLY_SHELL_RULE: &str = "Only use the run_command tool for read-only exploration (e.g. listing directories, reading files, inspecting VCS history); NEVER run commands that write, modify, delete, install, or otherwise change any file or state.";

/// The mhc tool an agy tool does the work of: a session's tool lists name mhc's tools, and what they
/// allow or withhold holds for a Gemini model as well.
pub fn mhc_counterpart(agy_tool: &str) -> Option<&'static str> {
    Some(match agy_tool {
        "read_file" => "read",
        "write_file" => "write",
        "edit_file" => "edit",
        "run_command" | "manage_task" | "run_workflow" => "bash",
        "update_steps" => "todo",
        "search_web" => "web_search",
        "ask_question" => "ask_user_question",
        "invoke_subagent" | "define_subagent" | "manage_subagents" | "send_message" | "swarm" => {
            "task"
        }
        _ => return None,
    })
}

static OWN_TOOLS: OnceLock<Vec<String>> = OnceLock::new();

/// Sets what this process, started as a subagent, is offered; the first call decides.
pub fn offer_only(names: Vec<String>) {
    let _ = OWN_TOOLS.set(names);
}

/// The agy tools this process may offer, in the order it declares them.
pub fn offered_tool_names() -> Vec<&'static str> {
    OWN_TOOLS.get().map_or_else(
        || AGY_TOOL_NAMES.to_vec(),
        |names| names.iter().map(String::as_str).collect(),
    )
}

/// Image-output models take no function declarations, so they keep the ordinary path.
pub fn uses_agy_tools(model_id: &str) -> bool {
    GEMINI_ID.is_match(model_id) && !IMAGE_OUTPUT_ID.is_match(model_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gemini_text_models_use_agy_tools_on_any_route() {
        for id in [
            "gemini-4-neon",
            "gemini-3.8-flash-high",
            "gemini-pro-agent",
            "ai-studio/gemini-helium",
            "google/gemini-2.5-pro",
        ] {
            assert!(uses_agy_tools(id), "{id}");
        }
    }

    #[test]
    fn other_families_and_image_output_models_do_not() {
        for id in [
            "gemini-3.1-flash-image",
            "gpt-6-astra",
            "claude-opus-5",
            "notgemini-4",
        ] {
            assert!(!uses_agy_tools(id), "{id}");
        }
    }
}
