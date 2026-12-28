//! Session role enforcement inside the memory extension: a session opened with
//! `context.memory_write = "deny"` (recall-only) or `context.effect_tools = "deny"`.
//!
//! Behaviour spec: `docs/cleanroom/specs/session-policy.md` §4 (memory side of B6/C10), with the
//! owner answers of `docs/cleanroom/specs/omo-regressions-decisions.md` (newer effect tools join the
//! effect set; the filesystem guard covers the whole memory root). The host side (exclusion list,
//! recorded policy entry, command gate) lives in `maho-cli`; this module is the extension's own
//! defence: it withholds the memory write tools, refuses write-class file access under the memory
//! store, refuses effect and non-allowlisted MCP tool calls, and refuses the memory commands that
//! change memory.
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use maho_ext_api::{
    ExtensionSessionProfile, FilesystemOperation, FilesystemPolicy, FilesystemPolicyDecision,
    FilesystemPolicyRequest,
};
use serde_json::Value;

use crate::engine::{BINDING_ENTRY_TYPE, LEGACY_BINDING_ENTRY_TYPE};

/// `open_session.context` key of the recall-only role (interface fact).
pub const MEMORY_WRITE_CONTEXT_KEY: &str = "memory_write";
/// `open_session.context` key of the no-effect-tools role (interface fact).
pub const EFFECT_TOOLS_CONTEXT_KEY: &str = "effect_tools";
/// The only value either key accepts.
pub const DENY: &str = "deny";
/// Refusal code of a recall-only session.
pub const MEMORY_WRITE_DENIED: &str = "memory_write_denied";
/// Refusal code of a session without effect tools.
pub const EFFECT_TOOLS_DENIED: &str = "effect_tools_denied";
/// Field of a `memory-binding` entry that records the recall-only role.
pub const BINDING_DENY_FIELD: &str = "memoryWrite";

// The tables below are the single source of the role sets: the host (`maho-cli`
// `session_role_policy`) builds its exclusion list from them and matches with the same predicates,
// so the two sides cannot drift.

/// Tools that write memory (interface fact for this build). `memory` is the legacy name;
/// `onboarding_memory_apply` commits the facts chosen during the onboarding tour.
pub const MEMORY_WRITE_TOOLS: &[&str] = &[
    "retain",
    "memory_forget",
    "memory_apply_patch",
    "memory",
    "onboarding_memory_apply",
];

/// Tools that can change the machine or other sessions outside the `write`/`edit` filesystem
/// policy (interface fact: what `memory_write_deny_effects` and `effect_tools_deny` promise).
/// `computer_actions` drives the desktop, `omo_desktop_toolkit` acquires the hosting app's
/// `desktop_*` tools, `omo_browser_bridge` steers the browser skill, and `onboarding_understand`
/// sends other agents' transcripts to a model.
pub const EFFECT_TOOLS: &[&str] = &[
    "bash",
    "bash_input",
    "bash_output",
    "bash_resize",
    "kill_bash",
    "monitor",
    "powershell",
    "eval",
    "apply_patch",
    "lsp_rename",
    "lsp_format",
    "ast_grep_replace",
    "generate_image",
    "computer",
    "task",
    "dag",
    "workflow",
    "workpool",
    "browser",
    "git_bash",
    "session_send",
    "team",
    "schedule_prompt",
    "schedule_wakeup",
    "computer_actions",
    "omo_desktop_toolkit",
    "omo_browser_bridge",
    "onboarding_understand",
    // agy's tools for Gemini models; its file tools write through mhc's own, under their policy.
    "run_command",
    "run_workflow",
    "manage_task",
    "schedule",
    "send_message",
    "invoke_subagent",
    "define_subagent",
    "manage_subagents",
    "swarm",
    "post_message",
    "call_mcp_tool",
];

/// Tool families in the effect set, matched by prefix. `thread_` covers the gateway tools that
/// launch, steer and close other sessions (the whole family, so a new one cannot slip past), and
/// `desktop_` the tools a hosting app grants through `omo_desktop_toolkit`.
pub const EFFECT_TOOL_PREFIXES: &[&str] = &["task_", "team_", "thread_", "desktop_"];

