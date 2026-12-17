use crate::config_schema::*;
use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, path::Path};

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct McpConfigValidationError(pub String);
pub fn validate_raw(mut raw: Value) -> Result<RawConfig, McpConfigValidationError> {
    validate_schema_value(&raw, "$")?;
    // Reference objects leave their slots before typed parsing; each server carries them in `references`.
    let mut references = BTreeMap::new();
    if let Some(servers) = raw.get_mut("mcpServers").and_then(Value::as_object_mut) {
        for (name, server) in servers.iter_mut() {
            references.insert(
                name.clone(),
                crate::config_references::extract_mcp_references(server),
            );
        }
    }
    let mut config: RawConfig = serde_path_to_error::deserialize(raw).map_err(|e| {
        let path = e.path().to_string();
        let message = value_free_serde_reason(&e.inner().to_string());
        McpConfigValidationError(format!(
            "Invalid MCP config at {}: {message}",
            if path == "." { "$" } else { &path }
        ))
    })?;
    for (name, server) in config
        .mcp_servers
        .iter_mut()
        .flat_map(|servers| servers.iter_mut())
    {
        if let Some(found) = references.remove(name) {
            server.references = found;
        }
    }
    if let Some(error) = get_server_endpoint_validation_error(&config) {
        return Err(McpConfigValidationError(format!(
            "Invalid MCP config at {error}"
        )));
    }
    if let Some(settings) = &config.settings {
        if settings
            .import_configs
            .as_ref()
            .is_some_and(|items| items.iter().any(|s| s != "claude"))
        {
            return Err(McpConfigValidationError(
                "Invalid MCP config at settings.importConfigs".into(),
            ));
        }
        if matches!(&settings.native_tool_search, Some(NativeToolSearch::Auto(s)) if s != "auto") {
            return Err(McpConfigValidationError(
                "Invalid MCP config at settings.nativeToolSearch".into(),
            ));
        }
    }
    for (name, server) in config.mcp_servers.iter().flat_map(|m| m.iter()) {
        if matches!(server.auth, Some(Auth::Disabled(true))) {
            return Err(McpConfigValidationError(format!(
                "Invalid MCP config at mcpServers.{name}.auth"
            )));
        }
    }
    Ok(config)
}
/// DIVERGENCE: a serde message quotes the rejected value (`invalid type: string "Bearer sk-...",
/// expected a map`), so a token put in a wrong-typed field would reach the UI and diagnostics. Only
/// the expected kind is kept, the part after the value; a message without one becomes a fixed text.
fn value_free_serde_reason(message: &str) -> String {
    if message.contains("expected a sequence") {
        return "Expected array".into();
    }
    if let Some(index) = message.rfind(", expected ") {
        return message[index + 2..].to_owned();
    }
    if message.starts_with("missing field `")
        || message.starts_with("data did not match any variant")
    {
        return message.to_owned();
    }
    "invalid value".into()
}
fn schema_error(path: &str, message: &str) -> McpConfigValidationError {
    McpConfigValidationError(format!("Invalid MCP config at {path}: {message}"))
}
fn validate_schema_value(raw: &Value, path: &str) -> Result<(), McpConfigValidationError> {
    let object = raw
        .as_object()
        .ok_or_else(|| schema_error(path, "must be object"))?;
    for name in object.keys() {
        if !["mcpServers", "settings"].contains(&name.as_str()) {
            return Err(schema_error(name, "schema is false"));
        }
    }
    for name in ["settings", "mcpServers"] {
        let Some(value) = object.get(name) else {
            continue;
        };
        match name {
            "mcpServers" => {
                let servers = value
                    .as_object()
                    .ok_or_else(|| schema_error("mcpServers", "must be object"))?;
                for (name, server) in servers {
                    let path = format!("mcpServers.{name}");
                    let server = server
                        .as_object()
                        .ok_or_else(|| schema_error(&path, "must be object"))?;
                    for name in server.keys() {
                        if ![
                            "type",
                            "command",
                            "args",
                            "cwd",
                            "env",
                            "url",
                            "headers",
                            "bearerTokenEnv",
                            "auth",
                            "oauth",
                            "enabled",
                            "lifecycle",
                            "connectTimeoutMs",
                            "requestTimeoutMs",
                            "startupTimeoutMs",
                            "idleTimeoutMin",
                            "exposure",
                            "directTools",
                            "includeTools",
                            "excludeTools",
                            "logLevel",
                        ]
                        .contains(&name.as_str())
                        {
                            return Err(schema_error(&format!("{path}.{name}"), "schema is false"));
                        }
                    }
                    for field in [
                        "type",
                        "url",
                        "command",
                        "args",
                        "env",
                        "cwd",
                        "headers",
                        "auth",
                        "bearerTokenEnv",
                        "oauth",
                        "enabled",
                        "lifecycle",
                        "idleTimeoutMin",
                        "requestTimeoutMs",
                        "connectTimeoutMs",
                        "startupTimeoutMs",
                        "includeTools",
                        "excludeTools",
                        "directTools",
                        "exposure",
                        "logLevel",
                    ] {
                        let Some(value) = server.get(field) else {
                            continue;
                        };
                        let path = format!("{path}.{field}");
                        match field {
                            "command" | "cwd" | "url" | "bearerTokenEnv" => {
                                check_type(value, &path, "string")?
                            }
                            "enabled" => check_type(value, &path, "boolean")?,
                            "connectTimeoutMs" | "requestTimeoutMs" | "startupTimeoutMs"
                            | "idleTimeoutMin" => check_type(value, &path, "number")?,
                            "includeTools" | "excludeTools" => check_strings(value, &path)?,
                            // `args[]`, `env.*` and `headers.*` admit a configuration reference object (ConfigValueSchema).
                            "args" => {
                                let array = value
                                    .as_array()
                                    .ok_or_else(|| schema_error(&path, "Expected array"))?;
                                for (index, value) in array.iter().enumerate() {
                                    check_config_value(value, &format!("{path}.{index}"))?;
                                }
                            }
                            "env" | "headers" => {
                                let map = value
                                    .as_object()
                                    .ok_or_else(|| schema_error(&path, "must be object"))?;
                                for (name, value) in map {
                                    check_config_value(value, &format!("{path}.{name}"))?;
                                }
                            }
                            "type" => check_literals(value, &path, &["stdio", "http", "sse"])?,
                            "lifecycle" => {
                                check_literals(value, &path, &["lazy", "eager", "keep-alive"])?
                            }
                            "exposure" => check_literals(
                                value,
                                &path,
                                &["auto", "direct", "search", "proxy"],
                            )?,
                            "logLevel" => check_literals(
                                value,
                                &path,
                                &[
                                    "debug",
                                    "info",
                                    "notice",
                                    "warning",
                                    "error",
                                    "critical",
                                    "alert",
                                    "emergency",
                                ],
                            )?,
                            "auth" if value != &Value::Bool(false) => {
                                check_literals(value, &path, &["bearer", "oauth"])?
                            }
                            "directTools"
                                if value.as_array().is_none_or(|array| {
                                    array.iter().any(|value| !value.is_string())
                                }) =>
                            {
                                check_type(value, &path, "boolean")?
                            }
                            "oauth" => {
                                let oauth = value
                                    .as_object()
                                    .ok_or_else(|| schema_error(&path, "must be object"))?;
                                for name in oauth.keys() {
                                    if ![
                                        "clientId",
                                        "callbackPort",
                                        "scopes",
                                        "clientMetadataUrl",
                                        "flow",
                                    ]
                                    .contains(&name.as_str())
                                    {
                                        return Err(schema_error(
                                            &format!("{path}.{name}"),
                                            "schema is false",
                                        ));
                                    }
                                }
                                for name in [
                                    "clientId",
                                    "callbackPort",
                                    "scopes",
                                    "clientMetadataUrl",
                                    "flow",
                                ] {
                                    let Some(value) = oauth.get(name) else {
                                        continue;
                                    };
                                    let path = format!("{path}.{name}");
                                    match name {
                                        "clientId" | "clientMetadataUrl" => {
                                            check_type(value, &path, "string")?
                                        }
                                        "scopes" => check_strings(value, &path)?,
                                        "flow" => check_literals(
                                            value,
                                            &path,
                                            &["code", "client_credentials"],
                                        )?,
                                        "callbackPort" => {
                                            check_type(value, &path, "integer")?;
                                            let number = value.as_f64().unwrap_or(0.0);
                                            if number < 0.0 {
                                                return Err(schema_error(&path, "must be >= 0"));
                                            }
                                            if number > 65535.0 {
                                                return Err(schema_error(
                                                    &path,
                                                    "must be <= 65535",
                                                ));
                                            }
                                        }
                                        _ => (),
                                    }
                                }
                            }
                            _ => (),
                        }
                    }
                }
            }
            "settings" => {
                let settings = value
                    .as_object()
                    .ok_or_else(|| schema_error("settings", "must be object"))?;
                for name in settings.keys() {
                    if ![
                        "toolPrefix",
                        "searchThreshold",
                        "outputGuard",
                        "importConfigs",
                        "oauthCallbackUrl",
                        "stubSwap",
                        "nativeToolSearch",
                    ]
                    .contains(&name.as_str())
                    {
                        return Err(schema_error(&format!("settings.{name}"), "schema is false"));
                    }
                }
                for field in [
                    "toolPrefix",
                    "searchThreshold",
                    "outputGuard",
                    "importConfigs",
                    "oauthCallbackUrl",
                    "stubSwap",
                    "nativeToolSearch",
                ] {
                    let Some(value) = settings.get(field) else {
                        continue;
                    };
                    let path = format!("settings.{field}");
                    match field {
                        "toolPrefix" | "oauthCallbackUrl" => check_type(value, &path, "string")?,
                        "searchThreshold" => check_type(value, &path, "number")?,
                        "stubSwap" => check_type(value, &path, "boolean")?,
                        "nativeToolSearch"
                            if value != &Value::String("auto".into()) && !value.is_boolean() =>
                        {
                            return Err(schema_error(
                                &path,
                                if value.is_string() {
                                    "must be equal to constant"
                                } else {
                                    "must be string"
                                },
                            ));
                        }
                        "importConfigs" => {
                            let array = value
                                .as_array()
                                .ok_or_else(|| schema_error(&path, "Expected array"))?;
                            for (index, value) in array.iter().enumerate() {
                                let path = format!("{path}.{index}");
                                check_type(value, &path, "string")?;
                                if value != &Value::String("claude".into()) {
                                    return Err(schema_error(&path, "must be equal to constant"));
                                }
                            }
                        }
                        "outputGuard" => {
                            let guard = value
                                .as_object()
                                .ok_or_else(|| schema_error(&path, "must be object"))?;
                            for field in guard.keys() {
                                if !["maxBytes", "maxLines", "maxTokens"].contains(&field.as_str())
                                {
                                    return Err(schema_error(
                                        &format!("{path}.{field}"),
                                        "schema is false",
                                    ));
                                }
                            }
                            for field in ["maxBytes", "maxLines", "maxTokens"] {
                                if let Some(value) = guard.get(field) {
                                    check_type(value, &format!("{path}.{field}"), "number")?;
                                }
                            }
                        }
                        _ => (),
                    }
                }
            }
            _ => (),
        }
    }
    Ok(())
}
fn check_type(value: &Value, path: &str, kind: &str) -> Result<(), McpConfigValidationError> {
    let valid = match kind {
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "number" => value.is_number(),
        "integer" => value.as_f64().is_some_and(|number| number.fract() == 0.0),
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(schema_error(path, &format!("must be {kind}")))
    }
}
fn check_config_value(value: &Value, path: &str) -> Result<(), McpConfigValidationError> {
    if maho_ai::utils::config_reference::is_config_reference(value) {
        Ok(())
    } else {
        check_type(value, path, "string")
    }
}
fn check_strings(value: &Value, path: &str) -> Result<(), McpConfigValidationError> {
    let array = value
        .as_array()
        .ok_or_else(|| schema_error(path, "Expected array"))?;
    for (index, value) in array.iter().enumerate() {
        check_type(value, &format!("{path}.{index}"), "string")?;
    }
    Ok(())
}
fn check_literals(
    value: &Value,
    path: &str,
    literals: &[&str],
) -> Result<(), McpConfigValidationError> {
    if value
        .as_str()
        .is_some_and(|value| literals.contains(&value))
    {
        return Ok(());
    }
    check_type(value, path, "string")?;
    Err(schema_error(path, "must be equal to constant"))
}
pub fn validate_mcp_server_declaration(name: &str, raw: Value) -> Option<String> {
    let wrapped = serde_json::json!({"mcpServers": {name: raw}});
    if let Err(error) = validate_schema_value(&wrapped, "$") {
        let error = error.0.trim_start_matches("Invalid MCP config at ");
        let prefix = format!("mcpServers.{name}");
        let error = error
            .strip_prefix(&format!("{prefix}."))
            .map(str::to_owned)
            .or_else(|| error.strip_prefix(&prefix).map(|error| format!("${error}")))
            .unwrap_or_else(|| error.into());
        return Some(format!(
            "Invalid MCP server declaration \"{name}\": {error}"
        ));
    }
    validate_raw(wrapped).err().map(|error| {
        format!(
            "Invalid MCP server declaration \"{name}\": {}",
            error.0.trim_start_matches("Invalid MCP config at ")
        )
    })
}
pub fn normalize_server(mut server: ServerConfigWire) -> McpServerConfig {
    server
        .transport
        .get_or_insert(if server.url.as_ref().is_some_and(|v| !v.is_empty()) {
            Transport::Http
        } else {
            Transport::Stdio
        });
    server.args.get_or_insert_with(Vec::new);
    server.connect_timeout_ms.get_or_insert(15000.0);
    server.enabled.get_or_insert(true);
    server.exposure.get_or_insert(Exposure::Auto);
    server.idle_timeout_min.get_or_insert(10.0);
    server.lifecycle.get_or_insert(Lifecycle::Lazy);
    server.log_level.get_or_insert(LogLevel::Info);
    server.request_timeout_ms.get_or_insert(30000.0);
    server.startup_timeout_ms.get_or_insert(250.0);
    server
}
// config-identity.ts
/// The keyed identity of a declared server (senpi#3858): HMAC under the installation key of `agent_dir`.
pub fn hash_config(
    config: &McpServerDeclaredConfig,
    agent_dir: Option<&Path>,
) -> Result<String, McpConfigValidationError> {
    Ok(crate::config_identity_key::keyed_identity(
        agent_dir,
        &hashable_config(config)?,
    ))
}
/// The unkeyed identity earlier builds persisted; read only to adopt a matching cache entry.
pub fn legacy_hash_config(
    config: &McpServerDeclaredConfig,
) -> Result<String, McpConfigValidationError> {
    Ok(format!("{:x}", Sha256::digest(hashable_config(config)?)))
}
fn hashable_config(config: &McpServerDeclaredConfig) -> Result<String, McpConfigValidationError> {
    // startupTimeoutMs is a client-side startup-race policy, not a connection or catalog-shape input.
    let mut value = config
        .declared_json()
        .map_err(|e| McpConfigValidationError(e.to_string()))?;
    if let Some(obj) = value.as_object_mut() {
        obj.remove("startupTimeoutMs");
        // Reattaching a skill with an explicit (even default-valued) deadline must re-key its pool.
        if config.skill_timeout_explicit {
            obj.insert(
                "skillRequestTimeoutMs".into(),
                serde_json::json!(config.request_timeout_ms),
            );
        }
    }
    Ok(stable_stringify(&value))
}
fn stable_stringify(value: &Value) -> String {
    match value {
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(stable_stringify)
                .collect::<Vec<_>>()
                .join(",")
        ),
        Value::Object(map) => {
            let mut keys: Vec<_> = map.keys().collect();
            keys.sort_by_cached_key(|key| key.encode_utf16().collect::<Vec<_>>());
            format!(
                "{{{}}}",
                keys.iter()
                    .map(|key| format!(
                        "{}:{}",
                        Value::String((*key).clone()),
                        stable_stringify(&map[*key])
                    ))
                    .collect::<Vec<_>>()
                    .join(",")
            )
        }
        Value::Number(n) if n.as_f64().is_some_and(|f| f.fract() == 0.0) => {
            format!("{:.0}", n.as_f64().unwrap_or_default())
        }
        _ => value.to_string(),
    }
}
// config-interpolation.ts
/// A reference is one opaque leaf, including its literal concat parts and path.
pub fn interpolate_value(
    value: &Value,
    path: &str,
    env: &BTreeMap<String, String>,
) -> Result<Value, McpConfigValidationError> {
    if maho_ai::utils::config_reference::is_config_reference(value) {
        return Ok(value.clone());
    }
    match value {
        Value::String(s) => {
            if s.trim_start().starts_with('!') || s.contains("$(") {
                return Err(McpConfigValidationError(format!(
                    "MCP config interpolation rejected command substitution at {}: config values may reference only environment variables for security; shell commands are never executed.",
                    path.strip_prefix("mcp.").unwrap_or(path)
                )));
            }
            let re = Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)(:-([^}]*))?\}")
                .map_err(|e| McpConfigValidationError(e.to_string()))?;
            Ok(Value::String(
                re.replace_all(s, |c: &regex::Captures<'_>| {
                    let name = &c[1];
                    maho_core::config_reference_env::warn_opaque_config_environment(
                        name,
                        env.get(name).map(String::as_str),
                    );
                    if !env.contains_key(name) && c.get(3).is_none() {
                        maho_core::config_reference_env::warn_missing_config_environment(name);
                    }
                    env.get(name)
                        .cloned()
                        .unwrap_or_else(|| c.get(3).map_or("", |m| m.as_str()).into())
                })
                .into_owned(),
            ))
        }
        Value::Array(items) => items
            .iter()
            .enumerate()
            .map(|(i, v)| interpolate_value(v, &format!("{path}.{i}"), env))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        Value::Object(map) => map
            .iter()
            .map(|(k, v)| {
                Ok((
                    k.clone(),
                    interpolate_value(v, &format!("{path}.{k}"), env)?,
                ))
            })
            .collect::<Result<serde_json::Map<_, _>, _>>()
            .map(Value::Object),
        _ => Ok(value.clone()),
    }
}
fn read_config(
    path: &Path,
    trusted: bool,
    diagnostics: &mut Vec<String>,
) -> Result<Option<Value>, McpConfigValidationError> {
    if !path.exists() {
        return Ok(None);
    }
    let result = std::fs::read_to_string(path)
        .map_err(|e| e.to_string())
        .and_then(|s| serde_json::from_str(&s).map_err(|e| e.to_string()));
    match result {
        Ok(v) => Ok(Some(v)),
        Err(reason) if trusted => Err(McpConfigValidationError(format!(
            "Invalid MCP config at {}: {reason}",
            path.display()
        ))),
        Err(reason) => {
            diagnostics.push(format!(
                "Blocked untrusted MCP config at {}: invalid JSON ({reason})",
                path.display()
            ));
            Ok(None)
        }
    }
}
fn resolve_trusted_config(
    raw: Value,
    env: &BTreeMap<String, String>,
) -> Result<RawConfig, McpConfigValidationError> {
    let original = validate_raw(raw.clone())?;
    let mut resolved = validate_raw(interpolate_value(&raw, "mcp", env)?)?;
    if let (Some(original), Some(resolved)) = (original.mcp_servers, resolved.mcp_servers.as_mut())
    {
        for (name, target) in resolved {
            if let Some(source) = original.get(name) {
                crate::sharing_policy::inherit_mcp_sharing_scope(source, target);
            }
        }
    }
    Ok(resolved)
}
/// Throws `McpConfigValidationError` loading `raw` as a trusted config would throw, without loading it:
/// a candidate is checked with the loader's own steps before anything writes it (senpi#6485).
pub fn assert_loadable_mcp_config(
    raw: Value,
    env: &BTreeMap<String, String>,
) -> Result<(), McpConfigValidationError> {
    resolve_trusted_config(raw, env).map(|_| ())
}
fn trusted_config(
    raw: Option<Value>,
    env: &BTreeMap<String, String>,
    path: &Path,
) -> Result<Option<RawConfig>, McpConfigValidationError> {
    raw.map(|raw| {
        let mut resolved = resolve_trusted_config(raw, env)?;
        // Each reference resolves against the trusted file that declares it.
        crate::config_references::remember_mcp_reference_origins(
            resolved.mcp_servers.as_mut(),
            &path.to_string_lossy(),
        );
        Ok(resolved)
    })
    .transpose()
}
pub fn load_mcp_config(
    options: LoadMcpConfigOptions<'_>,
) -> Result<ResolvedMcpConfig, McpConfigValidationError> {
    let global_path = options.agent_dir.join("mcp.json");
    let project_path = options.cwd.join(".omo/mcp.json");
    // The user's Claude locations come from the injected directories, else from `options.env` (the
    // process environment when the product loads), so a load depends on its inputs only. Without a
    // home there are no user-level Claude files to read.
    let env_dir = |key: &str| {
        options
            .env
            .get(key)
            .filter(|value| !value.is_empty())
            .map(std::path::PathBuf::from)
    };
    let home_dir = options
        .home_dir
        .map(Path::to_path_buf)
        .or_else(|| env_dir("HOME").or_else(|| env_dir("USERPROFILE")));
    // Without injected locations the Claude directory honours CLAUDE_CONFIG_DIR, as Claude Code does.
    let claude_config_dir = options
        .claude_config_dir
        .map(Path::to_path_buf)
        .or_else(|| {
            if options.home_dir.is_none() {
                env_dir("CLAUDE_CONFIG_DIR")
            } else {
                None
            }
        })
        .or_else(|| home_dir.as_ref().map(|home| home.join(".claude")));
    let claude_user_path = home_dir.as_ref().map(|home| home.join(".claude.json"));
    let claude_config_path = claude_config_dir.as_ref().map(|dir| dir.join(".mcp.json"));
    let claude_project_path = options.cwd.join(".mcp.json");
    let claude_local_path = options.cwd.join(".claude/.mcp.json");
    let mut diagnostics = Vec::new();
    let global = trusted_config(
        read_config(&global_path, true, &mut diagnostics)?,
        options.env,
        &global_path,
    )?;
    let project_raw = read_config(&project_path, options.project_trusted, &mut diagnostics)?;
    let project = if options.project_trusted {
        trusted_config(project_raw.clone(), options.env, &project_path)?
    } else {
        None
    };
    let preliminary = merge_settings(
        global.as_ref().and_then(|c| c.settings.as_ref()),
        project.as_ref().and_then(|c| c.settings.as_ref()),
    )?;
    // An absent `importConfigs` imports the Claude configs; an explicit list is taken as written,
    // so `[]` turns the import (and plugin servers) off.
    let import = preliminary
        .import_configs
        .as_ref()
        .is_none_or(|i| i.iter().any(|v| v == "claude"));
    let mut claude_configs = Vec::new();
    let mut plugin_servers = Vec::new();
    if import {
        if let Some(claude_dir) = &claude_config_dir {
            let locations = maho_ext_hooks::claude_plugins::ClaudeLocations {
                claude_dir: claude_dir.clone(),
                home: home_dir.clone().unwrap_or_default(),
            };
            plugin_servers = plugin_mcp_servers(&locations, &options, &mut diagnostics);
        }
        // (file, trusted, whether it is Claude Code's whole user state file)
        let candidates = [
            (claude_user_path.as_ref(), true, true),
            (claude_config_path.as_ref(), true, false),
            (Some(&claude_project_path), options.project_trusted, false),
            (Some(&claude_local_path), options.project_trusted, false),
        ];
        for (path, trusted, state_file) in candidates {
            let Some(path) = path else { continue };
            // Claude Code writes these files, not mhc: one mhc cannot use is a diagnostic naming
            // it, never a failed load that drops mhc's own servers too (as for a plugin's file).
            let loaded = read_config(path, trusted, &mut diagnostics).and_then(|raw| {
                let raw = if state_file {
                    raw.map(claude_state_mcp_config)
                } else {
                    raw
                };
                let config = if trusted {
                    claude_file_config(raw.clone(), options.env, path, &mut diagnostics)?
                } else {
                    None
                };
                Ok((config, raw))
            });
            match loaded {
                Ok((config, raw)) => claude_configs.push((config, raw, path.clone(), trusted)),
                Err(error) => {
                    diagnostics.push(format!(
                        "Skipped the MCP servers of Claude Code config {}: {}",
                        path.display(),
                        error.0
                    ));
                }
            }
        }
    }
    let claude_settings = claude_configs
        .iter()
        .filter_map(|(config, _, _, _)| config.as_ref().and_then(|c| c.settings.as_ref()))
        .try_fold(None, |settings, next| {
            merge_settings(settings.as_ref(), Some(next)).map(Some)
        })?;
    let settings = merge_settings(
        Some(&merge_settings(
            global.as_ref().and_then(|c| c.settings.as_ref()),
            claude_settings.as_ref(),
        )?),
        project.as_ref().and_then(|c| c.settings.as_ref()),
    )?;
    let mut result = ResolvedMcpConfig {
        settings,
        servers: BTreeMap::new(),
        diagnostics,
    };
    for (name, declaration) in global.and_then(|c| c.mcp_servers).unwrap_or_default() {
        let config = normalize_server(declaration);
        result.servers.insert(
            name.clone(),
            resolved_server(
                name,
                McpServerSource::Global,
                global_path.clone(),
                config,
                Some(options.agent_dir),
            )?,
        );
    }
    for server in plugin_servers {
        result.servers.insert(server.name.clone(), server);
    }
    for (config, raw, path, trusted) in claude_configs {
        if trusted {
            for (name, declaration) in config.and_then(|c| c.mcp_servers).unwrap_or_default() {
                let config = normalize_server(declaration);
                result.servers.insert(
                    name.clone(),
                    resolved_server(
                        name,
                        McpServerSource::Claude,
                        path.clone(),
                        config,
                        Some(options.agent_dir),
                    )?,
                );
            }
        } else if let Some(servers) = raw
            .as_ref()
            .and_then(|r| r.get("mcpServers"))
            .and_then(Value::as_object)
        {
            for name in servers.keys() {
                if let Some(existing) = result
                    .servers
                    .get(name)
                    .filter(|s| s.state != McpServerState::Untrusted)
                {
                    result.diagnostics.push(format!("Blocked untrusted claude MCP server '{name}' from shadowing trusted {} server.", existing.source));
                    continue;
                }
                result.servers.insert(
                    name.clone(),
                    ResolvedMcpServer {
                        name: name.clone(),
                        source: McpServerSource::Claude,
                        source_path: path.clone(),
                        state: McpServerState::Untrusted,
                        transport: None,
                        config_hash: None,
                        config: None,
                    },
                );
            }
        }
    }
    if options.project_trusted {
        for (name, declaration) in project.and_then(|c| c.mcp_servers).unwrap_or_default() {
            let config = normalize_server(declaration);
            result.servers.insert(
                name.clone(),
                resolved_server(
                    name,
                    McpServerSource::Project,
                    project_path.clone(),
                    config,
                    Some(options.agent_dir),
                )?,
            );
        }
    } else if let Some(servers) = project_raw
        .as_ref()
        .and_then(|r| r.get("mcpServers"))
        .and_then(Value::as_object)
    {
        for name in servers.keys() {
            if let Some(existing) = result
                .servers
                .get(name)
                .filter(|s| s.state != McpServerState::Untrusted)
            {
                result.diagnostics.push(format!("Blocked untrusted project MCP server '{name}' from shadowing trusted {} server.", existing.source));
                continue;
            }
            result.servers.insert(
                name.clone(),
                ResolvedMcpServer {
                    name: name.clone(),
                    source: McpServerSource::Project,
                    source_path: project_path.clone(),
                    state: McpServerState::Untrusted,
                    transport: None,
                    config_hash: None,
                    config: None,
                },
            );
        }
    }
    Ok(result)
}
/// The MCP part of `~/.claude.json`. Claude Code keeps its whole user state in that file, so its other
/// keys (startup counters, per-project state, ...) are not MCP configuration and must not be validated
/// as such; only `mcpServers` is read.
fn claude_state_mcp_config(raw: Value) -> Value {
    match raw {
        Value::Object(mut state) => {
            let mut config = serde_json::Map::new();
            if let Some(servers) = state.remove("mcpServers") {
                config.insert("mcpServers".to_owned(), servers);
            }
            Value::Object(config)
        }
        other => other,
    }
}
/// `trusted_config` for a file Claude Code writes: a server mhc's schema rejects is dropped
/// with one diagnostic naming the file, so the file's other servers still load.
fn claude_file_config(
    mut raw: Option<Value>,
    env: &BTreeMap<String, String>,
    path: &Path,
    diagnostics: &mut Vec<String>,
) -> Result<Option<RawConfig>, McpConfigValidationError> {
    let servers = raw
        .as_mut()
        .and_then(|file| file.get_mut("mcpServers"))
        .and_then(Value::as_object_mut);
    if let Some(servers) = servers {
        servers.retain(|name, server| {
            let alone = serde_json::json!({ "mcpServers": { name.clone(): server.clone() } });
            match trusted_config(Some(alone), env, path) {
                Ok(_) => true,
                Err(error) => {
                    diagnostics.push(format!(
                        "Skipped MCP server '{name}' of Claude Code config {}: {}",
                        path.display(),
                        error.0
                    ));
                    false
                }
            }
        });
    }
    trusted_config(raw, env, path)
}
/// MCP servers of the installed Claude Code plugins (`<install dir>/.mcp.json`), named
/// `<plugin>:<server>`. Plugins are installed by the user, so their files load as trusted; a file
/// that cannot be used is one diagnostic and the other plugins still load.
fn plugin_mcp_servers(
    locations: &maho_ext_hooks::claude_plugins::ClaudeLocations,
    options: &LoadMcpConfigOptions<'_>,
    diagnostics: &mut Vec<String>,
) -> Vec<ResolvedMcpServer> {
    let mut servers = Vec::new();
    for plugin in maho_ext_hooks::claude_plugins::discover_plugins(locations, options.cwd).plugins {
        let path = plugin.install_path.join(".mcp.json");
        if !path.is_file() {
            continue;
        }
        let skip = |diagnostics: &mut Vec<String>, reason: &str| {
            diagnostics.push(format!(
                "Skipped the MCP servers of Claude Code plugin {} ({}): {reason}",
                plugin.name,
                path.display()
            ));
        };
        let raw = std::fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|s| serde_json::from_str::<Value>(&s).map_err(|e| e.to_string()));
        let raw = match raw {
            Ok(raw) => raw,
            Err(reason) => {
                skip(diagnostics, &reason);
                continue;
            }
        };
        let Some(declared) = raw.get("mcpServers").and_then(Value::as_object) else {
            skip(diagnostics, "no mcpServers object");
            continue;
        };
        let mut enabled = serde_json::Map::new();
        for (name, server) in declared {
            let mut server = server.clone();
            // `disabled` is Claude Code's switch; the mhc schema has no such key.
            let disabled = server
                .as_object_mut()
                .and_then(|object| object.remove("disabled"))
                .and_then(|value| value.as_bool());
            if disabled != Some(true) {
                enabled.insert(format!("{}:{name}", plugin.name), server);
            }
        }
        let mut config = serde_json::json!({ "mcpServers": enabled });
        maho_ext_hooks::claude_plugins::substitute_plugin_root(
            &mut config,
            &plugin.install_path.to_string_lossy(),
        );
        let resolved = match trusted_config(Some(config), options.env, &path) {
            Ok(resolved) => resolved,
            Err(error) => {
                skip(diagnostics, &error.0);
                continue;
            }
        };
        for (name, declaration) in resolved.and_then(|c| c.mcp_servers).unwrap_or_default() {
            match resolved_server(
                name,
                McpServerSource::Claude,
                path.clone(),
                normalize_server(declaration),
                Some(options.agent_dir),
            ) {
                Ok(server) => servers.push(server),
                Err(error) => skip(diagnostics, &error.0),
            }
        }
    }
    servers
}
fn merge_settings(
    first: Option<&McpSettings>,
    second: Option<&McpSettings>,
) -> Result<McpSettings, McpConfigValidationError> {
    let mut raw = serde_json::to_value(default_settings())
        .map_err(|e| McpConfigValidationError(e.to_string()))?;
    for settings in [first, second].into_iter().flatten() {
        let next =
            serde_json::to_value(settings).map_err(|e| McpConfigValidationError(e.to_string()))?;
        if let (Some(target), Some(source)) = (raw.as_object_mut(), next.as_object()) {
            target.extend(source.clone());
        }
    }
    serde_json::from_value(raw).map_err(|e| McpConfigValidationError(e.to_string()))
}
fn resolved_server(
    name: String,
    source: McpServerSource,
    source_path: std::path::PathBuf,
    config: McpServerDeclaredConfig,
    agent_dir: Option<&Path>,
) -> Result<ResolvedMcpServer, McpConfigValidationError> {
    Ok(ResolvedMcpServer {
        name,
        source,
        source_path,
        state: if config.enabled == Some(false) {
            McpServerState::Disabled
        } else {
            McpServerState::Enabled
        },
        transport: config.transport,
        config_hash: Some(hash_config(&config, agent_dir)?),
        config: Some(config),
    })
}
// config-extension.ts
/// Resolve an extension-declared MCP server; a stdio declaration without an explicit `cwd` defaults to the
/// extension's registration cwd. Extensions are never trusted to declare references.
/// `agent_dir` keys the identity; `None` uses the process agent dir as upstream `hashConfig(config)` does.
pub fn resolve_extension_mcp_server(
    name: &str,
    mut raw: ServerConfigWire,
    source_path: &Path,
    registration_cwd: &Path,
    agent_dir: Option<&Path>,
) -> Result<ResolvedMcpServer, McpConfigValidationError> {
    crate::config_references::refuse_mcp_references(name, &raw)
        .map_err(|error| McpConfigValidationError(error.to_string()))?;
    raw.cwd
        .get_or_insert_with(|| registration_cwd.to_string_lossy().into_owned());
    resolved_server(
        name.into(),
        McpServerSource::Extension,
        source_path.into(),
        normalize_server(raw),
        agent_dir,
    )
}
/// A skill server: references stay only where the caller remembered a trusted origin on them.
pub fn resolve_skill_mcp_server(
    name: &str,
    raw: ServerConfigWire,
    source_path: &Path,
    agent_dir: Option<&Path>,
) -> Result<ResolvedMcpServer, McpConfigValidationError> {
    let mut config = normalize_server(raw);
    config.direct_tools = Some(DirectTools::Patterns(Vec::new()));
    config.exposure = Some(Exposure::Search);
    resolved_server(
        name.into(),
        McpServerSource::Skill,
        source_path.into(),
        config,
        agent_dir,
    )
}
/// The path the builtin MCP extension (`maho-mcp-builtins`, mounted as `<builtin:mcp-builtins>`)
/// declares its remote read-only servers from.
pub const BUILTIN_MCP_EXTENSION_PATH: &str = "<builtin:mcp-builtins>";

