//! Session role policy at the host: `open_session.context` keys `memory_write`, `effect_tools` and
//! `tools_exclude`. In-process mounts cover tool exclusion; the real stdio host covers the cases
//! that need an isolated memory root (the process environment is set per child process).

use std::collections::BTreeMap;
use std::time::Duration;

use maho_cli::cli::host_runtime::{
    CliRuntimeConfiguration, CliRuntimeRequest, MountedRuntime, mount_agent_session_runtime,
};
use maho_cli::cli::session_role_policy::{
    EFFECT_TOOLS, SessionRolePolicy, is_effect_tool, is_memory_write_tool,
};
use maho_core::project_trust::AppMode;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

const STEP: Duration = Duration::from_secs(60);

async fn mount_with_context(
    dir: &tempfile::TempDir,
    context: &[(&str, &str)],
) -> Result<MountedRuntime, String> {
    let project = dir.path().join("project");
    let agent = dir.path().join("agent");
    for path in [&project, &agent] {
        std::fs::create_dir_all(path).expect("fixture directory");
    }
    let provider =
        maho_ai::providers::faux::faux_provider(Default::default()).expect("valid faux provider");
    let mut runtime = maho_core::model_runtime::ModelRuntime::create_sync(
        maho_core::model_runtime::CreateModelRuntimeOptions {
            models_path: Some(agent.join("models.json")),
            auth_path: Some(agent.join("auth.json")),
            providers: Some(Vec::new()),
            ..Default::default()
        },
    )
    .expect("valid model runtime");
    runtime.register_native_provider(provider.provider.clone());
    runtime
        .register_provider(
            "faux",
            maho_core::provider_composer::ProviderConfigInput {
                config: maho_core::model_config_schema::ModelsJsonProvider {
                    api_key: Some("fixture-key".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("configured provider");
    let model = provider.get_model(Some("faux-1")).expect("fixture model");
    let project = project.to_string_lossy().into_owned();
    let config = CliRuntimeConfiguration {
        cwd: project.clone(),
        agent_dir: agent.to_string_lossy().into_owned(),
        app_mode: AppMode::Rpc,
        ..Default::default()
    };
    let session_context: BTreeMap<String, String> = context
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect();
    let request = CliRuntimeRequest {
        cwd: Some(project),
        model: Some(model),
        session_profile: maho_ext_api::ExtensionSessionProfile {
            session_context,
            ..Default::default()
        },
        ..Default::default()
    };
    mount_agent_session_runtime(&config, request, Some(runtime), None).await
}

#[tokio::test]
async fn h8_an_exclusion_naming_no_tool_fails_the_open() {
    let dir = tempfile::tempdir().expect("isolated mount");
    let Err(error) =
        mount_with_context(&dir, &[("tools_exclude", "bash,no_such_tool,mcp_late")]).await
    else {
        panic!("the open must fail");
    };
    assert_eq!(
        error,
        "invalid_session_context: tools_exclude names no registered tool: no_such_tool"
    );
}

#[tokio::test]
async fn a_plain_exclusion_hides_the_tool_but_keeps_user_bash() {
    let dir = tempfile::tempdir().expect("isolated mount");
    let mounted = mount_with_context(&dir, &[("tools_exclude", "bash")])
        .await
        .expect("the open succeeds");
    let names: Vec<String> = mounted
        .session()
        .get_all_tools()
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    assert!(!names.iter().any(|name| name == "bash"), "{names:?}");
    assert!(!mounted.session().user_bash_denied());
    assert!(mounted.session().extension_command_gate().is_none());
    mounted.session().dispose().await;
}

/// Builtin tools that are deliberately outside the effect set. A tool that is neither here nor in
/// the effect set fails H14, so a new tool cannot silently escape the session role policy.
const NOT_AN_EFFECT: &[&str] = &[
    "read",
    "write",
    "edit",
    "grep",
    "glob",
    "find",
    "ls",
    "todo",
    "webfetch",
    "web_search",
    "$web_search",
    "x_search",
    "show_html_page",
    "skill",
    "tool_search",
    "ask_user_question",
    "request_user_input",
    "session_list",
    "onboarding_session_history",
    "look_at",
    "read_video",
    "lsp_diagnostics",
    "lsp_goto_definition",
    "lsp_find_references",
    "lsp_symbols",
    "lsp_prepare_rename",
    "lsp_hover",
    "ast_grep",
    "ast_grep_search",
    "recall",
    "memory_get",
    "memory_search",
    "create_goal",
    "get_goal",
    "update_goal",
    "git_overview",
    "git_file_diff",
    "git_hunk",
    "recent_commits",
    "supervisor_submit_work",
    "supervisor_work_status",
    "list_relocation_targets",
    "relocate_session",
    "mcp_list_resources",
    "mcp_read_resource",
    "read_file",
    "write_file",
    "edit_file",
    "search_web",
    "update_steps",
    "ask_question",
    "list_resources",
    "read_resource",
    "read_board",
    "swarm_wait",
    "finish",
];

/// Whether an exclusion list withholds `name`, with the core's rule (exact name or `prefix*`).
fn withheld_by(excluded: &[String], name: &str) -> bool {
    excluded.iter().any(|entry| match entry.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => entry == name,
    })
}

#[tokio::test]
async fn h14_every_tool_of_a_mount_without_eval_is_classified() {
    // Given a mount that excludes eval, as a restricted role does: eval-only tools (the gateway's
    // thread tools, the toolkit and bridge tools) are then direct tools, so the surface a restricted
    // session would see is the whole registry minus eval
    let dir = tempfile::tempdir().expect("isolated mount");
    let mounted = mount_with_context(&dir, &[("tools_exclude", "eval")])
        .await
        .expect("the open succeeds (eval is registered and excluded)");
    // When the surface is listed
    let names: Vec<String> = mounted
        .session()
        .get_all_tools()
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    mounted.session().dispose().await;
    // Then eval is gone and every other tool is classified
    assert!(!names.iter().any(|name| name == "eval"), "{names:?}");
    let unclassified: Vec<&String> = names
        .iter()
        .filter(|name| {
            !is_effect_tool(name)
                && !is_memory_write_tool(name)
                && !NOT_AN_EFFECT.contains(&name.as_str())
                // MCP tools are classified at call time by the read-only MCP allowlist.
                && !name.starts_with("mcp_")
        })
        .collect();
    assert!(
        unclassified.is_empty(),
        "classify these tools as effects or memory writers (maho_memory::write_guard) or list \
         them in NOT_AN_EFFECT: {unclassified:?}"
    );
    // And the exclusion list each restricted role builds withholds every tool it classifies
    for policy in [
        SessionRolePolicy {
            memory_write_denied: true,
            ..Default::default()
        },
        SessionRolePolicy {
            effect_tools_denied: true,
            ..Default::default()
        },
    ] {
        let excluded = policy.excluded_tools(None).unwrap_or_default();
        let escaped: Vec<&String> = names
            .iter()
            .filter(|name| {
                (is_effect_tool(name) || (policy.memory_write_denied && is_memory_write_tool(name)))
                    && !withheld_by(&excluded, name)
            })
            .collect();
        assert!(escaped.is_empty(), "{policy:?} leaves {escaped:?} visible");
    }
    assert!(
        EFFECT_TOOLS
            .iter()
            .all(|name| !NOT_AN_EFFECT.contains(name))
    );
}

/// The real stdio host in an isolated home with its own memory root.
struct Host {
    _child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
    lines: tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>,
    home: tempfile::TempDir,
}

impl Host {
    fn start(memory_enabled: bool) -> Self {
        let home = tempfile::tempdir().expect("isolated home");
        let agent = home.path().join("agent");
        std::fs::create_dir_all(agent.join("omo-senpi/omo-native")).expect("agent state dir");
        std::fs::write(
            agent.join("omo-senpi/omo-native/onboarding-completed"),
            "{}\n",
        )
        .expect("onboarding marker");
        std::fs::create_dir_all(home.path().join(".omo")).expect("home state dir");
        std::fs::write(home.path().join(".omo/onboarding-completed"), "{}\n")
            .expect("onboarding marker");
        if !memory_enabled {
            std::fs::write(
                home.path().join(".omo/omo.jsonc"),
                "{\"memory\":{\"enabled\":false}}\n",
            )
            .expect("config disabling memory");
        }
        let project = home.path().join("project");
        std::fs::create_dir_all(project.join(".omo")).expect("project dir");
        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_mhc"))
            .current_dir(&project)
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("PI_OFFLINE", "1")
            .env("MAHO_MEMORY_HOME", home.path().join("memory"))
            .env_remove("__PI_INTERNAL_SPAWN")
            .env_remove("OMO_CODING_AGENT_DIR")
            .env_remove("SENPI_CODING_AGENT_DIR")
            .env_remove("PI_CODING_AGENT_DIR")
            .env("MAHO_CODING_AGENT_DIR", &agent)
            .args(["--mode", "rpc", "--multi-session"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .expect("start the real host");
        let stdin = child.stdin.take().expect("piped stdin");
        let lines = tokio::io::BufReader::new(child.stdout.take().expect("piped stdout")).lines();
        Self {
            _child: child,
            stdin,
            lines,
            home,
        }
    }

    fn project(&self) -> String {
        self.home
            .path()
            .join("project")
            .to_string_lossy()
            .into_owned()
    }

    /// Sends one command with `id` and awaits exactly its response record.
    async fn call(&mut self, id: &str, mut command: serde_json::Value) -> serde_json::Value {
        command["id"] = id.into();
        tokio::time::timeout(
            STEP,
            self.stdin.write_all(format!("{command}\n").as_bytes()),
        )
        .await
        .expect("the host read its stdin in time")
        .expect("write command");
        tokio::time::timeout(STEP, async {
            loop {
                let line = self
                    .lines
                    .next_line()
                    .await
                    .expect("read host")
                    .expect("host closed stdout");
                let record: serde_json::Value = serde_json::from_str(&line).expect("json record");
                if record["type"] == "response" && record["id"] == id {
                    return record;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for the {id} response"))
    }
}

#[tokio::test]
async fn h9_a_memory_write_denial_without_memory_fails_the_open() {
    let mut host = Host::start(false);
    let project = host.project();
    let opened = host
        .call(
            "open",
            serde_json::json!({"type":"open_session","cwd":project,"context":{"memory_write":"deny"}}),
        )
        .await;
    assert_eq!(opened["success"], false, "{opened}");
    assert!(
        opened["error"]
            .as_str()
            .is_some_and(|error| error.contains("invalid_session_context: ")),
        "{opened}"
    );
}

#[tokio::test]
async fn h11_h12_a_memory_denied_session_refuses_user_bash_and_keeps_it_on_new_session() {
    let mut host = Host::start(true);
    let project = host.project();
    let opened = host
        .call(
            "open",
            serde_json::json!({"type":"open_session","cwd":project,"context":{"memory_write":"deny"}}),
        )
        .await;
    assert_eq!(opened["success"], true, "{opened}");
    let session = opened["data"]["sessionId"]
        .as_str()
        .expect("routing handle")
        .to_owned();
    let refused = host
        .call(
            "bash",
            serde_json::json!({"type":"bash","sessionId":session,"command":"echo hi"}),
        )
        .await;
    assert_eq!(refused["success"], false, "{refused}");
    assert!(
        refused["error"]
            .as_str()
            .is_some_and(|error| error.contains("bash_excluded:")),
        "{refused}"
    );
    let replaced = host
        .call(
            "new",
            serde_json::json!({"type":"new_session","sessionId":session}),
        )
        .await;
    assert_eq!(replaced["success"], true, "{replaced}");
    let refused = host
        .call(
            "bash-after-new",
            serde_json::json!({"type":"bash","sessionId":session,"command":"echo hi"}),
        )
        .await;
    assert_eq!(refused["success"], false, "{refused}");
    assert!(
        refused["error"]
            .as_str()
            .is_some_and(|error| error.contains("bash_excluded:")),
        "{refused}"
    );
}
