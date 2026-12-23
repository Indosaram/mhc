use crate::{
    accounts::{AccountSource, CursorCliAccountSlot, add_account, list_accounts},
    settings::CursorCliOauthProviderSettings,
};
use maho_ai::auth::types::{Credential, OAuthCredential};
pub const PROVIDER_ID: &str = "cursor-cli-oauth";
pub const PROVIDER_NAME: &str = "Cursor CLI (OAuth)";
pub type ExecutableCheck =
    std::sync::Arc<dyn Fn(&CursorCliOauthProviderSettings) -> anyhow::Result<()> + Send + Sync>;
/// Per-turn cursor-agent resolution: the executable path, or the not-installed guidance.
pub type ExecutablePathResolver = std::sync::Arc<
    dyn Fn(&CursorCliOauthProviderSettings) -> anyhow::Result<std::path::PathBuf> + Send + Sync,
>;
pub type AcknowledgementWriter = std::sync::Arc<dyn Fn(&str) -> anyhow::Result<()> + Send + Sync>;
pub struct CursorCliOAuth {
    pub store: std::sync::Arc<dyn maho_ai::auth::types::CredentialStore>,
    pub flow: std::sync::Arc<dyn maho_ai::auth::types::OAuthAuth>,
    pub settings: std::sync::Arc<dyn Fn() -> CursorCliOauthProviderSettings + Send + Sync>,
    pub resolve: ExecutableCheck,
    pub persist_acknowledgement: AcknowledgementWriter,
    pub persist_enabled: std::sync::Arc<dyn Fn(bool) -> anyhow::Result<()> + Send + Sync>,
    pub now: std::sync::Arc<dyn Fn() -> i64 + Send + Sync>,
}