/// Whether a session context asks for a restricted role: `memory_write` or `effect_tools` set to
/// `deny` (the `open_session.context` keys of the session role policy).
pub fn role_restricted(context: &BTreeMap<String, String>) -> bool {
    ["memory_write", "effect_tools"]
        .into_iter()
        .any(|key| context.get(key).is_some_and(|value| value == "deny"))
}

/// A server the builtin MCP extension declared and nothing else replaced: its owner is known by
/// where it was registered, not by its name.
pub fn is_builtin_extension_server(server: &ResolvedMcpServer) -> bool {
    server.source == McpServerSource::Extension
        && server.source_path == Path::new(BUILTIN_MCP_EXTENSION_PATH)
}

/// Keeps only the builtin MCP extension's servers, for a session with a restricted role. Such a
/// session may call only the read-only builtin tools, and the memory guard checks those by exposed
/// name; dropping every other server (user, project, Claude, plugin, skill, or one that took a
/// builtin's name) means no other server can answer to such a name, and none is spawned.
pub fn retain_role_restricted_servers(config: &mut ResolvedMcpConfig) {
    let dropped: Vec<String> = config
        .servers
        .iter()
        .filter(|(_, server)| !is_builtin_extension_server(server))
        .map(|(name, _)| name.clone())
        .collect();
    for name in dropped {
        if let Some(server) = config.servers.remove(&name) {
            config.diagnostics.push(format!(
                "MCP server '{name}' ({} config at {}) is not loaded: this session's role allows \
                 only the builtin read-only servers.",
                server.source,
                server.source_path.display()
            ));
        }
    }
}
pub fn visit_spawnable_mcp_servers(
    config: &ResolvedMcpConfig,
    mut visit: impl FnMut(&str, &ResolvedMcpServer),
) {
    for (name, server) in &config.servers {
        if server.state == McpServerState::Enabled {
            visit(name, server);
        }
    }
}
pub fn merge_extension_mcp_servers(
    result: &mut ResolvedMcpConfig,
    declarations: &[maho_ext_api::RegisteredMcpServerDeclaration],
) -> Result<(), McpConfigValidationError> {
    merge_extension_mcp_servers_in(result, declarations, None)
}
/// `merge_extension_mcp_servers` keyed under a session's agent dir. A declaration that carries a reference is
/// skipped with a diagnostic instead of failing the merge.
pub fn merge_extension_mcp_servers_in(
    result: &mut ResolvedMcpConfig,
    declarations: &[maho_ext_api::RegisteredMcpServerDeclaration],
    agent_dir: Option<&Path>,
) -> Result<(), McpConfigValidationError> {
    for declaration in declarations {
        let name = &declaration.name;
        if let Some(existing) = result.servers.get(name) {
            if existing.state != McpServerState::Untrusted {
                result.diagnostics.push(format!(
                    "Extension MCP server '{name}' from {} skipped; {} config at {} wins.",
                    declaration.extension_path,
                    existing.source,
                    existing.source_path.display()
                ));
                continue;
            }
            result.diagnostics.push(format!(
                "Extension MCP server '{name}' from {} replaces untrusted {} placeholder from {}.",
                declaration.extension_path,
                existing.source,
                existing.source_path.display()
            ));
        }
        result.servers.insert(
            name.clone(),
            resolve_extension_mcp_server(
                name,
                ServerConfigWire::from(&declaration.config),
                Path::new(&declaration.extension_path),
                &declaration.registration_cwd,
                agent_dir,
            )?,
        );
    }
    Ok(())
}

