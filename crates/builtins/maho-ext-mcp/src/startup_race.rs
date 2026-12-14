use std::time::Duration;
pub async fn connect_and_refresh_mcp_catalog(
    entry: &mut crate::service_types::McpConnectionEntry,
    config: &crate::config_schema::McpServerConfig,
) -> Result<(), crate::errors::McpError> {
    let generation = entry.connection.generation();
    if entry.connection.state() == crate::connection_types::ServerConnectionState::Disabled {
        return Ok(());
    }
    if let Err(error) = entry.auth_plan.ensure_fresh().await {
        if !is_current_startup_attempt(&entry.connection, generation) {
            return Ok(());
        }
        return Err(
            crate::health::mark_mcp_connection_needs_auth(&entry.connection, &error)
                .unwrap_or(error),
        );
    }
    let client = match entry.connection.connect().await {
        Ok(client) => client,
        Err(error) => {
            if !is_current_startup_attempt(&entry.connection, generation) {
                return Ok(());
            }
            let _ = entry
                .logger
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .log("warning", &error.to_string(), None, None);
            return Ok(());
        }
    };
    if !is_current_startup_attempt(&entry.connection, generation) {
        return Ok(());
    }
    if entry.cache_refreshed_after_connect {
        return Ok(());
    }
    entry.cache_refreshed_after_connect = true;
    let result = crate::catalog_cache::collect_server_catalog_for_cache_in(
        &entry.connection,
        Duration::from_secs_f64(config.request_timeout_ms.unwrap_or(30000.0) / 1000.0),
        &entry.config_hash,
        entry.agent_dir.as_deref(),
    )
    .await;
    if !is_current_startup_attempt(&entry.connection, generation) {
        return Ok(());
    }
    match result {
        Ok(catalog) => {
            if let Some(agent_dir) = &entry.agent_dir
                && let Err(error) = crate::catalog_cache::write_mcp_cached_server(
                    agent_dir,
                    &entry.name,
                    catalog.clone(),
                )
            {
                let _ = entry
                    .logger
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .log(
                        "warning",
                        &format!("Failed to refresh MCP catalog cache: {error}"),
                        None,
                        None,
                    );
            }
            crate::resources::ensure_mcp_resource_subscriptions(
                client.clone(),
                &catalog.resources,
                Duration::from_secs_f64(config.request_timeout_ms.unwrap_or(30000.0) / 1000.0),
            )
            .await;
            entry.cached_catalog = Some(catalog);
        }
        Err(error) => {
            let _ = entry
                .logger
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .log(
                    "warning",
                    &format!("Failed to refresh MCP catalog cache: {error}"),
                    None,
                    None,
                );
        }
    }
    Ok(())
}
pub async fn prepare_mcp_authentication(
    entry: &std::sync::Arc<tokio::sync::Mutex<crate::service_types::McpConnectionEntry>>,
    is_current: Option<&(dyn Fn() -> bool + Send + Sync)>,
    credentials_current: Option<&(dyn Fn() -> bool + Send + Sync)>,
    on_credentials_changed: Option<
        &(dyn Fn() -> futures::future::BoxFuture<'static, ()> + Send + Sync),
    >,
) -> Result<bool, crate::errors::McpError> {
    if is_current.is_some_and(|check| !check()) {
        return Ok(false);
    }
    let (auth, connection, logger) = {
        let entry = entry.lock().await;
        (
            crate::auth::context::ServerAuthPlan {
                mode: entry.auth_plan.mode,
                provider: entry.auth_plan.provider.clone(),
                refresh: entry.auth_plan.refresh.clone(),
            },
            entry.connection.clone(),
            entry.logger.clone(),
        )
    };
    if let Err(error) = auth.ensure_fresh().await {
        if is_current.is_some_and(|check| !check())
            || connection.state() == crate::connection_types::ServerConnectionState::Disabled
        {
            return Ok(false);
        }
        if let Some(auth_error) = crate::health::mark_mcp_connection_needs_auth(&connection, &error)
        {
            let _ = logger
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .log("warning", &auth_error.message, None, None);
            return Ok(false);
        }
        return Err(error);
    }
    if is_current.is_some_and(|check| !check()) {
        return Ok(false);
    }
    if credentials_current.is_some_and(|check| !check()) {
        if let Some(changed) = on_credentials_changed {
            changed().await;
        }
        return Ok(false);
    }
    Ok(true)
}
pub fn is_current_startup_attempt(
    connection: &crate::connection::ServerConnection,
    generation: u64,
) -> bool {
    connection.state() != crate::connection_types::ServerConnectionState::Disabled
        && connection.generation() == generation
}
pub const MCP_STARTUP_RACE_MS: f64 = 250.0;
/// Startup-race connect that never holds the entry lock across network I/O.
// PERF-DIVERGENCE(senpi mcp startup-race.ts): upstream entries are plain objects, so a backgrounded
// connect blocks nobody; the port's entry is a tokio Mutex and the earlier deferred connect held it for
// the whole connect, stalling session_start registration (~5s on macOS). This snapshots what the
// connect needs, runs it unlocked, and writes the catalog back under a short lock. Same calls and results.
pub async fn connect_and_refresh_mcp_catalog_unlocked(
    handle: &std::sync::Arc<tokio::sync::Mutex<crate::service_types::McpConnectionEntry>>,
    config: &crate::config_schema::McpServerConfig,
) -> Result<(), crate::errors::McpError> {
    let (auth, connection, logger, agent_dir, name, config_hash) = {
        let entry = handle.lock().await;
        (
            crate::auth::context::ServerAuthPlan {
                mode: entry.auth_plan.mode,
                provider: entry.auth_plan.provider.clone(),
                refresh: entry.auth_plan.refresh.clone(),
            },
            entry.connection.clone(),
            entry.logger.clone(),
            entry.agent_dir.clone(),
            entry.name.clone(),
            entry.config_hash.clone(),
        )
    };
    let generation = connection.generation();
    if connection.state() == crate::connection_types::ServerConnectionState::Disabled {
        return Ok(());
    }
    if let Err(error) = auth.ensure_fresh().await {
        if !is_current_startup_attempt(&connection, generation) {
            return Ok(());
        }
        return Err(
            crate::health::mark_mcp_connection_needs_auth(&connection, &error).unwrap_or(error),
        );
    }
    let client = match connection.connect().await {
        Ok(client) => client,
        Err(error) => {
            if !is_current_startup_attempt(&connection, generation) {
                return Ok(());
            }
            let _ = logger
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .log("warning", &error.to_string(), None, None);
            return Ok(());
        }
    };
    {
        let mut entry = handle.lock().await;
        if !is_current_startup_attempt(&connection, generation) {
            return Ok(());
        }
        if entry.cache_refreshed_after_connect {
            return Ok(());
        }
        entry.cache_refreshed_after_connect = true;
    }
    let timeout = Duration::from_secs_f64(config.request_timeout_ms.unwrap_or(30000.0) / 1000.0);
    let result = crate::catalog_cache::collect_server_catalog_for_cache_in(
        &connection,
        timeout,
        &config_hash,
        agent_dir.as_deref(),
    )
    .await;
    if !is_current_startup_attempt(&connection, generation) {
        return Ok(());
    }
    match result {
        Ok(catalog) => {
            if let Some(agent_dir) = &agent_dir
                && let Err(error) =
                    crate::catalog_cache::write_mcp_cached_server(agent_dir, &name, catalog.clone())
            {
                let _ = logger
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .log(
                        "warning",
                        &format!("Failed to refresh MCP catalog cache: {error}"),
                        None,
                        None,
                    );
            }
            crate::resources::ensure_mcp_resource_subscriptions(
                client.clone(),
                &catalog.resources,
                timeout,
            )
            .await;
            if connection.state() != crate::connection_types::ServerConnectionState::Disabled
                && connection.generation() == generation
            {
                handle.lock().await.cached_catalog = Some(catalog);
            }
        }
        Err(error) => {
            let _ = logger
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .log(
                    "warning",
                    &format!("Failed to refresh MCP catalog cache: {error}"),
                    None,
                    None,
                );
        }
    }
    Ok(())
}
pub const MCP_STARTUP_TIMEOUT_ENV: &str = "SENPI_MCP_STARTUP_TIMEOUT_MS";
pub const MCP_ATTACH_SETTLE_TIMEOUT_MS: u64 = 5000;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpStartupRaceResult {
    Settled,
    Timeout,
}
#[derive(Default)]
pub struct McpDeferredAttach {
    pending: std::sync::Mutex<Vec<tokio::sync::watch::Receiver<bool>>>,
}
impl McpDeferredAttach {
    pub fn track(&self, settled: impl std::future::Future<Output = ()> + Send + 'static) {
        let (sender, receiver) = tokio::sync::watch::channel(false);
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(receiver);
        tokio::spawn(async move {
            settled.await;
            sender.send_replace(true);
        });
    }
    pub async fn wait(&self, timeout: Duration) -> McpStartupRaceResult {
        let pending = {
            let mut pending = self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.retain(|receiver| !*receiver.borrow());
            pending.clone()
        };
        if pending.is_empty() {
            return McpStartupRaceResult::Settled;
        }
        let settle = async move {
            for mut receiver in pending {
                while !*receiver.borrow() {
                    if receiver.changed().await.is_err() {
                        break;
                    }
                }
            }
        };
        match tokio::time::timeout(timeout, settle).await {
            Ok(()) => McpStartupRaceResult::Settled,
            Err(_) => McpStartupRaceResult::Timeout,
        }
    }
    pub fn clear(&self) {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
}
/// Session-shutdown cancel for the background catalog refreshes and late registrations. Each holds
/// the service lock across a server round trip, and the shutdown's dispose queued behind that lock,
/// so a `/new` right after a late connect waited for the whole refresh. Upstream disposes without
/// waiting for them (its service has no lock); the shutdown cancels them before it takes the lock.
#[derive(Clone)]
pub struct McpBackgroundCancel(std::sync::Arc<tokio::sync::watch::Sender<u64>>);
impl Default for McpBackgroundCancel {
    fn default() -> Self {
        Self(std::sync::Arc::new(tokio::sync::watch::channel(0).0))
    }
}
impl McpBackgroundCancel {
    /// Cancels every `cancellable` future created before this call.
    pub fn cancel_all(&self) {
        self.0.send_modify(|generation| *generation += 1);
    }
    /// A token cancelled by every later `cancel_all`. Take it where the work starts (a connect
    /// task's spawn), so work that only reaches its cancellable step after a shutdown is cancelled.
    pub fn token(&self) -> McpCancelToken {
        McpCancelToken(self.0.subscribe())
    }
    /// `work` under a token taken now.
    pub fn cancellable<F: std::future::Future>(
        &self,
        work: F,
    ) -> impl std::future::Future<Output = Option<F::Output>> + use<F> {
        self.token().cancellable(work)
    }
}
/// The generation a background task started in; see [`McpBackgroundCancel::token`].
#[derive(Clone)]
pub struct McpCancelToken(tokio::sync::watch::Receiver<u64>);
impl McpCancelToken {
    /// `work`, or `None` when a `cancel_all` after this token was taken runs first.
    pub fn cancellable<F: std::future::Future>(
        &self,
        work: F,
    ) -> impl std::future::Future<Output = Option<F::Output>> + use<F> {
        let mut generation = self.0.clone();
        async move {
            tokio::select! {
                biased;
                _ = generation.changed() => None,
                output = work => Some(output),
            }
        }
    }
}
pub fn resolve_mcp_startup_timeout_ms(configured: Option<f64>, environment: Option<&str>) -> f64 {
    if let Some(raw) = environment.map(str::trim).filter(|raw| !raw.is_empty()) {
        let parsed = if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
            u64::from_str_radix(hex, 16).ok().map(|value| value as f64)
        } else if let Some(binary) = raw.strip_prefix("0b").or_else(|| raw.strip_prefix("0B")) {
            u64::from_str_radix(binary, 2)
                .ok()
                .map(|value| value as f64)
        } else if let Some(octal) = raw.strip_prefix("0o").or_else(|| raw.strip_prefix("0O")) {
            u64::from_str_radix(octal, 8).ok().map(|value| value as f64)
        } else {
            raw.parse::<f64>().ok()
        };
        if let Some(value) = parsed.filter(|value| value.is_finite() && *value >= 0.0) {
            return value;
        }
    }
    configured.unwrap_or(MCP_STARTUP_RACE_MS)
}
pub async fn wait_for_mcp_startup_race<T, E>(
    connect: impl std::future::Future<Output = Result<T, E>>,
    deadline: Duration,
) -> Result<McpStartupRaceResult, E> {
    tokio::select! {
        result=connect=>result.map(|_|McpStartupRaceResult::Settled),
        ()=tokio::time::sleep(deadline)=>Ok(McpStartupRaceResult::Timeout),
    }
}
pub fn should_race_mcp_startup(lifecycle: crate::config_schema::Lifecycle) -> bool {
    matches!(
        lifecycle,
        crate::config_schema::Lifecycle::Eager | crate::config_schema::Lifecycle::KeepAlive
    )
}