/// Merge a completed login without replacing concurrently changed siblings or metadata.
pub(crate) fn merge_login(
    current: Option<Credential>,
    before: &OAuthCredential,
    logged: OAuthCredential,
) -> anyhow::Result<OAuthCredential> {
    let previous = list_accounts(before)?;
    let mut current = match current {
        Some(Credential::OAuth(current)) => current,
        Some(Credential::ApiKey(_)) => {
            anyhow::bail!("Provider account management requires an OAuth credential")
        }
        None => crate::accounts::empty_credential(),
    };
    for slot in list_accounts(&logged)? {
        if !previous.iter().any(|old| old == &slot) {
            current = add_account(&current, slot)?;
        }
    }
    Ok(current)
}
/// Production executable check: `resolve_default` over the process environment, returning `Ok` only
/// when cursor-agent is installed.
pub fn production_executable_check(
    environment: std::collections::BTreeMap<String, String>,
    home: std::path::PathBuf,
) -> ExecutableCheck {
    std::sync::Arc::new(move |settings| {
        crate::executable::resolve_default(&environment, settings.executable_path.as_deref(), &home)
            .map(|_| ())
            .map_err(|error| anyhow::anyhow!(error.to_string()))
    })
}
/// Production per-turn resolver over the same `resolve_default` the executable check uses.
pub fn production_executable_resolver(
    environment: std::collections::BTreeMap<String, String>,
    home: std::path::PathBuf,
) -> ExecutablePathResolver {
    std::sync::Arc::new(move |settings| {
        crate::executable::resolve_default(&environment, settings.executable_path.as_deref(), &home)
            .map(std::path::PathBuf::from)
            .map_err(|error| anyhow::anyhow!(error.to_string()))
    })
}
/// Production acknowledgement writer over the global settings file.
pub fn production_acknowledgement_writer(
    storage: std::sync::Arc<dyn maho_core::settings_manager::SettingsStorage>,
) -> AcknowledgementWriter {
    std::sync::Arc::new(move |at| {
        crate::settings::persist_no_approval_acknowledgement(storage.as_ref(), at)
            .map_err(|error| anyhow::anyhow!(error))
    })
}
/// Production enabled-state writer over the global settings file.
pub fn production_enabled_writer(
    storage: std::sync::Arc<dyn maho_core::settings_manager::SettingsStorage>,
) -> std::sync::Arc<dyn Fn(bool) -> anyhow::Result<()> + Send + Sync> {
    std::sync::Arc::new(move |enabled| {
        crate::settings::persist_enabled(storage.as_ref(), enabled)
            .map_err(|error| anyhow::anyhow!(error))
    })
}
impl CursorCliOAuth {
    /// Production constructor: installs the real HTTP Cursor OAuth flow
    /// (`maho_ai::auth::oauth::cursor::CursorOAuth::new()`) instead of a test stub.
    pub fn native(
        store: std::sync::Arc<dyn maho_ai::auth::types::CredentialStore>,
        settings: std::sync::Arc<dyn Fn() -> CursorCliOauthProviderSettings + Send + Sync>,
        resolve: ExecutableCheck,
        persist_acknowledgement: AcknowledgementWriter,
        persist_enabled: std::sync::Arc<dyn Fn(bool) -> anyhow::Result<()> + Send + Sync>,
        now: std::sync::Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Self {
        Self {
            store,
            flow: std::sync::Arc::new(maho_ai::auth::oauth::cursor::CursorOAuth::new()),
            settings,
            resolve,
            persist_acknowledgement,
            persist_enabled,
            now,
        }
    }
}
#[async_trait::async_trait]
impl maho_ai::auth::types::OAuthAuth for CursorCliOAuth {
    fn name(&self) -> &str {
        PROVIDER_NAME
    }
    fn is_subscription(&self) -> bool {
        true
    }
    async fn login(
        &self,
        interaction: &maho_ai::auth::types::ProviderAuthInteraction,
    ) -> anyhow::Result<OAuthCredential> {
        use maho_ai::auth::types::{AuthPrompt, AuthPromptKind};
        let stored = self.store.read(PROVIDER_ID, None).await?;
        let current = match stored {
            Some(Credential::OAuth(current)) => current,
            Some(Credential::ApiKey(_)) => {
                anyhow::bail!("Provider account management requires an OAuth credential")
            }
            None => crate::accounts::empty_credential(),
        };
        let existing = list_accounts(&current)?;
        let logged = self.flow.login(interaction).await?;
        let name = if existing.is_empty() {
            "default".into()
        } else {
            let fallback = format!("account-{}", existing.len() + 1);
            let answer = interaction
                .prompt(AuthPrompt {
                    kind: AuthPromptKind::Text {
                        message: format!(
                            "Name for this account (existing: {})",
                            existing
                                .iter()
                                .map(|s| s.name.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                        placeholder: Some(fallback.clone()),
                    },
                    signal: Some(interaction.signal.clone()),
                })
                .await?;
            if answer.trim().is_empty() {
                fallback
            } else {
                answer.trim().into()
            }
        };
        let explanation = format!(
            "{} Plan mode (planning only, no tool execution) is available via the executionMode setting.\nType \"yes\" to acknowledge and allow unattended Cursor CLI tool execution; anything else leaves it off.",
            crate::guardrails::NO_APPROVAL_EXPLANATION
        );
        let answer = interaction
            .prompt(AuthPrompt {
                kind: AuthPromptKind::Text {
                    message: explanation,
                    placeholder: None,
                },
                signal: Some(interaction.signal.clone()),
            })
            .await?;
        if ["yes", "y"].contains(&answer.trim().to_lowercase().as_str()) {
            let at = chrono::DateTime::from_timestamp_millis((self.now)())
                .ok_or_else(|| anyhow::anyhow!("invalid acknowledgement timestamp"))?
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            (self.persist_acknowledgement)(&at)?;
        }
        let credential = add_account(
            &current,
            CursorCliAccountSlot {
                name,
                display_name: None,
                access: logged.access,
                refresh: logged.refresh,
                expires: logged.expires,
                source: AccountSource::Login,
                blocked_until: None,
                block_reason: None,
            },
        )?;
        (self.persist_enabled)(true)?;
        Ok(credential)
    }
    async fn refresh(
        &self,
        credential: &OAuthCredential,
        signal: &maho_ai::utils::abort::AbortSignal,
    ) -> anyhow::Result<OAuthCredential> {
        if !credential
            .extra
            .get("accounts")
            .is_some_and(serde_json::Value::is_array)
        {
            return Ok(credential.clone());
        }
        let mut accounts = list_accounts(credential)?;
        for slot in &mut accounts {
            if ((self.now)() as f64) < slot.expires {
                continue;
            }
            let refreshed = self
                .flow
                .refresh(
                    &OAuthCredential::new(&slot.access, &slot.refresh, slot.expires),
                    signal,
                )
                .await?;
            slot.access = refreshed.access;
            slot.refresh = refreshed.refresh;
            slot.expires = refreshed.expires;
        }
        let mut result = credential.clone();
        result.access = crate::accounts::SENTINEL_TOKEN.into();
        result.refresh = crate::accounts::SENTINEL_TOKEN.into();
        result.expires = crate::accounts::SENTINEL_EXPIRES;
        result
            .extra
            .insert("accounts".into(), serde_json::to_value(accounts)?);
        Ok(result)
    }
    async fn check(
        &self,
        _ctx: &dyn maho_ai::auth::types::AuthContext,
        credential: Option<&OAuthCredential>,
        _signal: &maho_ai::utils::abort::AbortSignal,
    ) -> anyhow::Result<Option<maho_ai::auth::types::AuthCheck>> {
        let current = self.store.read(PROVIDER_ID, None).await?;
        let settings = (self.settings)();
        let source = match assess_configuration(&settings, current.as_ref(), || {
            (self.resolve)(&settings)
        })? {
            ConfigurationOutcome::Disabled | ConfigurationOutcome::NoAccounts => return Ok(None),
            ConfigurationOutcome::NotInstalled(error) => {
                if credential.is_none() {
                    return Ok(None);
                }
                format!(
                    "cursor-agent not installed: {}",
                    error.trim_start_matches("Cursor CLI is not installed. ")
                )
            }
            ConfigurationOutcome::Configured(accounts) => {
                format!("configured (file-store, {} accounts)", accounts.len())
            }
        };
        Ok(Some(maho_ai::auth::types::AuthCheck {
            ambient: false,
            source: Some(source),
            auth_type: maho_ai::auth::types::AuthType::OAuth,
        }))
    }
    async fn to_auth(
        &self,
        _credential: &OAuthCredential,
    ) -> anyhow::Result<maho_ai::auth::types::ModelAuth> {
        Ok(maho_ai::auth::types::ModelAuth {
            api_key: Some(crate::accounts::SENTINEL_TOKEN.into()),
            ..Default::default()
        })
    }
}
pub enum ConfigurationOutcome {
    Disabled,
    NotInstalled(String),
    NoAccounts,
    Configured(Vec<CursorCliAccountSlot>),
}
pub fn lane_enabled(settings: &CursorCliOauthProviderSettings, stored_count: usize) -> bool {
    !settings.explicitly_disabled && (settings.enabled || stored_count > 0)
}
pub fn assess_configuration(
    settings: &CursorCliOauthProviderSettings,
    current: Option<&Credential>,
    resolve: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<ConfigurationOutcome> {
    if settings.explicitly_disabled {
        return Ok(ConfigurationOutcome::Disabled);
    }
    if let Err(error) = resolve() {
        return Ok(ConfigurationOutcome::NotInstalled(error.to_string()));
    }
    let accounts = match current {
        Some(Credential::OAuth(credential)) => list_accounts(credential)?
            .into_iter()
            .filter(|s| {
                !s.access.trim().is_empty() && !s.refresh.trim().is_empty() && s.expires.is_finite()
            })
            .collect(),
        _ => Vec::new(),
    };
    if !lane_enabled(settings, accounts.len()) {
        return Ok(ConfigurationOutcome::Disabled);
    }
    if accounts.is_empty() {
        return Ok(ConfigurationOutcome::NoAccounts);
    }
    Ok(ConfigurationOutcome::Configured(accounts))
}
pub fn import_native_credential(
    current: &OAuthCredential,
    native: Option<&Credential>,
) -> anyhow::Result<OAuthCredential> {
    let Some(Credential::OAuth(native)) = native else {
        anyhow::bail!("No stored native Cursor OAuth credential found");
    };
    if native.access.is_empty() || native.refresh.is_empty() || !native.expires.is_finite() {
        anyhow::bail!("No stored native Cursor OAuth credential found");
    }
    let accounts = list_accounts(current)?;
    let name = std::iter::once("native".to_owned())
        .chain((2..=10000).map(|i| format!("native-{i}")))
        .find(|name| !accounts.iter().any(|s| s.name == *name))
        .ok_or_else(|| {
            anyhow::anyhow!("Could not allocate a Cursor CLI OAuth native account name")
        })?;
    add_account(
        current,
        CursorCliAccountSlot {
            name,
            display_name: None,
            access: native.access.clone(),
            refresh: native.refresh.clone(),
            expires: native.expires,
            source: AccountSource::Import,
            blocked_until: None,
            block_reason: None,
        },
    )
}
/// Where cursor-agent keeps its file-store credential on `os` (a `std::env::consts::OS` name) when
/// it runs with `environment` and `home`.
pub fn cursor_auth_path(
    os: &str,
    environment: &std::collections::BTreeMap<String, String>,
    home: &std::path::Path,
) -> std::path::PathBuf {
    let directory = |name: &str| {
        crate::environment::lookup(environment, name, os == "windows")
            .filter(|path| !path.is_empty())
            .map(std::path::PathBuf::from)
    };
    let config = match os {
        "macos" => home.join(".cursor"),
        "windows" => directory("APPDATA")
            .unwrap_or_else(|| crate::environment::roaming_app_data(home))
            .join("Cursor"),
        _ => directory("XDG_CONFIG_HOME")
            .unwrap_or_else(|| home.join(".config"))
            .join("cursor"),
    };
    config.join("auth.json")
}
pub async fn read_local_credential(
    environment: &std::collections::BTreeMap<String, String>,
    home: &std::path::Path,
    now: i64,
) -> anyhow::Result<OAuthCredential> {
    if std::env::consts::OS == "macos" {
        async fn keychain(service: &str) -> Option<String> {
            let output = tokio::process::Command::new("security")
                .args([
                    "find-generic-password",
                    "-a",
                    "cursor-user",
                    "-s",
                    service,
                    "-w",
                ])
                .kill_on_drop(true)
                .output()
                .await
                .ok()?;
            if !output.status.success() {
                return None;
            }
            let value = String::from_utf8(output.stdout).ok()?.trim().to_owned();
            (!value.is_empty()).then_some(value)
        }
        let (access, refresh) = tokio::join!(
            keychain("cursor-access-token"),
            keychain("cursor-refresh-token")
        );
        if let (Some(access), Some(refresh)) = (access, refresh) {
            return Ok(OAuthCredential::new(
                access,
                refresh,
                (now + 3600000) as f64,
            ));
        }
    }
    let path = cursor_auth_path(std::env::consts::OS, environment, home);
    let parsed = tokio::fs::read(path)
        .await
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    if let Some(parsed) = parsed
        && let (Some(access), Some(refresh)) = (
            parsed["accessToken"]
                .as_str()
                .filter(|value| !value.is_empty()),
            parsed["refreshToken"]
                .as_str()
                .filter(|value| !value.is_empty()),
        )
    {
        return Ok(OAuthCredential::new(
            access,
            refresh,
            (now + 3600000) as f64,
        ));
    }
    anyhow::bail!("No local Cursor OAuth credential found")
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::empty_credential;
    #[test]
    fn login_merge_preserves_latest_siblings_pinning_and_provider_metadata() {
        let slot = |name: &str| CursorCliAccountSlot {
            name: name.into(),
            display_name: Some(name.into()),
            access: name.into(),
            refresh: "refresh".into(),
            expires: 1000.0,
            source: AccountSource::Login,
            blocked_until: Some(500.0),
            block_reason: Some(crate::accounts::BlockReason::RateLimit),
        };
        let before = add_account(&empty_credential(), slot("default")).expect("initial slot");
        let current = add_account(&before, slot("sibling"))
            .expect("concurrent sibling")
            .with_extra("pinned", serde_json::json!("sibling"))
            .with_extra("providerMetadata", serde_json::json!({"revision": 2}));
        let logged = add_account(&before, slot("work")).expect("login result");

        let merged =
            merge_login(Some(Credential::OAuth(current.clone())), &before, logged).expect("merge");

        assert_eq!(
            list_accounts(&merged).expect("accounts"),
            [slot("default"), slot("sibling"), slot("work")]
        );
        assert_eq!(merged.get_extra_str("pinned"), Some("sibling"));
        assert_eq!(
            merged.get_extra("providerMetadata"),
            current.get_extra("providerMetadata")
        );
        crate::accounts::assert_sentinel_invariant(&merged).expect("sentinel");
    }

    #[test]
    fn login_merge_rejects_a_concurrent_duplicate_without_overwriting() {
        let native = Credential::OAuth(OAuthCredential::new("access", "refresh", 1000.0));
        let before = empty_credential();
        let logged = import_native_credential(&before, Some(&native)).expect("login result");

        let result = merge_login(Some(Credential::OAuth(logged.clone())), &before, logged);

        assert!(result.is_err());
    }
    #[test]
    fn auth_path_follows_cursor_agent_on_each_system() {
        let home = std::path::Path::new("home");
        let none = std::collections::BTreeMap::new();
        let roaming = home.join("AppData").join("Roaming");
        for (os, expected) in [
            ("macos", home.join(".cursor").join("auth.json")),
            (
                "linux",
                home.join(".config").join("cursor").join("auth.json"),
            ),
            ("windows", roaming.join("Cursor").join("auth.json")),
        ] {
            assert_eq!(cursor_auth_path(os, &none, home), expected, "{os}");
        }
        let moved = std::collections::BTreeMap::from([
            ("XDG_CONFIG_HOME".into(), "xdg".into()),
            ("AppData".into(), "roaming".into()),
        ]);
        for (os, expected) in [
            ("macos", home.join(".cursor").join("auth.json")),
            (
                "linux",
                std::path::Path::new("xdg").join("cursor").join("auth.json"),
            ),
            (
                "windows",
                std::path::Path::new("roaming")
                    .join("Cursor")
                    .join("auth.json"),
            ),
        ] {
            assert_eq!(cursor_auth_path(os, &moved, home), expected, "{os}");
        }
    }
    #[tokio::test]
    async fn local_file_import_reads_flat_tokens_and_uses_one_hour_expiry() {
        let directory = tempfile::tempdir().expect("home");
        let environment = std::collections::BTreeMap::from([
            (
                "XDG_CONFIG_HOME".into(),
                directory
                    .path()
                    .join("config")
                    .to_string_lossy()
                    .into_owned(),
            ),
            (
                "APPDATA".into(),
                directory
                    .path()
                    .join("appdata")
                    .to_string_lossy()
                    .into_owned(),
            ),
        ]);
        let path = cursor_auth_path(std::env::consts::OS, &environment, directory.path());
        std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
        std::fs::write(
            &path,
            serde_json::json!({"accessToken":"fixture-access","refreshToken":"fixture-refresh"})
                .to_string(),
        )
        .expect("fixture");
        let imported = read_local_credential(&environment, directory.path(), 123)
            .await
            .expect("local import");
        assert_eq!(
            (
                imported.access.as_str(),
                imported.refresh.as_str(),
                imported.expires
            ),
            ("fixture-access", "fixture-refresh", 3600123.0)
        );
        std::fs::write(&path, "[]").expect("invalid fixture");
        assert!(
            read_local_credential(&environment, directory.path(), 123)
                .await
                .is_err()
        );
    }
    #[test]
    fn native_import_allocates_names_preserves_sentinel_and_source() {
        let native = Credential::OAuth(OAuthCredential::new("access", "refresh", 1000.0));
        let first = import_native_credential(&empty_credential(), Some(&native)).expect("import");
        let second = import_native_credential(&first, Some(&native)).expect("duplicate import");
        let accounts = list_accounts(&second).expect("accounts");
        assert_eq!(accounts[0].name, "native");
        assert_eq!(accounts[1].name, "native-2");
        assert_eq!(accounts[0].source, AccountSource::Import);
        crate::accounts::assert_sentinel_invariant(&second).expect("sentinel");
        assert!(import_native_credential(&first, None).is_err());
    }
    #[test]
    fn explicit_slots_enable_lane_but_kill_switch_wins() {
        let mut settings = CursorCliOauthProviderSettings::default();
        assert!(!lane_enabled(&settings, 0));
        assert!(lane_enabled(&settings, 1));
        settings.explicitly_disabled = true;
        assert!(!lane_enabled(&settings, 1));
        assert!(matches!(
            assess_configuration(&settings, None, || panic!("disabled must not resolve"))
                .expect("disabled"),
            ConfigurationOutcome::Disabled
        ));
        settings.explicitly_disabled = false;
        settings.enabled = true;
        assert!(matches!(
            assess_configuration(&settings, None, || Ok(())).expect("empty"),
            ConfigurationOutcome::NoAccounts
        ));
        assert!(matches!(
            assess_configuration(&settings, None, || anyhow::bail!("missing")).expect("missing"),
            ConfigurationOutcome::NotInstalled(_)
        ));
    }
}