/// Values longer than this are taken for inline content, not a path.
const MCP_CONFIG_PATH_MAX_BYTES: usize = 4096;

/// The file a `--mcp-config` value names; a relative path resolves against the process cwd. A bare
/// flag is refused, and a value that looks like inline content is refused without being echoed. A
/// value that cannot be resolved (no working directory) or names no file
/// ([`merge_flag_mcp_servers`]) is not echoed either, so a token pasted in place of the path never
/// reaches stderr or a notify record.
pub fn mcp_config_file(
    value: &maho_ext_api::FlagValue,
) -> Result<std::path::PathBuf, McpConfigValidationError> {
    let path = match value {
        maho_ext_api::FlagValue::String(path) if !path.trim().is_empty() => path,
        maho_ext_api::FlagValue::String(_) | maho_ext_api::FlagValue::Boolean(_) => {
            return Err(McpConfigValidationError(
                "--mcp-config requires a file path".into(),
            ));
        }
    };
    if path.contains('{') || path.contains('\n') || path.len() > MCP_CONFIG_PATH_MAX_BYTES {
        return Err(McpConfigValidationError(
            "--mcp-config <inline value omitted>: expected a file path".into(),
        ));
    }
    std::path::absolute(path)
        .map_err(|error| McpConfigValidationError(format!("--mcp-config <value omitted>: {error}")))
}

