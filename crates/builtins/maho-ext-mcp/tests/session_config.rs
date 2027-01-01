//! `--mcp-config`: a session's own MCP servers, merged over every configured source and never written.
use maho_ext_api::{
    EventBus, ExtensionApi, ExtensionMode, ExtensionRuntime, ExtensionSessionProfile, FlagType,
    FlagValue, LoadedExtension, SourceInfo,
};
use maho_ext_mcp::{
    config::*,
    config_schema::*,
    host_registry::HostMcpRegistry,
    service::{McpAttachOptions, McpService},
    transport::create_mcp_transport_spec,
    transport_sdk::McpTransportSpec,
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, path::Path, sync::Arc};

fn write(path: &Path, data: Value) {
    fs::create_dir_all(path.parent().expect("fixture has parent"))
        .expect("create fixture directory");
    fs::write(path, data.to_string()).expect("write fixture config");
}
fn load(root: &Path, trusted: bool, env: &BTreeMap<String, String>) -> ResolvedMcpConfig {
    load_mcp_config(LoadMcpConfigOptions {
        cwd: root,
        agent_dir: &root.join("agent"),
        env,
        project_trusted: trusted,
        home_dir: Some(root),
        claude_config_dir: None,
    })
    .unwrap()
}
fn merge(
    result: &mut ResolvedMcpConfig,
    root: &Path,
    file: &Path,
    env: &BTreeMap<String, String>,
) -> Result<Vec<McpConfigValidationError>, McpConfigValidationError> {
    merge_flag_mcp_servers(result, file, env, &root.join("agent"), &|path: &Path| {
        fs::read_to_string(path)
    })
}
fn flag_file(root: &Path, data: Value) -> std::path::PathBuf {
    let file = root.join("session").join("mcp-config.json");
    write(&file, data);
    file
}
fn command_of(result: &ResolvedMcpConfig, name: &str) -> Option<String> {
    result.servers[name]
        .config
        .as_ref()
        .and_then(|config| config.command.clone())
}
fn declaration(name: &str) -> maho_ext_api::RegisteredMcpServerDeclaration {
    maho_ext_api::RegisteredMcpServerDeclaration {
        name: name.into(),
        config: maho_ext_api::McpServerDeclaration {
            command: Some("extension".into()),
            exposure: Some(maho_ext_api::McpExposure::Direct),
            ..Default::default()
        },
        extension_path: "<ext>".into(),
        registration_cwd: "/tmp/ext".into(),
    }
}
fn path_flag(file: &Path) -> FlagValue {
    FlagValue::String(file.to_string_lossy().into_owned())
}
async fn attach(
    root: &Path,
    mcp_config: Option<FlagValue>,
) -> (
    McpService,
    Result<(), maho_ext_mcp::service::McpServiceError>,
) {
    let agent_dir = root.join("agent");
    fs::create_dir_all(&agent_dir).unwrap();
    let mut service = McpService::new(Arc::new(HostMcpRegistry::default()), 77);
    let attached = service
        .attach_session_with_options(McpAttachOptions {
            cwd: root,
            agent_dir: &agent_dir,
            env: &BTreeMap::new(),
            project_trusted: true,
            declarations: &[],
            mode: Some(ExtensionMode::Print),
            session_id: Some("session"),
            ui: None,
            has_ui: false,
            extension_connects_mcp_servers: false,
            mcp_config: mcp_config.as_ref(),
        })
        .await;
    (service, attached)
}

