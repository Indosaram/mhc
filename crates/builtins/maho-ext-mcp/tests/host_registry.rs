use maho_ext_mcp::{config_schema::*, connection::*, host_registry::*, log::McpLogger};
use std::sync::{Arc, Mutex};
#[tokio::test]
async fn sharing_preserves_the_connection_until_the_last_owner_detaches() {
    let root = tempfile::tempdir().unwrap();
    let registry = HostMcpRegistry::default();
    let first = registry.attach(
        "key",
        1,
        || {
            ServerConnection::new(
                "server",
                McpServerConfig {
                    enabled: Some(true),
                    ..Default::default()
                },
                None,
                Arc::new(Mutex::new(
                    McpLogger::new("server", root.path(), None).unwrap(),
                )),
            )
        },
        true,
    );
    let second = registry.attach(
        "key",
        2,
        || panic!("shared entry should avoid factory"),
        true,
    );
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(registry.size(), 1);
    registry.detach("key", 1).await.unwrap();
    assert_eq!(first.state(), ServerConnectionState::Idle);
    registry.detach("key", 2).await.unwrap();
    assert_eq!(first.state(), ServerConnectionState::Disabled);
    assert_eq!(registry.size(), 0);
}
#[tokio::test]
async fn duplicate_owner_attach_is_reference_counted() {
    let root = tempfile::tempdir().unwrap();
    let registry = HostMcpRegistry::default();
    registry.attach(
        "key",
        1,
        || {
            ServerConnection::new(
                "server",
                McpServerConfig::default(),
                None,
                Arc::new(Mutex::new(
                    McpLogger::new("server", root.path(), None).unwrap(),
                )),
            )
        },
        false,
    );
    registry.attach(
        "key",
        1,
        || panic!("owned entry should avoid factory"),
        false,
    );
    registry.detach("key", 1).await.unwrap();
    assert_eq!(registry.size(), 1);
    assert_eq!(registry.for_each_owner("key"), vec![1]);
    registry.detach("key", 1).await.unwrap();
    assert_eq!(registry.size(), 0);
    assert!(matches!(
        registry.detach("key", 1).await,
        Err(RegistryDetachError::Owner(HostMcpRegistryError {
            code: "unknown_owner",
            ..
        }))
    ));
}
async fn project_config(root: &std::path::Path, server: &str) -> McpServerConfig {
    let skill = root.join("SKILL.md");
    std::fs::write(
        &skill,
        format!("---\nname: fixture\nmcp:\n  {server}:\n    command: synthetic-command\n---\n"),
    )
    .unwrap();
    let declarations =
        maho_ext_mcp::skills::parse_skill_mcp_declarations(&[maho_ext_mcp::skills::SkillLike {
            name: "fixture".into(),
            file_path: skill,
            base_dir: root.into(),
            scope: Some("project".into()),
            ..Default::default()
        }]);
    maho_ext_mcp::project_skill_policy::prepare_project_skill_server(
        server,
        &declarations.servers[server],
        root,
        root,
        true,
        &Default::default(),
        None,
    )
    .await
    .unwrap()
    .config
    .unwrap()
}
// host-registry.ts invalidateIdentity (#3796): only connections admitted by that identity renew.
#[tokio::test]
async fn invalidate_identity_bumps_only_connections_of_that_identity() {
    let first_root = tempfile::tempdir().unwrap();
    let other_root = tempfile::tempdir().unwrap();
    let first_config = project_config(first_root.path(), "probe").await;
    let other_config = project_config(other_root.path(), "probe").await;
    let identity = maho_ext_mcp::project_skill_policy::get_project_mcp_authority(&first_config)
        .unwrap()
        .identity
        .clone();
    let registry = HostMcpRegistry::default();
    let logger = || {
        Arc::new(Mutex::new(
            McpLogger::new("probe", first_root.path(), None).unwrap(),
        ))
    };
    let first = registry.attach(
        "first",
        1,
        || ServerConnection::new("probe", first_config.clone(), None, logger()),
        false,
    );
    let other = registry.attach(
        "other",
        1,
        || ServerConnection::new("probe", other_config.clone(), None, logger()),
        false,
    );
    let plain = registry.attach(
        "plain",
        1,
        || {
            ServerConnection::new(
                "probe",
                McpServerConfig {
                    enabled: Some(true),
                    ..Default::default()
                },
                None,
                logger(),
            )
        },
        false,
    );
    assert_eq!(
        first.declaration_identity().as_deref(),
        Some(identity.as_str())
    );
    assert_ne!(
        other.declaration_identity().as_deref(),
        Some(identity.as_str())
    );
    assert_eq!(plain.declaration_identity(), None);
    registry.invalidate_identity(&identity).await.unwrap();
    assert_eq!(first.generation(), 1);
    assert_eq!(other.generation(), 0);
    assert_eq!(plain.generation(), 0);
    registry.dispose().await.unwrap();
}

fn connected_fixture(root: &std::path::Path, name: &str) -> Arc<ServerConnection> {
    ServerConnection::new(
        name,
        McpServerConfig {
            enabled: Some(true),
            transport: Some(Transport::Stdio),
            command: Some(crate::support::node()),
            args: Some(vec![
                crate::support::senpi("packages/coding-agent/test/mcp/fixtures/stdio-server.ts"),
                "--tools".into(),
                "1".into(),
            ]),
            connect_timeout_ms: Some(30000.0),
            ..Default::default()
        },
        None,
        Arc::new(Mutex::new(McpLogger::new(name, root, None).unwrap())),
    )
}

/// The (virtual) instant a connection is disabled, which its dispose does before it shuts the
/// transport down.
fn disabled_at(connection: &ServerConnection) -> tokio::task::JoinHandle<tokio::time::Instant> {
    let mut states = connection.on_state_change();
    tokio::spawn(async move {
        loop {
            if states.recv().await.unwrap().state == ServerConnectionState::Disabled {
                return tokio::time::Instant::now();
            }
        }
    })
}

// host-registry.ts `dispose`: owned and shared connections close together (`Promise.all`), so a
// quit waits for one transport shutdown grace, not one per group.
#[tokio::test]
async fn dispose_closes_owned_and_shared_connections_together() {
    let root = tempfile::tempdir().unwrap();
    let registry = HostMcpRegistry::default();
    let owned = registry.attach(
        "owned",
        1,
        || connected_fixture(root.path(), "owned"),
        false,
    );
    let physical = connected_fixture(root.path(), "shared");
    let shared = maho_ext_mcp::shared_connection::SharedMcpConnection::with_idle_timeout(
        physical.clone(),
        root.path().into(),
        "hash".into(),
        std::time::Duration::from_secs(5),
        std::time::Duration::from_secs(60),
    );
    let _lease = registry
        .attach_shared("shared", 1, || shared.clone())
        .unwrap();
    owned.connect().await.unwrap();
    physical.connect().await.unwrap();
    // Virtual time from here on: the transport shutdown grace advances the clock, nothing else does
    // between the two disables when they start together.
    tokio::time::pause();
    let (owned_disabled, shared_disabled) = (disabled_at(&owned), disabled_at(&physical));
    registry.dispose().await.unwrap();
    let (owned_disabled, shared_disabled) = (
        owned_disabled.await.unwrap(),
        shared_disabled.await.unwrap(),
    );
    let apart = owned_disabled.max(shared_disabled) - owned_disabled.min(shared_disabled);
    assert!(
        apart < std::time::Duration::from_millis(100),
        "one group waited for the other's shutdown grace: {apart:?}"
    );
}