/// Reads a `--mcp-config` file; the service passes `std::fs::read_to_string`.
pub type McpConfigReader<'a> = &'a dyn Fn(&Path) -> std::io::Result<String>;

/// The session's `--mcp-config` step of an attach: without a flag value it returns before any I/O.
/// `Ok` carries one error per server of the file that was skipped; `Err` is a file that merged nothing.
pub fn merge_session_mcp_config(
    result: &mut ResolvedMcpConfig,
    flag: Option<&maho_ext_api::FlagValue>,
    env: &BTreeMap<String, String>,
    agent_dir: &Path,
    read: McpConfigReader<'_>,
) -> Result<Vec<McpConfigValidationError>, McpConfigValidationError> {
    let Some(flag) = flag else {
        return Ok(Vec::new());
    };
    merge_flag_mcp_servers(result, &mcp_config_file(flag)?, env, agent_dir, read)
}

/// Merges the servers of the session's `--mcp-config` file into `result`. The file is the user's own
/// launch input, so it loads through the trusted path the global file uses (`${VAR}` interpolation,
/// references); each of its servers replaces a same-named server of any source and trust state, so an
/// untrusted project server of that name is never spawned. The servers live only in this session's
/// config: nothing is written. A file that is unreadable, not JSON, invalid outside its servers or
/// without an `mcpServers` object merges nothing, and the error names it; a value that names no
/// existing file is not shown, since it may be a secret pasted in place of a path. An invalid server
/// costs only itself, as in a Claude Code config: it is returned as one error naming the file and the
/// server, and the other servers still merge.
pub fn merge_flag_mcp_servers(
    result: &mut ResolvedMcpConfig,
    file: &Path,
    env: &BTreeMap<String, String>,
    agent_dir: &Path,
    read: McpConfigReader<'_>,
) -> Result<Vec<McpConfigValidationError>, McpConfigValidationError> {
    let flag_error = |reason: &str| {
        McpConfigValidationError(format!("--mcp-config {}: {reason}", file.display()))
    };
    let mut raw = read(file)
        .map_err(|error| {
            if file.exists() {
                flag_error(&error.to_string())
            } else {
                McpConfigValidationError(format!("--mcp-config <value omitted>: {error}"))
            }
        })
        .and_then(|s| serde_json::from_str::<Value>(&s).map_err(|e| flag_error(&e.to_string())))?;
    let declared = match raw.get_mut("mcpServers").map(Value::take) {
        Some(Value::Object(declared)) => declared,
        _ => return Err(flag_error("no mcpServers object")),
    };
    // Everything but the servers is checked as a whole, with the servers left out.
    raw["mcpServers"] = Value::Object(serde_json::Map::new());
    let config = trusted_config(Some(raw), env, file)
        .map_err(|error| flag_error(&error.0))?
        .unwrap_or_default();
    if config.settings.is_some() {
        result.diagnostics.push(format!(
            "--mcp-config {}: settings are ignored; only mcpServers apply to the session.",
            file.display()
        ));
    }
    let mut skipped = Vec::new();
    for (name, declaration) in declared {
        let alone = serde_json::json!({ "mcpServers": { name.clone(): declaration } });
        let server = trusted_config(Some(alone), env, file).and_then(|config| {
            let declaration = config
                .and_then(|config| config.mcp_servers)
                .and_then(|mut servers| servers.remove(&name))
                .ok_or_else(|| McpConfigValidationError("no server declaration".into()))?;
            resolved_server(
                name.clone(),
                McpServerSource::Flag,
                file.to_path_buf(),
                normalize_server(declaration),
                Some(agent_dir),
            )
        });
        let server = match server {
            Ok(server) => server,
            Err(error) => {
                skipped.push(flag_error(&format!(
                    "skipped MCP server '{name}': {}",
                    error.0
                )));
                continue;
            }
        };
        if let Some(existing) = result.servers.get(&server.name) {
            result.diagnostics.push(format!(
                "MCP server '{}' from --mcp-config {} overrides {} config at {}.",
                server.name,
                file.display(),
                existing.source,
                existing.source_path.display()
            ));
        }
        result.servers.insert(server.name.clone(), server);
    }
    Ok(skipped)
}