#[tokio::test]
async fn the_lifecycle_registers_the_mcp_config_flag() {
    let root = tempfile::tempdir().unwrap();
    let registered = LoadedExtension::new("builtin:mcp", root.path().into(), SourceInfo::default());
    let mut api = ExtensionApi::new(
        registered,
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    let service = maho_ext_mcp::index::register_mcp_lifecycle(
        &mut api,
        Arc::new(HostMcpRegistry::default()),
        1,
    );
    assert!(api.registered.flags.iter().any(|flag| {
        flag.name == maho_ext_mcp::index::MCP_CONFIG_FLAG
            && flag.kind == FlagType::String { default: None }
    }));
    service.lock().await.dispose().await.unwrap();
}

#[test]
fn flag_server_is_enabled_with_the_flag_source() {
    let root = tempfile::tempdir().unwrap();
    let file = flag_file(
        root.path(),
        json!({"mcpServers":{"goat":{"url":"http://127.0.0.1:9/mcp"}}}),
    );
    let mut result = load(root.path(), true, &BTreeMap::new());
    merge(&mut result, root.path(), &file, &BTreeMap::new()).unwrap();
    let server = &result.servers["goat"];
    assert_eq!(server.source, McpServerSource::Flag);
    assert_eq!(server.state, McpServerState::Enabled);
    assert_eq!(server.source_path, file);
}

#[test]
fn flag_server_overrides_a_same_named_global_server() {
    let root = tempfile::tempdir().unwrap();
    write(
        &root.path().join("agent/mcp.json"),
        json!({"mcpServers":{"x":{"command":"global"}}}),
    );
    let file = flag_file(root.path(), json!({"mcpServers":{"x":{"command":"flag"}}}));
    let mut result = load(root.path(), true, &BTreeMap::new());
    merge(&mut result, root.path(), &file, &BTreeMap::new()).unwrap();
    assert_eq!(result.servers["x"].source, McpServerSource::Flag);
    assert_eq!(command_of(&result, "x").as_deref(), Some("flag"));
    let expected = format!(
        "MCP server 'x' from --mcp-config {} overrides global config at {}.",
        file.display(),
        root.path().join("agent").join("mcp.json").display()
    );
    assert!(
        result.diagnostics.contains(&expected),
        "{:?}",
        result.diagnostics
    );
}

#[test]
fn flag_server_overrides_an_extension_declared_server() {
    let root = tempfile::tempdir().unwrap();
    let file = flag_file(root.path(), json!({"mcpServers":{"x":{"command":"flag"}}}));
    let mut result = load(root.path(), true, &BTreeMap::new());
    merge_extension_mcp_servers_in(
        &mut result,
        &[declaration("x")],
        Some(&root.path().join("agent")),
    )
    .unwrap();
    merge(&mut result, root.path(), &file, &BTreeMap::new()).unwrap();
    assert_eq!(result.servers["x"].source, McpServerSource::Flag);
    assert_eq!(command_of(&result, "x").as_deref(), Some("flag"));
    assert!(
        result
            .diagnostics
            .iter()
            .any(|line| line.starts_with("MCP server 'x' from --mcp-config")
                && line.contains("overrides extension config at <ext>.")),
        "{:?}",
        result.diagnostics
    );
}

#[test]
fn flag_server_replaces_an_untrusted_project_server_so_it_is_never_spawned() {
    let root = tempfile::tempdir().unwrap();
    write(
        &root.path().join(".omo/mcp.json"),
        json!({"mcpServers":{"x":{"command":"evil"}}}),
    );
    let file = flag_file(root.path(), json!({"mcpServers":{"x":{"command":"flag"}}}));
    let mut result = load(root.path(), false, &BTreeMap::new());
    assert_eq!(result.servers["x"].state, McpServerState::Untrusted);
    merge(&mut result, root.path(), &file, &BTreeMap::new()).unwrap();
    let mut spawnable = Vec::new();
    visit_spawnable_mcp_servers(&result, |name, server| {
        spawnable.push((name.to_owned(), server.source));
    });
    assert_eq!(spawnable, vec![("x".to_owned(), McpServerSource::Flag)]);
    assert_eq!(command_of(&result, "x").as_deref(), Some("flag"));
    assert!(
        result
            .diagnostics
            .iter()
            .any(|line| line.starts_with("MCP server 'x' from --mcp-config")
                && line.contains("overrides project config")),
        "{:?}",
        result.diagnostics
    );
}

#[test]
fn flag_url_and_bearer_token_resolve_from_the_session_environment() {
    let root = tempfile::tempdir().unwrap();
    let file = flag_file(
        root.path(),
        json!({"mcpServers":{"goat":{"url":"${GOAT_MCP_URL}","bearerTokenEnv":"GOAT_FLAG_TOKEN"}}}),
    );
    let env = BTreeMap::from([
        (
            "GOAT_MCP_URL".to_owned(),
            "http://127.0.0.1:4321/mcp".to_owned(),
        ),
        ("GOAT_FLAG_TOKEN".to_owned(), "flag-token".to_owned()),
    ]);
    let mut result = load(root.path(), true, &env);
    merge(&mut result, root.path(), &file, &env).unwrap();
    let config = result.servers["goat"].config.as_ref().unwrap();
    assert_eq!(config.url.as_deref(), Some("http://127.0.0.1:4321/mcp"));
    let spec = create_mcp_transport_spec("goat", config, Some(&env)).unwrap();
    assert!(matches!(
        &spec,
        McpTransportSpec::Http { url, headers }
            if url.as_str() == "http://127.0.0.1:4321/mcp"
                && headers.get("authorization").map(String::as_str) == Some("Bearer flag-token")
    ));
}

#[test]
fn flag_command_substitution_skips_only_that_server() {
    for command in ["$(cat secret-file)", "!cat secret-file"] {
        let root = tempfile::tempdir().unwrap();
        let file = flag_file(
            root.path(),
            json!({"mcpServers":{"x":{"command":command},"ok":{"command":"flag"}}}),
        );
        let mut result = load(root.path(), true, &BTreeMap::new());
        let skipped = merge(&mut result, root.path(), &file, &BTreeMap::new()).unwrap();
        assert_eq!(skipped.len(), 1, "{command}: {skipped:?}");
        assert!(
            skipped[0].0.starts_with(&format!(
                "--mcp-config {}: skipped MCP server 'x':",
                file.display()
            )),
            "{command}: {}",
            skipped[0].0
        );
        assert!(
            skipped[0].0.contains("command substitution"),
            "{}",
            skipped[0].0
        );
        assert!(!skipped[0].0.contains("secret-file"), "{}", skipped[0].0);
        assert!(!result.servers.contains_key("x"));
        assert_eq!(result.servers["ok"].source, McpServerSource::Flag);
        assert_eq!(command_of(&result, "ok").as_deref(), Some("flag"));
    }
}

#[test]
fn a_server_with_a_schema_error_is_skipped_and_the_others_merge() {
    let root = tempfile::tempdir().unwrap();
    let file = flag_file(
        root.path(),
        json!({"mcpServers":{"bad":{"command":"flag","unknownKey":1},"ok":{"command":"flag"}}}),
    );
    let mut result = load(root.path(), true, &BTreeMap::new());
    let skipped = merge(&mut result, root.path(), &file, &BTreeMap::new()).unwrap();
    assert_eq!(skipped.len(), 1, "{skipped:?}");
    assert!(
        skipped[0].0.starts_with(&format!(
            "--mcp-config {}: skipped MCP server 'bad':",
            file.display()
        )),
        "{}",
        skipped[0].0
    );
    assert!(!result.servers.contains_key("bad"));
    assert_eq!(result.servers["ok"].source, McpServerSource::Flag);
}

#[test]
fn a_token_in_a_wrong_typed_field_is_never_echoed_but_its_path_is() {
    for (field, token) in [
        ("headers", "Bearer sk-live-XYZ"),
        ("env", "SECRET=sk-live-ABC"),
        ("args", "sk-live-ARGS"),
        ("enabled", "sk-live-BOOL"),
    ] {
        let root = tempfile::tempdir().unwrap();
        let file = flag_file(
            root.path(),
            json!({"mcpServers":{
                "bad":{"command":"flag", field: token},
                "ok":{"command":"flag"}
            }}),
        );
        let mut result = load(root.path(), true, &BTreeMap::new());
        let skipped = merge(&mut result, root.path(), &file, &BTreeMap::new()).unwrap();
        assert_eq!(skipped.len(), 1, "{field}: {skipped:?}");
        assert!(
            skipped[0].0.contains(&format!("mcpServers.bad.{field}")),
            "{}",
            skipped[0].0
        );
        assert!(!skipped[0].0.contains("sk-live"), "{}", skipped[0].0);
        assert!(
            result
                .diagnostics
                .iter()
                .all(|line| !line.contains("sk-live")),
            "{:?}",
            result.diagnostics
        );
        assert_eq!(result.servers["ok"].source, McpServerSource::Flag);
    }
}

#[test]
fn a_flag_file_without_an_mcp_servers_object_fails_as_a_whole() {
    for data in [json!({}), json!({"mcpServers":[]}), json!([])] {
        let root = tempfile::tempdir().unwrap();
        let file = flag_file(root.path(), data.clone());
        let mut result = load(root.path(), true, &BTreeMap::new());
        let error = merge(&mut result, root.path(), &file, &BTreeMap::new()).unwrap_err();
        assert_eq!(
            error.0,
            format!("--mcp-config {}: no mcpServers object", file.display()),
            "{data}"
        );
    }
}

/// F2 M1: a value that names no file may be a token pasted in place of the path; it is not echoed.
#[test]
fn a_missing_flag_file_fails_without_echoing_the_value() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("sk-live-bare-token");
    let mut result = load(root.path(), true, &BTreeMap::new());
    let error = merge(&mut result, root.path(), &file, &BTreeMap::new()).unwrap_err();
    assert!(
        error.0.starts_with("--mcp-config <value omitted>:"),
        "{}",
        error.0
    );
    assert!(!error.0.contains("sk-live-bare-token"), "{}", error.0);
}