/// The tool-exclusion entries that withhold the effect set: every name, then each prefix family as
/// a `prefix*` pattern (the form the host's exclusion list understands).
pub fn effect_exclusions() -> Vec<String> {
    EFFECT_TOOLS
        .iter()
        .map(|name| (*name).to_owned())
        .chain(
            EFFECT_TOOL_PREFIXES
                .iter()
                .map(|prefix| format!("{prefix}*")),
        )
        .collect()
}

/// The tool-exclusion entries that withhold the memory write tools.
pub fn memory_write_exclusions() -> Vec<String> {
    MEMORY_WRITE_TOOLS
        .iter()
        .map(|name| (*name).to_owned())
        .collect()
}

/// MCP tools a restricted session may still call: `(server, tool)` of the remote read-only builtin
/// servers (interface fact). The names alone do not prove the owner: in a restricted session the
/// MCP client (`maho-ext-mcp`, `retain_role_restricted_servers`) loads only the servers the builtin
/// MCP extension declared, so a user, project, Claude, plugin or skill server cannot answer to one
/// of these names.
pub const READ_ONLY_MCP_TOOLS: [(&str, &str); 3] = [
    ("context7", "resolve-library-id"),
    ("context7", "query-docs"),
    ("grep_app", "searchGitHub"),
];

/// The gateway tool name each allowlisted server is reached through (`mcp_<first word>`).
const READ_ONLY_MCP_GATEWAYS: [(&str, &str); 2] =
    [("mcp_context7", "context7"), ("mcp_grep", "grep_app")];

const RESOURCE_TOOLS: [&str; 2] = ["mcp_list_resources", "mcp_read_resource"];

/// Whether the profile asks for a recall-only session (exactly `deny`).
pub fn denies_memory_writes(profile: &ExtensionSessionProfile) -> bool {
    profile
        .session_context
        .get(MEMORY_WRITE_CONTEXT_KEY)
        .is_some_and(|value| value == DENY)
}

/// Whether the profile asks for a session without effect tools (exactly `deny`).
pub fn denies_effect_tools(profile: &ExtensionSessionProfile) -> bool {
    profile
        .session_context
        .get(EFFECT_TOOLS_CONTEXT_KEY)
        .is_some_and(|value| value == DENY)
}

/// Whether any memory binding entry of the session records the recall-only role. A later entry
/// without the marker never lifts it.
pub fn binding_denies(entries: &[Value]) -> bool {
    entries.iter().any(|entry| {
        entry.get("type").and_then(Value::as_str) == Some("custom")
            && matches!(
                entry.get("customType").and_then(Value::as_str),
                Some(BINDING_ENTRY_TYPE | LEGACY_BINDING_ENTRY_TYPE)
            )
            && entry
                .get("data")
                .and_then(|data| data.get(BINDING_DENY_FIELD))
                .and_then(Value::as_str)
                == Some(DENY)
    })
}

/// Add the recall-only marker to the data of a new binding entry.
pub fn mark_binding(data: &mut Value) {
    if let Some(object) = data.as_object_mut() {
        object.insert(
            BINDING_DENY_FIELD.to_owned(),
            Value::String(DENY.to_owned()),
        );
    }
}

/// The role of one mounted session. Restrictions only ever get added.
#[derive(Debug, Default)]
pub struct SessionRole {
    memory_denied: AtomicBool,
    effect_denied: AtomicBool,
}

impl SessionRole {
    pub fn from_profile(profile: &ExtensionSessionProfile) -> Arc<Self> {
        Arc::new(Self {
            memory_denied: AtomicBool::new(denies_memory_writes(profile)),
            effect_denied: AtomicBool::new(denies_effect_tools(profile)),
        })
    }

    pub fn memory_denied(&self) -> bool {
        self.memory_denied.load(Ordering::SeqCst)
    }

    pub fn effect_denied(&self) -> bool {
        self.effect_denied.load(Ordering::SeqCst)
    }

    pub fn restricted(&self) -> bool {
        self.memory_denied() || self.effect_denied()
    }

    /// Make the session recall-only (a recorded binding said so); never undone.
    pub fn deny_memory_writes(&self) {
        self.memory_denied.store(true, Ordering::SeqCst);
    }
}