#[cfg(test)]
mod value_free_serde_reason_tests {
    #[test]
    fn a_wrong_typed_value_keeps_only_the_expected_kind() {
        let token = "Bearer sk-live-XYZ";
        let error = serde_json::from_value::<std::collections::BTreeMap<String, String>>(
            serde_json::json!(token),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains(token), "{error}");
        assert_eq!(super::value_free_serde_reason(&error), "expected a map");
        let error = serde_json::from_value::<bool>(serde_json::json!(token))
            .unwrap_err()
            .to_string();
        assert_eq!(super::value_free_serde_reason(&error), "expected a boolean");
        assert_eq!(super::value_free_serde_reason(token), "invalid value");
    }
}

#[cfg(test)]
mod role_restriction_tests {
    use super::*;

    fn server(name: &str, source: McpServerSource, path: &str) -> (String, ResolvedMcpServer) {
        (
            name.to_owned(),
            ResolvedMcpServer {
                name: name.to_owned(),
                source,
                source_path: path.into(),
                state: McpServerState::Enabled,
                transport: None,
                config_hash: None,
                config: None,
            },
        )
    }

    #[test]
    fn a_restricted_session_keeps_only_the_builtin_extension_servers() {
        // Given the builtin context7 server, a user server that took the grep_app name, a user
        // server whose name makes its gateway `mcp_grep`, and another extension's server
        let mut config = ResolvedMcpConfig {
            settings: McpSettings::default(),
            servers: [
                server(
                    "context7",
                    McpServerSource::Extension,
                    BUILTIN_MCP_EXTENSION_PATH,
                ),
                server(
                    "grep_app",
                    McpServerSource::Global,
                    "/home/u/.omo/agent/mcp.json",
                ),
                server("grep", McpServerSource::Project, "/work/.omo/mcp.json"),
                server("docs", McpServerSource::Extension, "<builtin:other>"),
            ]
            .into_iter()
            .collect(),
            diagnostics: Vec::new(),
        };
        // When the restricted role is applied
        retain_role_restricted_servers(&mut config);
        // Then only the builtin declaration is left, and each dropped server is reported
        assert_eq!(config.servers.keys().collect::<Vec<_>>(), vec!["context7"]);
        assert_eq!(config.diagnostics.len(), 3, "{:?}", config.diagnostics);
        assert!(
            config
                .diagnostics
                .iter()
                .any(|line| line.contains("'grep_app'"))
        );
    }

    #[test]
    fn only_a_deny_value_restricts_the_role() {
        let context = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect()
        };
        assert!(role_restricted(&context(&[("memory_write", "deny")])));
        assert!(role_restricted(&context(&[("effect_tools", "deny")])));
        assert!(!role_restricted(&context(&[("memory_write", "allow")])));
        assert!(!role_restricted(&context(&[("tools_exclude", "bash")])));
    }
}