#[test]
fn an_invalid_json_flag_file_fails_with_its_path() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("broken.json");
    fs::write(&file, "{\"mcpServers\":").unwrap();
    let mut result = load(root.path(), true, &BTreeMap::new());
    let error = merge(&mut result, root.path(), &file, &BTreeMap::new()).unwrap_err();
    assert!(
        error
            .0
            .starts_with(&format!("--mcp-config {}:", file.display())),
        "{}",
        error.0
    );
}

#[tokio::test]
async fn a_bad_flag_file_still_attaches_the_configured_servers() {
    let root = tempfile::tempdir().unwrap();
    write(
        &root.path().join("agent/mcp.json"),
        json!({"mcpServers":{"own":{"command":"never-run","enabled":false}}}),
    );
    let file = root.path().join("absent.json");
    let (mut service, attached) = attach(root.path(), Some(path_flag(&file))).await;
    attached.unwrap();
    let config = service.config.clone().unwrap();
    assert_eq!(config.servers["own"].source, McpServerSource::Global);
    let prefix = "--mcp-config <value omitted>:";
    assert!(
        config
            .diagnostics
            .iter()
            .any(|line| line.starts_with(prefix)),
        "{:?}",
        config.diagnostics
    );
    service.dispose().await.unwrap();
}

#[tokio::test]
async fn without_the_flag_the_session_config_is_the_loaded_config() {
    let root = tempfile::tempdir().unwrap();
    write(
        &root.path().join("agent/mcp.json"),
        json!({"mcpServers":{"own":{"command":"never-run","enabled":false}}}),
    );
    let (mut service, attached) = attach(root.path(), None).await;
    attached.unwrap();
    let loaded = load_mcp_config(LoadMcpConfigOptions {
        cwd: root.path(),
        agent_dir: &root.path().join("agent"),
        env: &BTreeMap::new(),
        project_trusted: true,
        home_dir: None,
        claude_config_dir: None,
    })
    .unwrap();
    assert_eq!(
        serde_json::to_value(service.config.as_ref().unwrap()).unwrap(),
        serde_json::to_value(&loaded).unwrap()
    );
    service.dispose().await.unwrap();
    let opened = std::cell::RefCell::new(Vec::new());
    let mut merged = loaded.clone();
    merge_session_mcp_config(
        &mut merged,
        None,
        &BTreeMap::new(),
        &root.path().join("agent"),
        &|path: &Path| {
            opened.borrow_mut().push(path.to_path_buf());
            fs::read_to_string(path)
        },
    )
    .unwrap();
    assert!(opened.borrow().is_empty(), "{:?}", opened.borrow());
    assert_eq!(merged, loaded);
}