fn canonical_name(name: &str) -> String {
    name.trim().to_lowercase().replace('-', "_")
}

/// Whether `name` is a memory write tool; case-insensitive, `-` read as `_`.
pub fn is_memory_write_tool(name: &str) -> bool {
    MEMORY_WRITE_TOOLS.contains(&canonical_name(name).as_str())
}

/// Whether `name` is in the effect set or one of its prefix families.
pub fn is_effect_tool(name: &str) -> bool {
    let name = canonical_name(name);
    EFFECT_TOOLS.contains(&name.as_str())
        || EFFECT_TOOL_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

fn is_mcp_tool(name: &str) -> bool {
    canonical_name(name).starts_with("mcp_")
}

fn is_shell(name: &str) -> bool {
    let name = canonical_name(name);
    name == "bash" || name.ends_with("_bash")
}

/// Whether this MCP call stays inside the read-only allowlist. Names are compared exactly, so
/// ellipsized, collision-suffixed and look-alike names fall outside it.
pub fn read_only_mcp_call(name: &str, input: &Value) -> bool {
    if READ_ONLY_MCP_TOOLS
        .iter()
        .any(|(server, tool)| name == format!("mcp_{server}_{tool}"))
    {
        return true;
    }
    let text = |key: &str| input.get(key).and_then(Value::as_str);
    if let Some((_, server)) = READ_ONLY_MCP_GATEWAYS
        .iter()
        .find(|(gateway, _)| *gateway == name)
    {
        return match text("op") {
            Some("search" | "describe") => true,
            Some("call") => text("tool").is_some_and(|tool| {
                READ_ONLY_MCP_TOOLS
                    .iter()
                    .any(|(owner, allowed)| owner == server && *allowed == tool)
            }),
            _ => false,
        };
    }
    if RESOURCE_TOOLS.contains(&name) {
        return text("server").is_some_and(|server| {
            READ_ONLY_MCP_GATEWAYS
                .iter()
                .any(|(_, allowed)| *allowed == server)
        });
    }
    false
}

fn command_names_root(input: &Value, roots: &[PathBuf]) -> bool {
    let Some(command) = input.get("command").and_then(Value::as_str) else {
        return false;
    };
    roots.iter().any(|root| {
        let shown = root.to_string_lossy();
        !shown.is_empty() && command.contains(shown.as_ref())
    })
}

/// Whether a tool with this name may be registered for the session.
pub fn keeps_tool(role: &SessionRole, name: &str) -> bool {
    !(role.memory_denied() && is_memory_write_tool(name))
}

/// Why a tool call is refused in this session, or `None` when it may run. `roots` are the
/// guarded memory directories a shell command may not name.
pub fn tool_call_refusal(
    role: &SessionRole,
    name: &str,
    input: &Value,
    roots: &[PathBuf],
) -> Option<String> {
    let outside_mcp_allowlist = is_mcp_tool(name) && !read_only_mcp_call(name, input);
    if role.memory_denied() {
        let refused = is_memory_write_tool(name)
            || is_effect_tool(name)
            || outside_mcp_allowlist
            || (is_shell(name) && command_names_root(input, roots));
        return refused.then(|| {
            format!(
                "{MEMORY_WRITE_DENIED}: the tool {name} is refused because this session is \
                 recall-only (memory_write=deny); it may read memory but not change it, and it \
                 runs no execution, effect or spawning tool."
            )
        });
    }
    if role.effect_denied() && (is_effect_tool(name) || outside_mcp_allowlist) {
        return Some(format!(
            "{EFFECT_TOOLS_DENIED}: the tool {name} is refused because this session runs without \
             execution, effect or spawning tools (effect_tools=deny); memory writes are still \
             allowed."
        ));
    }
    None
}

/// `path` with its longest existing ancestor resolved through symlinks, so a guarded root
/// compares against the canonical path the host hands a filesystem policy.
pub fn resolve_existing_prefix(path: &Path) -> PathBuf {
    let mut missing = Vec::new();
    let mut current = path.to_path_buf();
    loop {
        if let Ok(real) = current.canonicalize() {
            let mut resolved = real;
            for name in missing.iter().rev() {
                resolved.push(name);
            }
            return resolved;
        }
        match (current.file_name().map(ToOwned::to_owned), current.parent()) {
            (Some(name), Some(parent)) => {
                missing.push(name);
                current = parent.to_path_buf();
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// The filesystem decision for one request: write-class access under a guarded root is refused
/// while the session is recall-only.
pub fn filesystem_decision(
    role: &SessionRole,
    roots: &[PathBuf],
    request: &FilesystemPolicyRequest,
) -> FilesystemPolicyDecision {
    if !role.memory_denied() || request.operation != FilesystemOperation::Write {
        return FilesystemPolicyDecision::Allow;
    }
    let target = &request.canonical_path;
    let guarded = roots
        .iter()
        .any(|root| target.starts_with(root) || target.starts_with(resolve_existing_prefix(root)));
    if guarded {
        FilesystemPolicyDecision::Deny {
            reason: format!(
                "{MEMORY_WRITE_DENIED}: {} may not write {}: the path is inside the memory store \
                 and this session is recall-only (memory_write=deny).",
                request.tool_name,
                target.display()
            ),
        }
    } else {
        FilesystemPolicyDecision::Allow
    }
}

/// The filesystem policy the extension registers for a recall-only session.
pub fn filesystem_policy(role: Arc<SessionRole>, roots: Vec<PathBuf>) -> FilesystemPolicy {
    let roots = Arc::new(roots);
    FilesystemPolicy {
        check: Arc::new(move |request| {
            let decision = filesystem_decision(&role, &roots, &request);
            Box::pin(async move { Ok(decision) })
        }),
        denied_roots: None,
    }
}

/// The `/memory` subcommands that only read (a bare `/memory` reads too). `doctor` reads unless it
/// is asked to `--fix`.
pub const READ_ONLY_MEMORY_SUBCOMMANDS: &[&str] =
    &["view", "status", "stats", "engine", "search", "doctor"];

/// Whether `/memory <args>` only reads memory: the one allowlist both the memory extension and the
/// host command gate (`maho-cli` `session_role_policy`) apply to a recall-only session.
pub fn memory_command_is_read_only(args: &str) -> bool {
    let mut words = args.split_whitespace();
    match words.next() {
        None => true,
        Some("doctor") => !words.any(|word| word == "--fix"),
        Some(first) => READ_ONLY_MEMORY_SUBCOMMANDS.contains(&first),
    }
}

/// Why one of the memory extension's own commands is refused, or `None` when it may run. `/memory`
/// keeps its read-only forms ([`memory_command_is_read_only`]); `/reflect` and `/dream` change
/// memory and are refused outright. An effect-denied session runs every memory command.
pub fn memory_command_refusal(role: &SessionRole, command: &str, args: &str) -> Option<String> {
    let refused = match command {
        "memory" => !memory_command_is_read_only(args),
        "reflect" | "dream" => true,
        _ => false,
    };
    if !refused {
        return None;
    }
    let shown = format!("/{command} {}", args.trim());
    write_refusal(role, shown.trim_end())
}

/// Why `action` is refused in this session, or `None` when it may run: the one predicate every
/// path that writes memory asks before it writes (`memory-surface.md` §0.4). `action` names the
/// command or the part of it that writes.
pub fn write_refusal(role: &SessionRole, action: &str) -> Option<String> {
    role.memory_denied().then(|| refusal_text(action))
}

/// The refusal of `action` in a recall-only session, naming the policy and the action.
pub fn refusal_text(action: &str) -> String {
    format!(
        "{MEMORY_WRITE_DENIED}: {action} is refused because this session is recall-only \
         (memory_write=deny); only the read-only memory commands run here."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn role(memory: bool, effect: bool) -> SessionRole {
        let role = SessionRole::default();
        if memory {
            role.deny_memory_writes();
        }
        role.effect_denied.store(effect, Ordering::SeqCst);
        role
    }

    fn profile(pairs: &[(&str, &str)]) -> ExtensionSessionProfile {
        ExtensionSessionProfile {
            session_context: pairs
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn only_the_exact_deny_value_restricts_a_profile() {
        // Given / When / Then
        assert!(denies_memory_writes(&profile(&[("memory_write", "deny")])));
        assert!(denies_effect_tools(&profile(&[("effect_tools", "deny")])));
        for value in ["allow", "Deny", ""] {
            assert!(!denies_memory_writes(&profile(&[("memory_write", value)])));
            assert!(!denies_effect_tools(&profile(&[("effect_tools", value)])));
        }
        assert!(!SessionRole::from_profile(&profile(&[])).restricted());
    }

    #[test]
    fn m2_recall_only_refuses_writers_effects_and_unlisted_mcp() {
        // Given a recall-only session
        let role = role(true, false);
        let roots = [PathBuf::from("/home/u/.omo/memory")];
        // When / Then: writers, effects and unlisted MCP names are refused
        for name in [
            "retain",
            "Memory_Apply-Patch",
            "bash",
            "task_send",
            "mcp_localfs_create_file",
            "mcp_context7_resolve_library_id",
            "mcp_context7_resolve-library-id_9f3c",
        ] {
            let reason = tool_call_refusal(&role, name, &json!({}), &roots)
                .unwrap_or_else(|| panic!("{name} must be refused"));
            assert!(reason.starts_with("memory_write_denied: "), "{reason}");
            assert!(reason.contains(name), "{reason}");
            assert!(reason.contains("memory_write=deny"), "{reason}");
        }
        // And the read-only allowlist and memory reads pass
        for name in [
            "mcp_context7_query-docs",
            "mcp_grep_app_searchGitHub",
            "read",
            "recall",
        ] {
            assert_eq!(
                tool_call_refusal(&role, name, &json!({}), &roots),
                None,
                "{name}"
            );
        }
    }

    #[test]
    fn m3_gateways_and_resource_tools_follow_the_allowlist() {
        // Given a recall-only session
        let role = role(true, false);
        let check = |name: &str, input: Value| tool_call_refusal(&role, name, &input, &[]);
        // When / Then
        assert_eq!(
            check("mcp_context7", json!({"op": "call", "tool": "query-docs"})),
            None
        );
        assert_eq!(check("mcp_context7", json!({"op": "search"})), None);
        assert!(check("mcp_grep", json!({"op": "call", "tool": "query-docs"})).is_some());
        assert_eq!(
            check("mcp_grep", json!({"op": "call", "tool": "searchGitHub"})),
            None
        );
        assert!(check("mcp_docs", json!({"op": "search"})).is_some());
        assert!(check("mcp_read_resource", json!({"server": "localfs"})).is_some());
        assert!(check("mcp_list_resources", json!({})).is_some());
        assert_eq!(
            check("mcp_list_resources", json!({"server": "context7"})),
            None
        );
    }

    #[test]
    fn m4_effect_denial_keeps_memory_writes() {
        // Given a session without effect tools
        let role = role(false, true);
        // When / Then: memory writers pass
        for name in ["retain", "memory_apply_patch"] {
            assert_eq!(
                tool_call_refusal(&role, name, &json!({}), &[]),
                None,
                "{name}"
            );
        }
        // And effects and local MCP tools are refused with the effect code
        for name in ["bash", "eval", "team_create", "mcp_localfs_create_file"] {
            let reason = tool_call_refusal(&role, name, &json!({}), &[])
                .unwrap_or_else(|| panic!("{name} must be refused"));
            assert!(reason.starts_with("effect_tools_denied: "), "{reason}");
            assert!(reason.contains("effect_tools=deny"), "{reason}");
            assert!(
                reason.contains("memory writes are still allowed"),
                "{reason}"
            );
        }
    }

    #[test]
    fn a_shell_outside_the_effect_set_may_not_name_the_memory_root() {
        // Given a recall-only session and a shell tool that is not in the effect set
        let role = role(true, false);
        let roots = [PathBuf::from("/srv/mem")];
        // When / Then
        assert!(
            tool_call_refusal(
                &role,
                "zsh_bash",
                &json!({"command": "rm -rf /srv/mem/agents"}),
                &roots
            )
            .is_some()
        );
        assert_eq!(
            tool_call_refusal(&role, "zsh_bash", &json!({"command": "ls /tmp"}), &roots),
            None
        );
    }

    #[test]
    fn an_unrestricted_session_refuses_nothing() {
        let role = SessionRole::default();
        for name in ["retain", "bash", "mcp_localfs_create_file", "task"] {
            assert_eq!(tool_call_refusal(&role, name, &json!({}), &[]), None);
        }
        assert_eq!(memory_command_refusal(&role, "memory", "prune"), None);
    }

    #[test]
    fn m5_writes_under_the_memory_root_are_refused() {
        // Given a recall-only session and a memory root on disk
        let dir = tempfile::tempdir().expect("dir");
        let root = dir.path().join("memory");
        std::fs::create_dir_all(root.join("agents/x/repo")).expect("mkdir");
        let role = role(true, false);
        let roots = vec![root.clone()];
        let request = |path: PathBuf, operation| FilesystemPolicyRequest {
            operation,
            canonical_path: path,
            tool_name: "write".to_owned(),
        };
        let inside = resolve_existing_prefix(&root.join("agents/x/repo/a.md"));
        let outside = resolve_existing_prefix(&dir.path().join("notes.md"));
        // When / Then
        match filesystem_decision(
            &role,
            &roots,
            &request(inside.clone(), FilesystemOperation::Write),
        ) {
            FilesystemPolicyDecision::Deny { reason } => {
                assert!(reason.starts_with("memory_write_denied: "), "{reason}");
            }
            FilesystemPolicyDecision::Allow => panic!("a write inside the memory root passed"),
        }
        assert_eq!(
            filesystem_decision(&role, &roots, &request(inside, FilesystemOperation::Read)),
            FilesystemPolicyDecision::Allow
        );
        assert_eq!(
            filesystem_decision(&role, &roots, &request(outside, FilesystemOperation::Write)),
            FilesystemPolicyDecision::Allow
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_root_is_resolved_before_comparing() {
        // Given a memory root reached through a symlink
        let dir = tempfile::tempdir().expect("dir");
        let real = dir.path().join("real");
        std::fs::create_dir_all(&real).expect("mkdir");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");
        let role = role(true, false);
        // When the request names the real path
        let request = FilesystemPolicyRequest {
            operation: FilesystemOperation::Write,
            canonical_path: real.canonicalize().expect("real").join("a.md"),
            tool_name: "edit".to_owned(),
        };
        // Then the guard over the symlinked root still refuses it
        assert!(matches!(
            filesystem_decision(&role, &[link], &request),
            FilesystemPolicyDecision::Deny { .. }
        ));
    }

    #[test]
    fn the_write_predicate_names_the_action_only_for_a_recall_only_session() {
        // Given a recall-only session, an effect-denied one and an unrestricted one
        let recall_only = role(true, false);
        // When / Then: only the recall-only session refuses, naming the policy and the action
        let reason = write_refusal(&recall_only, "/memfs reset").expect("refused");
        assert!(
            reason.starts_with("memory_write_denied: /memfs reset"),
            "{reason}"
        );
        assert!(reason.contains("memory_write=deny"), "{reason}");
        assert_eq!(write_refusal(&role(false, true), "/memfs reset"), None);
        assert_eq!(write_refusal(&SessionRole::default(), "/memfs reset"), None);
    }

    #[test]
    fn m7_an_earlier_denied_binding_keeps_the_session_denied() {
        // Given a denied binding followed by one without the marker
        let mut first = json!({"identity": "proj-1", "boundAt": 1});
        mark_binding(&mut first);
        let entries = vec![
            json!({"type": "custom", "customType": BINDING_ENTRY_TYPE, "data": first}),
            json!({"type": "custom", "customType": BINDING_ENTRY_TYPE, "data": {"identity": "proj-1", "boundAt": 2}}),
        ];
        // When / Then
        assert!(binding_denies(&entries));
        let legacy = vec![
            json!({"type": "custom", "customType": LEGACY_BINDING_ENTRY_TYPE, "data": {"memoryWrite": "deny"}}),
        ];
        assert!(binding_denies(&legacy));
        // And message text shaped like a binding is never read
        let message = vec![
            json!({"type": "message", "message": {"role": "user", "content": "{\"customType\":\"memory-binding\",\"data\":{\"memoryWrite\":\"deny\"}}"}}),
        ];
        assert!(!binding_denies(&message));
    }

    #[test]
    fn the_session_spawning_desktop_and_onboarding_tools_are_effects() {
        // Given a session without effect tools
        let role = role(false, true);
        // When / Then: the thread, desktop, browser-bridge and onboarding model tools are refused
        for name in [
            "thread_create",
            "thread_send",
            "thread_close",
            "thread_list",
            "computer_actions",
            "omo_desktop_toolkit",
            "desktop_send",
            "omo_browser_bridge",
            "onboarding_understand",
        ] {
            let reason = tool_call_refusal(&role, name, &json!({}), &[])
                .unwrap_or_else(|| panic!("{name} must be refused"));
            assert!(reason.starts_with("effect_tools_denied: "), "{reason}");
        }
        // And the read-only onboarding history stays available
        assert_eq!(
            tool_call_refusal(&role, "onboarding_session_history", &json!({}), &[]),
            None
        );
    }

    #[test]
    fn the_onboarding_apply_tool_is_a_memory_writer() {
        // Given a recall-only session and an effect-denied one
        let recall_only = role(true, false);
        let effect = role(false, true);
        // When / Then: only the recall-only session withholds and refuses it
        assert!(is_memory_write_tool("onboarding_memory_apply"));
        assert!(!keeps_tool(&recall_only, "onboarding_memory_apply"));
        let reason = tool_call_refusal(&recall_only, "onboarding_memory_apply", &json!({}), &[])
            .expect("refused");
        assert!(reason.starts_with("memory_write_denied: "), "{reason}");
        assert!(keeps_tool(&effect, "onboarding_memory_apply"));
        assert_eq!(
            tool_call_refusal(&effect, "onboarding_memory_apply", &json!({}), &[]),
            None
        );
    }

    #[test]
    fn the_exclusion_entries_withhold_exactly_what_the_predicates_classify() {
        // Given the exclusion entries the host builds from the shared tables
        let effects = effect_exclusions();
        let writers = memory_write_exclusions();
        let withheld = |entries: &[String], name: &str| {
            entries.iter().any(|entry| match entry.strip_suffix('*') {
                Some(prefix) => name.starts_with(prefix),
                None => entry == name,
            })
        };
        // When / Then: every classified name is withheld, and an unrelated name is not
        for name in EFFECT_TOOLS.iter().copied().chain([
            "task_send",
            "team_create",
            "thread_create",
            "desktop_send",
        ]) {
            assert!(is_effect_tool(name), "{name}");
            assert!(withheld(&effects, name), "{name} in {effects:?}");
        }
        for name in MEMORY_WRITE_TOOLS.iter().copied() {
            assert!(withheld(&writers, name), "{name} in {writers:?}");
        }
        for name in [
            "read",
            "recall",
            "session_list",
            "onboarding_session_history",
        ] {
            assert!(!is_effect_tool(name) && !withheld(&effects, name), "{name}");
        }
    }

    #[test]
    fn memory_commands_keep_only_their_read_only_forms() {
        // Given a recall-only session
        let recall_only = role(true, false);
        // When / Then
        for args in [
            "",
            "view",
            "status",
            "stats",
            "engine",
            "search deploy host",
            "doctor --json",
        ] {
            assert_eq!(
                memory_command_refusal(&recall_only, "memory", args),
                None,
                "{args}"
            );
        }
        for args in [
            "forget m1",
            "update m1 --importance 0.5",
            "prune",
            "import-legacy --dry-run",
            "unlock .git/index.lock",
            "doctor --fix",
            "doctor --json --fix --dry-run",
            "bogus",
        ] {
            let reason = memory_command_refusal(&recall_only, "memory", args).expect(args);
            assert!(
                reason.starts_with("memory_write_denied: /memory"),
                "{reason}"
            );
        }
        for command in ["reflect", "dream"] {
            let reason = memory_command_refusal(&recall_only, command, "").expect(command);
            assert!(
                reason.starts_with(&format!("memory_write_denied: /{command}")),
                "{reason}"
            );
        }
        // And an effect-denied session runs them all
        let effect = role(false, true);
        assert_eq!(memory_command_refusal(&effect, "reflect", ""), None);
        assert_eq!(memory_command_refusal(&effect, "memory", "prune"), None);
    }
}