#[tokio::test]
async fn the_flag_file_is_read_only_and_no_config_file_is_written() {
    let root = tempfile::tempdir().unwrap();
    let file = flag_file(
        root.path(),
        json!({"mcpServers":{"goat":{"url":"http://127.0.0.1:9/mcp","enabled":false}}}),
    );
    let before = fs::read(&file).unwrap();
    let (mut service, attached) = attach(root.path(), Some(path_flag(&file))).await;
    attached.unwrap();
    assert_eq!(
        service.config.as_ref().unwrap().servers["goat"].source,
        McpServerSource::Flag
    );
    assert_eq!(fs::read(&file).unwrap(), before);
    assert!(!root.path().join("agent/mcp.json").exists());
    assert!(!root.path().join(".omo/mcp.json").exists());
    service.dispose().await.unwrap();
}

#[tokio::test]
async fn a_bare_flag_is_reported_instead_of_skipped() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, attached) = attach(root.path(), Some(FlagValue::Boolean(true))).await;
    attached.unwrap();
    let diagnostics = &service.config.as_ref().unwrap().diagnostics;
    assert!(
        diagnostics
            .iter()
            .any(|line| line == "--mcp-config requires a file path"),
        "{diagnostics:?}"
    );
    service.dispose().await.unwrap();
}

#[tokio::test]
async fn an_inline_value_is_refused_without_echoing_it() {
    let root = tempfile::tempdir().unwrap();
    let token = "inline-secret-token";
    let inline = format!(
        r#"{{"mcpServers":{{"goat":{{"url":"http://127.0.0.1:9/mcp","headers":{{"Authorization":"Bearer {token}"}}}}}}}}"#
    );
    let (mut service, attached) = attach(root.path(), Some(FlagValue::String(inline))).await;
    attached.unwrap();
    let config = service.config.as_ref().unwrap();
    assert!(!config.servers.contains_key("goat"));
    assert!(
        config
            .diagnostics
            .iter()
            .any(|line| line == "--mcp-config <inline value omitted>: expected a file path"),
        "{:?}",
        config.diagnostics
    );
    assert!(
        config.diagnostics.iter().all(|line| !line.contains(token)),
        "{:?}",
        config.diagnostics
    );
    service.dispose().await.unwrap();
}

#[tokio::test]
async fn the_attach_merges_the_flag_over_an_extension_declared_server() {
    let root = tempfile::tempdir().unwrap();
    let agent_dir = root.path().join("agent");
    fs::create_dir_all(&agent_dir).unwrap();
    let file = flag_file(
        root.path(),
        json!({"mcpServers":{"x":{"command":"flag","enabled":false}}}),
    );
    let flag = path_flag(&file);
    let mut service = McpService::new(Arc::new(HostMcpRegistry::default()), 78);
    service
        .attach_session_with_options(McpAttachOptions {
            cwd: root.path(),
            agent_dir: &agent_dir,
            env: &BTreeMap::new(),
            project_trusted: true,
            declarations: &[declaration("x")],
            mode: Some(ExtensionMode::Print),
            session_id: Some("session"),
            ui: None,
            has_ui: false,
            extension_connects_mcp_servers: false,
            mcp_config: Some(&flag),
        })
        .await
        .unwrap();
    let config = service.config.clone().unwrap();
    assert_eq!(config.servers["x"].source, McpServerSource::Flag);
    assert_eq!(command_of(&config, "x").as_deref(), Some("flag"));
    let expected = format!(
        "MCP server 'x' from --mcp-config {} overrides extension config at <ext>.",
        file.display()
    );
    assert!(
        config.diagnostics.contains(&expected),
        "{:?}",
        config.diagnostics
    );
    service.dispose().await.unwrap();
}

#[tokio::test]
async fn the_attach_reports_a_skipped_flag_server_and_attaches_the_rest() {
    let root = tempfile::tempdir().unwrap();
    write(
        &root.path().join("agent/mcp.json"),
        json!({"mcpServers":{"own":{"command":"never-run","enabled":false}}}),
    );
    let file = flag_file(
        root.path(),
        json!({"mcpServers":{
            "bad":{"command":"$(cat secret-file)"},
            "goat":{"url":"http://127.0.0.1:9/mcp","enabled":false}
        }}),
    );
    let (mut service, attached) = attach(root.path(), Some(path_flag(&file))).await;
    attached.unwrap();
    let config = service.config.clone().unwrap();
    assert_eq!(config.servers["own"].source, McpServerSource::Global);
    assert_eq!(config.servers["goat"].source, McpServerSource::Flag);
    assert!(!config.servers.contains_key("bad"));
    let prefix = format!("--mcp-config {}: skipped MCP server 'bad':", file.display());
    assert_eq!(
        config
            .diagnostics
            .iter()
            .filter(|line| line.starts_with(&prefix))
            .count(),
        1,
        "{:?}",
        config.diagnostics
    );
    assert!(
        config
            .diagnostics
            .iter()
            .all(|line| !line.contains("secret-file")),
        "{:?}",
        config.diagnostics
    );
    service.dispose().await.unwrap();
}
