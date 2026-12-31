//! Port of senpi packages/coding-agent/src/core/auth-storage.ts (the storage layer).
//!
//! Credentials are kept as serde_json values so an auth.json read and rewritten keeps every field
//! and key order; typed accessors expose the api_key/oauth shapes senpi validates on load.
//!
//! AuthStorage also drives OAuth login and logout through maho-ai's OAuth providers and
//! dynamically registered extension OAuth providers.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use serde_json::{Map, Value};

use maho_ai::auth::types::{
    AccountLoginOrigin, AccountLoginReceipt, AuthEvent, AuthInteraction, AuthPrompt,
    AuthPromptKind, Credential, OAuthAuth, OAuthCredential, ProviderAuthInteraction,
};
use maho_ai::compat::extension_oauth_types::{
    OAuthAuthInfo, OAuthDeviceCodeInfo, OAuthLoginCallbacks, OAuthPrompt, OAuthSelectOption,
    OAuthSelectPrompt,
};
use maho_ai::utils::abort::{AbortController, AbortSignal};

use maho_support::decode_text;

use crate::auth_store_load_error::AuthStoreLoadError;
use crate::config::get_agent_dir;
use crate::lockfile_policy::{
    CredentialStoreBusyError, FILE_STORAGE_LOCK_RETRY_BUDGET_MS, FILE_STORAGE_SYNC_LOCK_BUDGET_MS,
    acquire_lock_async, acquire_lock_sync,
};
use crate::paths::{get_file_content_revision, normalize_path};
use crate::resolve_config_value::{is_command_config_value, resolve_config_value};
use crate::text::strip_bom;

pub type AuthStorageData = Map<String, Value>;

pub const AUTH_FILE_MODE: u32 = 0o600;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialKind {
    ApiKey,
    Oauth,
}

pub fn credential_kind(credential: &Value) -> Option<CredentialKind> {
    match credential.get("type").and_then(Value::as_str) {
        Some("api_key") => Some(CredentialKind::ApiKey),
        Some("oauth") => Some(CredentialKind::Oauth),
        _ => None,
    }
}

/// The typed pool view of a stored credential, for the shared pi-ai pool kind helpers.
fn pooled_credential(credential: &Value) -> Option<maho_ai::auth::pool::slots::PooledCredential> {
    serde_json::from_value(credential.clone()).ok()
}

fn from_pool_kind(kind: maho_ai::auth::pool::kinds::CredentialKind) -> CredentialKind {
    match kind {
        maho_ai::auth::pool::kinds::CredentialKind::OAuth => CredentialKind::Oauth,
        maho_ai::auth::pool::kinds::CredentialKind::ApiKey => CredentialKind::ApiKey,
    }
}

fn kind_label(kind: CredentialKind) -> &'static str {
    match kind {
        CredentialKind::Oauth => "OAuth login",
        CredentialKind::ApiKey => "API key",
    }
}

/// A credential problem the user should see once per change: `id` changes when the problem does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthNotice {
    pub id: String,
    pub provider: String,
    pub message: String,
    /// Shown at every start while the problem lasts, instead of once per change.
    pub repeats: bool,
}

/// One notice per provider whose stored credential holds slots its type cannot use (senpi#3448).
/// Nothing is changed: which credential pays stays the user's choice.
pub fn unused_login_notices(data: &AuthStorageData) -> Vec<AuthNotice> {
    let mut notices = Vec::new();
    for (provider, credential) in data {
        let Some(in_use_kind) = credential_kind(credential) else {
            continue;
        };
        let Some(pooled) = pooled_credential(credential) else {
            continue;
        };
        for pool_kind in maho_ai::auth::pool::kinds::unused_slot_kinds(Some(&pooled)) {
            let kind = from_pool_kind(pool_kind);
            let names: Vec<String> = maho_ai::auth::pool::slots::list_slots(Some(&pooled))
                .iter()
                .filter(|slot| maho_ai::auth::pool::kinds::slot_kind(slot) == Some(pool_kind))
                .map(|slot| slot.name.clone())
                .collect();
            let in_use = kind_label(in_use_kind);
            notices.push(AuthNotice {
                // Slot names, never key material: a new unused login gets a new id and is shown again.
                id: format!("{provider}:{}:{}", if kind == CredentialKind::Oauth { "oauth" } else { "api_key" }, names.join(",")),
                provider: provider.clone(),
                message: format!(
                    "{provider}: an {} saved earlier is stored next to your {in_use} but is never used; the {in_use} stays in use. It is still in auth.json ({}); to switch to it, save it again with /login (the {in_use} is backed up first).",
                    kind_label(kind),
                    names.join(", "),
                ),
                repeats: false,
            });
        }
    }
    notices
}

fn is_valid_claude_dir_id(dir_id: &str) -> bool {
    dir_id.len() == 32
        && dir_id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// One notice, at every start, while Claude subscription accounts from the retired sign-in still
/// need a sign-in again (senpi#4436); it repeats until signed in again or removed, so it is never
/// marked seen.
pub fn sign_in_required_notices(data: &AuthStorageData) -> Vec<AuthNotice> {
    let Some(accounts) = data
        .get("anthropic-subscription")
        .and_then(|entry| entry.get("accounts"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut legacy_names: Vec<String> = Vec::new();
    let mut expired_names: Vec<String> = Vec::new();
    let mut all_names: Vec<String> = Vec::new();
    for slot in accounts {
        let Some(obj) = slot.as_object() else {
            continue;
        };
        if obj.get("store").and_then(Value::as_str) != Some("claude-cli") {
            continue;
        }
        let Some(name) = obj.get("name").and_then(Value::as_str) else {
            continue;
        };
        match obj.get("signInRequired").and_then(Value::as_str) {
            Some("legacy_sign_in_retired") => {
                legacy_names.push(name.to_owned());
                all_names.push(name.to_owned());
            }
            Some("login_expired") => {
                expired_names.push(name.to_owned());
                all_names.push(name.to_owned());
            }
            None => {
                let valid = obj
                    .get("dirId")
                    .and_then(Value::as_str)
                    .is_some_and(is_valid_claude_dir_id);
                if !valid {
                    expired_names.push(name.to_owned());
                    all_names.push(name.to_owned());
                }
            }
            Some(_) => {}
        }
    }
    if all_names.is_empty() {
        return Vec::new();
    }
    let mut parts = Vec::new();
    if !legacy_names.is_empty() {
        parts.push(format!(
            "Claude sign-in changed. Sign in again with Claude to keep using: {}. Run /login anthropic-subscription.",
            legacy_names.join(", ")
        ));
    }
    if !expired_names.is_empty() {
        parts.push(format!(
            "Claude sign-in expired. Sign in again with Claude to keep using: {}. Run /login anthropic-subscription.",
            expired_names.join(", ")
        ));
    }
    vec![AuthNotice {
        id: format!(
            "anthropic-subscription:sign-in-required:{}",
            all_names.join(",")
        ),
        provider: "anthropic-subscription".to_owned(),
        message: parts.join(" "),
        repeats: true,
    }]
}

/// What a login that replaced a credential of the other kind tells the user (senpi#3448, #3486).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialReplacement {
    pub replaced: CredentialKind,
    pub backup_path: Option<String>,
}

pub fn describe_credential_replacement(
    provider: &str,
    replacement: &CredentialReplacement,
) -> String {
    let location = match &replacement.backup_path {
        Some(path) => format!(" It is saved in {path}"),
        None => " It was not backed up".to_owned(),
    };
    format!(
        "Your {} for {provider} was replaced by this login.{location}; to switch back, log in with it again.",
        kind_label(replacement.replaced)
    )
}

pub fn credential_key(credential: &Value) -> Option<&str> {
    credential.get("key").and_then(Value::as_str)
}

pub fn credential_env(credential: &Value) -> Option<HashMap<String, String>> {
    let env = credential.get("env")?.as_object()?;
    let mut out = HashMap::new();
    for (key, value) in env {
        out.insert(key.clone(), value.as_str()?.to_owned());
    }
    Some(out)
}

/// senpi `validateReadOnlyAuthData`: the read-only store refuses an unknown type or a malformed credential.
/// The mutable store reads with `parse_auth_document` instead (auth_store_load_error.rs).
fn validate_credential(provider_id: &str, credential: &Value) -> Result<(), String> {
    let Some(object) = credential.as_object() else {
        return Err(format!(
            "Invalid auth.json credential for provider \"{provider_id}\""
        ));
    };
    // A key object must be exactly a reference shape (senpi#3858 `assertCredentialReferences`).
    crate::auth_credential_values::assert_credential_references(provider_id, credential)
        .map_err(|error| error.to_string())?;
    match object.get("type").and_then(Value::as_str) {
        Some("api_key") => {
            let key_ok = crate::auth_credential_values::is_valid_stored_key(object.get("key"));
            let env_ok = match object.get("env") {
                None => true,
                Some(Value::Object(env)) => env.values().all(Value::is_string),
                Some(_) => false,
            };
            if key_ok && env_ok {
                Ok(())
            } else {
                Err(format!(
                    "Invalid auth.json credential for provider \"{provider_id}\""
                ))
            }
        }
        Some("oauth") => {
            let access_ok = object.get("access").map(Value::is_string).unwrap_or(false);
            let refresh_ok = object.get("refresh").map(Value::is_string).unwrap_or(false);
            let expires_ok = object
                .get("expires")
                .and_then(Value::as_f64)
                .map(f64::is_finite)
                .unwrap_or(false);
            if access_ok && refresh_ok && expires_ok {
                Ok(())
            } else {
                Err(format!(
                    "Invalid auth.json credential for provider \"{provider_id}\""
                ))
            }
        }
        _ => Err(format!(
            "Invalid auth.json credential for provider \"{provider_id}\""
        )),
    }
}

pub fn parse_auth_json(content: &str) -> Result<AuthStorageData, String> {
    let parsed: Value = serde_json::from_str(strip_bom(content))
        .map_err(|error| format!("Failed to read auth.json: {error}"))?;
    let Some(object) = parsed.as_object() else {
        return Err("Invalid auth.json: expected an object".to_owned());
    };
    for (provider_id, credential) in object {
        validate_credential(provider_id, credential)?;
    }
    Ok(object.clone())
}

/// Heals pools poisoned by a build that stored a provider-owned pool's flat sentinel as a generated
/// login-N slot: such a slot resolves to sentinel material and hard-errors every request that picks it.
pub fn repair_poisoned_pool_slots(data: &AuthStorageData) -> (AuthStorageData, bool) {
    let mut repaired: Option<AuthStorageData> = None;
    for (provider_id, credential) in data {
        if !credential.is_object() {
            continue;
        }
        if let Some(healed) = repair_managed_sentinel_slots(provider_id, credential) {
            let target = repaired.get_or_insert_with(|| data.clone());
            target.insert(provider_id.clone(), healed);
        }
    }
    match repaired {
        Some(repaired) => (repaired, true),
        None => (data.clone(), false),
    }
}

/// A slot carrying the provider's `<providerId>-managed` sentinel as both access and refresh can
/// never authenticate; drop it and clear a pin that named it (senpi `repairManagedSentinelSlots`).
/// The raw JSON object is filtered in place so every other byte of the credential survives.
fn repair_managed_sentinel_slots(provider_id: &str, credential: &Value) -> Option<Value> {
    let object = credential.as_object()?;
    let accounts = object.get("accounts")?.as_array()?;
    let kept: Vec<Value> = accounts
        .iter()
        .filter(|account| {
            !serde_json::from_value::<maho_ai::auth::pool::slots::CredentialSlot>(
                (*account).clone(),
            )
            .is_ok_and(|slot| {
                maho_ai::auth::pool::slots::is_managed_sentinel_slot(provider_id, &slot)
            })
        })
        .cloned()
        .collect();
    if kept.len() == accounts.len() {
        return None;
    }
    let mut updated = object.clone();
    if let Some(pinned) = object.get("pinned").and_then(Value::as_str)
        && !kept
            .iter()
            .any(|slot| slot.get("name").and_then(Value::as_str) == Some(pinned))
    {
        updated.remove("pinned");
    }
    updated.insert("accounts".to_owned(), Value::Array(kept));
    Some(Value::Object(updated))
}

/// A write stages a fresh 0o600 file and renames it over the store, so the credential file is never
/// briefly world-readable and never half-written; a wider mode of an existing file is kept, and a
/// symlink stays a link to the replaced file. On Windows the staging file is created with a
/// protected owner-only DACL, so there is no exposure window either.
// SAFETY-DIVERGENCE(senpi packages/coding-agent/src/core/auth-storage.ts): upstream chmods 0o600 and
// has no Windows ACL handling; mhc creates auth.json with a protected owner-only DACL on Windows,
// and only a drive without file permissions keeps the file open to others, with a warning.
pub fn write_auth_file(path: &str, content: &str) -> Result<(), String> {
    let result =
        replace_auth_file(Path::new(path), content.as_bytes()).map_err(|error| error.to_string());
    let normalized = normalize_path(path, &crate::paths::PathInputOptions::default());
    invalidate_stored_credential_cache(&normalized);
    result
}

#[cfg(not(windows))]
fn replace_auth_file(path: &Path, content: &[u8]) -> std::io::Result<()> {
    let mode = (!path.exists()).then_some(AUTH_FILE_MODE);
    maho_support::replace_file(path, content, mode)
}

#[cfg(windows)]
fn replace_auth_file(path: &Path, content: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let target = maho_support::resolve_replace_target(path)?;
    let temporary = maho_support::unique_temp_path(&target);
    let result = maho_tool_child::owner_only::create_owner_only_file(&temporary)
        .and_then(|mut file| {
            file.write_all(content)?;
            file.sync_all()
        })
        .and_then(|()| maho_support::rename_over(&temporary, &target));
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// Unix applies `mode` best-effort. Windows ignores the mode bits and always makes a file
/// owner-only (protected DACL, current user SID, full control); directories are left alone.
fn set_mode(path: &str, mode: u32) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
        Ok(())
    }
    #[cfg(windows)]
    {
        let _ = mode;
        if Path::new(path).is_dir() {
            return Ok(());
        }
        maho_tool_child::owner_only::restrict_to_owner(Path::new(path))
            .map_err(|error| error.to_string())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

/// The document at `path`, or `None` when there is no file. Every other failure is an error: a store
/// taken for a missing one would be replaced by the next write, with every credential in it.
fn read_auth_file(path: &str) -> Result<Option<String>, AuthStoreLoadError> {
    read_auth_file_with_stamp(path).map(|opt| opt.map(|(text, _)| text))
}

/// Reads `path` through a single open file descriptor and captures its `fstat`-backed [`FileStamp`]
/// so any cache entry populated from the bytes matches the exact inode that was read.
fn read_auth_file_with_stamp(
    path: &str,
) -> Result<Option<(String, Option<FileStamp>)>, AuthStoreLoadError> {
    use std::io::Read;
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(AuthStoreLoadError::unreadable(error)),
    };
    let stamp = file
        .metadata()
        .ok()
        .and_then(|meta| FileStamp::from_metadata(&meta));
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(AuthStoreLoadError::unreadable)?;
    let text = decode_text(&bytes).map_err(AuthStoreLoadError::unreadable)?;
    Ok(Some((text, stamp)))
}

pub struct FileAuthStorageBackend {
    auth_path: String,
}

impl FileAuthStorageBackend {
    pub fn new(auth_path: &str) -> Self {
        Self {
            auth_path: normalize_path(auth_path, &crate::paths::PathInputOptions::default()),
        }
    }

    pub fn auth_path(&self) -> &str {
        &self.auth_path
    }

    fn ensure_parent_dir(&self) -> Result<(), String> {
        if let Some(parent) = Path::new(&self.auth_path).parent()
            && !parent.exists()
        {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            set_mode(&parent.to_string_lossy(), 0o700)?;
        }
        Ok(())
    }

    /// Only under the lock: the empty store must not land on one that another process just wrote.
    fn ensure_file_exists(&self) -> Result<(), String> {
        let exists = Path::new(&self.auth_path)
            .try_exists()
            .map_err(|error| AuthStoreLoadError::unreadable(error).message())?;
        if !exists {
            write_auth_file(&self.auth_path, "{}")?;
        } else {
            // An auth.json that predates owner-only handling (or was loosened) is tightened on open.
            #[cfg(windows)]
            set_mode(&self.auth_path, AUTH_FILE_MODE)?;
        }
        Ok(())
    }

    pub fn with_lock<T>(
        &self,
        action: impl FnOnce(Option<&str>) -> Result<(T, Option<String>), String>,
    ) -> Result<T, String> {
        self.with_lock_then(action, || Ok(()))
    }

    /// `with_lock`, with `stored` run after the new content is on disk and before the lock is released.
    pub fn with_lock_then<T>(
        &self,
        action: impl FnOnce(Option<&str>) -> Result<(T, Option<String>), String>,
        stored: impl FnOnce() -> Result<(), String>,
    ) -> Result<T, String> {
        self.ensure_parent_dir()?;
        let mut guard = acquire_lock_sync(&self.auth_path, FILE_STORAGE_SYNC_LOCK_BUDGET_MS)
            .map_err(|error: CredentialStoreBusyError| error.message())?;
        self.ensure_file_exists()?;
        let current = read_auth_file(&self.auth_path).map_err(|error| error.message())?;
        let (result, next) = action(current.as_deref())?;
        guard.assert_held()?;
        if let Some(next) = next {
            if !guard.broker_write(&next)? {
                write_auth_file(&self.auth_path, &next)?;
            } else {
                invalidate_stored_credential_cache(&self.auth_path);
            }
        }
        stored()?;
        Ok(result)
    }

    pub async fn with_lock_async<T>(
        &self,
        action: impl AsyncFnOnce(Option<&str>) -> Result<(T, Option<String>), String>,
    ) -> Result<T, String> {
        self.ensure_parent_dir()?;
        let mut guard = acquire_lock_async(&self.auth_path, FILE_STORAGE_LOCK_RETRY_BUDGET_MS)
            .await
            .map_err(|error: CredentialStoreBusyError| error.message())?;
        self.ensure_file_exists()?;
        let current = read_auth_file(&self.auth_path).map_err(|error| error.message())?;
        let (result, next) = action(current.as_deref()).await?;
        guard.assert_held()?;
        if let Some(next) = next {
            let path = self.auth_path.clone();
            tokio::task::spawn_blocking(move || {
                if !guard.broker_write(&next)? {
                    write_auth_file(&path, &next)?;
                } else {
                    invalidate_stored_credential_cache(&path);
                }
                Ok::<(), String>(())
            })
            .await
            .map_err(|error| error.to_string())??;
        }
        Ok(result)
    }

    /// Independent cross-process lock for refreshing one account slot (`<auth>.refresh-<hash>`),
    /// matching upstream `FileAuthStorageBackend.withRefreshLock` (30s budget).
    pub async fn with_refresh_lock<T>(
        &self,
        provider_id: &str,
        slot_name: &str,
        action: impl AsyncFnOnce(&mut crate::lockfile_policy::LockGuard) -> Result<T, String>,
    ) -> Result<T, String> {
        self.ensure_parent_dir()?;
        let digest = <sha2::Sha256 as sha2::Digest>::digest(
            serde_json::to_string(&(provider_id, slot_name))
                .unwrap_or_else(|_| format!("{provider_id}:{slot_name}"))
                .as_bytes(),
        );
        let refresh_path = format!("{}.refresh-{}", self.auth_path, hex::encode(digest));
        let mut guard = acquire_lock_async(&refresh_path, 30_000)
            .await
            .map_err(|error: CredentialStoreBusyError| error.message())?;
        let result = action(&mut guard).await?;
        guard.assert_held()?;
        Ok(result)
    }
}

#[derive(Default)]
pub struct InMemoryAuthStorageBackend {
    value: std::sync::Mutex<Option<String>>,
}

impl InMemoryAuthStorageBackend {
    pub fn with_lock<T>(
        &self,
        action: impl FnOnce(Option<&str>) -> Result<(T, Option<String>), String>,
    ) -> Result<T, String> {
        let mut guard = self.value.lock().expect("in-memory auth lock");
        let (result, next) = action(guard.as_deref())?;
        if let Some(next) = next {
            *guard = Some(next);
        }
        Ok(result)
    }

    pub fn content(&self) -> Option<String> {
        self.value.lock().expect("in-memory auth lock").clone()
    }
}

const AUTH_FILE_CACHE_MAX_ENTRIES: usize = 32;

/// Stat-based identity of an `auth.json` file used to validate cached parses across processes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    mtime_secs: i64,
    mtime_nanos: u32,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime_secs: i64,
    #[cfg(unix)]
    ctime_nanos: u32,
    #[cfg(not(unix))]
    created_secs: Option<i64>,
    #[cfg(not(unix))]
    created_nanos: u32,
}

#[cfg(not(unix))]
fn system_time_parts(time: std::time::SystemTime) -> (i64, u32) {
    match time.duration_since(std::time::UNIX_EPOCH) {
        Ok(duration) => (
            i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
            duration.subsec_nanos(),
        ),
        Err(error) => {
            let duration = error.duration();
            let secs = i64::try_from(duration.as_secs()).unwrap_or(i64::MAX);
            (-secs, duration.subsec_nanos())
        }
    }
}

impl FileStamp {
    fn from_metadata(meta: &std::fs::Metadata) -> Option<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(Self {
                len: meta.len(),
                mtime_secs: meta.mtime(),
                mtime_nanos: u32::try_from(meta.mtime_nsec()).unwrap_or(0),
                dev: meta.dev(),
                ino: meta.ino(),
                ctime_secs: meta.ctime(),
                ctime_nanos: u32::try_from(meta.ctime_nsec()).unwrap_or(0),
            })
        }
        #[cfg(not(unix))]
        {
            let modified = meta.modified().ok()?;
            let (mtime_secs, mtime_nanos) = system_time_parts(modified);
            let (created_secs, created_nanos) = match meta.created().ok().map(system_time_parts) {
                Some((secs, nanos)) => (Some(secs), nanos),
                None => (None, 0),
            };
            Some(Self {
                len: meta.len(),
                mtime_secs,
                mtime_nanos,
                created_secs,
                created_nanos,
            })
        }
    }

    /// Coarse 1-second filesystems (zero sub-second timestamps) cannot distinguish a same-second,
    /// same-size in-place edit via `stat` alone; bypass the cache during that second so external
    /// in-place writes are still visible immediately.
    fn is_coarse_same_second(&self) -> bool {
        #[cfg(unix)]
        let coarse = self.mtime_nanos == 0 && self.ctime_nanos == 0;
        #[cfg(not(unix))]
        let coarse = self.mtime_nanos == 0;
        if !coarse {
            return false;
        }
        let now_secs = match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            Ok(duration) => i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
            Err(_) => return true,
        };
        now_secs.saturating_sub(self.mtime_secs) <= 1
    }
}

struct CachedAuthDocument {
    stamp: FileStamp,
    data: Arc<AuthStorageData>,
    last_used: std::sync::atomic::AtomicU64,
}

static AUTH_FILE_CACHE: std::sync::LazyLock<
    std::sync::RwLock<HashMap<String, CachedAuthDocument>>,
> = std::sync::LazyLock::new(|| std::sync::RwLock::new(HashMap::new()));

static AUTH_FILE_CACHE_TICK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[cfg(test)]
static AUTH_FILE_PARSE_COUNTS: std::sync::LazyLock<std::sync::Mutex<HashMap<String, usize>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

fn next_cache_tick() -> u64 {
    AUTH_FILE_CACHE_TICK.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

fn invalidate_stored_credential_cache(normalized_path: &str) {
    let present = AUTH_FILE_CACHE
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains_key(normalized_path);
    if !present {
        return;
    }
    AUTH_FILE_CACHE
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(normalized_path);
}

fn update_stored_credential_cache(
    normalized_path: &str,
    stamp: FileStamp,
    data: Arc<AuthStorageData>,
) {
    if stamp.is_coarse_same_second() {
        invalidate_stored_credential_cache(normalized_path);
        return;
    }
    let mut cache = AUTH_FILE_CACHE
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !cache.contains_key(normalized_path)
        && cache.len() >= AUTH_FILE_CACHE_MAX_ENTRIES
        && let Some(oldest_key) = cache
            .iter()
            .min_by_key(|(_, entry)| entry.last_used.load(std::sync::atomic::Ordering::Relaxed))
            .map(|(key, _)| key.clone())
    {
        cache.remove(&oldest_key);
    }
    cache.insert(
        normalized_path.to_owned(),
        CachedAuthDocument {
            stamp,
            data,
            last_used: std::sync::atomic::AtomicU64::new(next_cache_tick()),
        },
    );
}

/// One-off synchronous read of a stored credential against an already-normalized `auth.json` path,
/// without resolving configured key values.
// PERF-DIVERGENCE(senpi packages/coding-agent/src/core/auth-storage.ts): upstream opens, reads,
// and JSON-parses `auth.json` on every provider lookup; this port validates a bounded process-wide
// parsed cache against `std::fs::metadata` (size, mtime, and dev/ino/ctime on Unix), evicting on
// missing or corrupt files and invalidating on local writes so external rotations remain visible.
pub(crate) fn read_stored_credential_normalized(
    provider_id: &str,
    normalized_path: &str,
) -> Option<Value> {
    let meta = match std::fs::metadata(normalized_path) {
        Ok(meta) => meta,
        Err(_) => {
            invalidate_stored_credential_cache(normalized_path);
            return None;
        }
    };
    if let Some(stamp) = FileStamp::from_metadata(&meta)
        && !stamp.is_coarse_same_second()
    {
        let hit = {
            let cache = AUTH_FILE_CACHE
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache
                .get(normalized_path)
                .filter(|entry| entry.stamp == stamp)
                .map(|entry| {
                    entry
                        .last_used
                        .store(next_cache_tick(), std::sync::atomic::Ordering::Relaxed);
                    Arc::clone(&entry.data)
                })
        };
        if let Some(data) = hit {
            return read_by_provider_id(&data, provider_id);
        }
    }

    let (content, fd_stamp) = match read_auth_file_with_stamp(normalized_path) {
        Ok(Some(loaded)) => loaded,
        Ok(None) | Err(_) => {
            invalidate_stored_credential_cache(normalized_path);
            return None;
        }
    };
    #[cfg(test)]
    {
        let mut counts = AUTH_FILE_PARSE_COUNTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *counts.entry(normalized_path.to_owned()).or_insert(0) += 1;
    }
    let data = match crate::auth_store_load_error::parse_auth_document(&content) {
        Ok(data) => Arc::new(data),
        Err(_) => {
            invalidate_stored_credential_cache(normalized_path);
            return None;
        }
    };
    if let Some(stamp) = fd_stamp {
        update_stored_credential_cache(normalized_path, stamp, Arc::clone(&data));
    } else {
        invalidate_stored_credential_cache(normalized_path);
    }
    read_by_provider_id(&data, provider_id)
}

/// One-off synchronous read of a stored credential, without resolving configured key values.
pub fn read_stored_credential(provider_id: &str, auth_path: &str) -> Option<Value> {
    let normalized = normalize_path(auth_path, &crate::paths::PathInputOptions::default());
    read_stored_credential_normalized(provider_id, &normalized)
}

/// Reads a record keyed by provider id, preferring the canonical key over legacy spellings.
pub fn read_by_provider_id(data: &AuthStorageData, provider_id: &str) -> Option<Value> {
    let canonical = maho_ai::legacy_provider_ids::normalize_provider_id(provider_id);
    if let Some(credential) = data.get(&canonical) {
        return Some(credential.clone());
    }
    for legacy in maho_ai::legacy_provider_ids::legacy_provider_ids_for(&canonical) {
        if let Some(credential) = data.get(legacy) {
            return Some(credential.clone());
        }
    }
    None
}

pub fn serialize_auth_data(data: &AuthStorageData) -> String {
    let mut serialized = serde_json::to_string_pretty(&Value::Object(data.clone()))
        .unwrap_or_else(|_| "{}".to_owned());
    serialized.push('\n');
    serialized
}

pub const READ_ONLY_ERROR: &str = "Read-only credential storage cannot modify auth.json";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OAuthProviderInfo {
    pub id: String,
    pub name: String,
}

struct LegacyInteraction {
    callbacks: Arc<dyn OAuthLoginCallbacks>,
    signal: AbortSignal,
}

#[async_trait::async_trait]
impl AuthInteraction for LegacyInteraction {
    fn signal(&self) -> Option<AbortSignal> {
        Some(self.signal.clone())
    }

    async fn prompt(&self, prompt: AuthPrompt) -> anyhow::Result<String> {
        match prompt.kind {
            AuthPromptKind::ManualCode {
                message,
                placeholder,
            } => {
                if let Some(fut) = self.callbacks.on_manual_code_input() {
                    Ok(fut.await)
                } else {
                    Ok(self
                        .callbacks
                        .on_prompt(OAuthPrompt {
                            message,
                            placeholder,
                            allow_empty: None,
                            signal: prompt.signal,
                        })
                        .await)
                }
            }
            AuthPromptKind::Select { message, options } => {
                let select_options = options
                    .into_iter()
                    .map(|opt| OAuthSelectOption {
                        id: opt.id,
                        label: opt.label,
                        description: opt.description,
                    })
                    .collect();
                let value = self
                    .callbacks
                    .on_select(OAuthSelectPrompt {
                        message,
                        options: select_options,
                        signal: prompt.signal,
                    })
                    .await;
                match value {
                    Some(v) => Ok(v),
                    None => Err(anyhow::anyhow!("Login cancelled")),
                }
            }
            AuthPromptKind::Text {
                message,
                placeholder,
            }
            | AuthPromptKind::Secret {
                message,
                placeholder,
            } => Ok(self
                .callbacks
                .on_prompt(OAuthPrompt {
                    message,
                    placeholder,
                    allow_empty: None,
                    signal: prompt.signal,
                })
                .await),
        }
    }

    fn notify(&self, event: AuthEvent) {
        match event {
            AuthEvent::AuthUrl { url, instructions } => {
                self.callbacks.on_auth(OAuthAuthInfo { url, instructions });
            }
            AuthEvent::DeviceCode {
                user_code,
                verification_uri,
                interval_seconds,
                expires_in_seconds,
            } => {
                self.callbacks.on_device_code(OAuthDeviceCodeInfo {
                    user_code,
                    verification_uri,
                    interval_seconds: interval_seconds.map(|v| v as u64),
                    expires_in_seconds: expires_in_seconds.map(|v| v as u64),
                });
            }
            AuthEvent::Info { message, .. } | AuthEvent::Progress { message } => {
                self.callbacks.on_progress(&message);
            }
        }
    }
}

pub struct ReadOnlyAuthStorage {
    auth_path: String,
    data: AuthStorageData,
}

impl ReadOnlyAuthStorage {
    pub fn new(auth_path: &str) -> Result<Self, String> {
        let auth_path = normalize_path(auth_path, &crate::paths::PathInputOptions::default());
        let bytes = std::fs::read(&auth_path)
            .map_err(|error| format!("Failed to read auth.json: {error}"))?;
        let content =
            decode_text(&bytes).map_err(|error| format!("Failed to read auth.json: {error}"))?;
        let data = parse_auth_json(&content)?;
        let (data, _) = repair_poisoned_pool_slots(&data);
        Ok(Self { auth_path, data })
    }

    pub fn auth_path(&self) -> &str {
        &self.auth_path
    }

    pub fn data(&self) -> &AuthStorageData {
        &self.data
    }

    pub async fn read(&self, provider_id: &str) -> Result<Option<Value>, String> {
        let Some(credential) = read_by_provider_id(&self.data, provider_id) else {
            return Ok(None);
        };
        // senpi `resolveReadOnlyCredential`: references resolve against this auth.json (senpi#3858).
        let has_reference = credential
            .get("key")
            .is_some_and(maho_ai::utils::config_reference::is_config_reference);
        if has_reference {
            return crate::auth_credential_values::resolve_read_only_credential(
                credential,
                provider_id,
                &self.auth_path,
            )
            .await
            .map(Some)
            .map_err(|error| error.to_string());
        }
        let Some(key) = credential_key(&credential) else {
            return Ok(Some(credential));
        };
        // senpi `read`: a command reference is returned unresolved (it would execute a shell),
        // everything else resolves through `resolveConfigValue`.
        if credential_kind(&credential) != Some(CredentialKind::ApiKey)
            || is_command_config_value(key)
        {
            return Ok(Some(credential));
        }
        let env = credential_env(&credential);
        let resolved = resolve_config_value(key, env.as_ref()).await;
        let mut credential = credential;
        if let Some(resolved) = resolved {
            credential["key"] = Value::from(resolved);
        }
        Ok(Some(credential))
    }

    /// senpi `ReadOnlyAuthStorage.readSlot`: only the selected slot's reference resolves.
    pub async fn read_slot(
        &self,
        provider_id: &str,
        slot_name: &str,
    ) -> Result<Option<maho_ai::auth::types::Credential>, String> {
        let credential = read_by_provider_id(&self.data, provider_id);
        let auth_path = self.auth_path.clone();
        let provider = provider_id.to_owned();
        crate::auth_credential_values::resolve_stored_slot(
            credential,
            provider_id,
            slot_name,
            Some(&self.auth_path),
            |flat| async move {
                crate::auth_credential_values::resolve_read_only_credential(
                    flat, &provider, &auth_path,
                )
                .await
            },
        )
        .await
    }

    pub fn list(&self) -> Vec<(String, CredentialKind)> {
        self.data
            .iter()
            .filter_map(|(provider_id, credential)| {
                credential_kind(credential).map(|kind| (provider_id.clone(), kind))
            })
            .collect()
    }

    pub fn modify(&self) -> Result<(), String> {
        Err(READ_ONLY_ERROR.to_owned())
    }

    pub fn delete(&self) -> Result<(), String> {
        Err(READ_ONLY_ERROR.to_owned())
    }
}

type RefreshLocks = std::sync::Mutex<HashMap<(String, String), Arc<tokio::sync::Mutex<()>>>>;

pub struct AuthStorage {
    storage: AuthStorageBackend,
    auth_path: Option<String>,
    data: std::sync::Mutex<AuthStorageData>,
    runtime_overrides: std::sync::Mutex<HashMap<String, String>>,
    extension_oauth_providers: std::sync::Mutex<HashMap<String, Arc<dyn OAuthAuth>>>,
    errors: std::sync::Mutex<Vec<String>>,
    notices: std::sync::Mutex<Vec<AuthNotice>>,
    seen_in_memory: std::sync::Mutex<std::collections::HashSet<String>>,
    taken_notices: std::sync::Mutex<std::collections::HashSet<String>>,
    replacements: std::sync::Mutex<HashMap<String, CredentialReplacement>>,
    load_error: std::sync::Mutex<Option<crate::auth_store_load_error::AuthStoreLoadError>>,
    busy_reads: std::sync::atomic::AtomicUsize,
    data_loaded: std::sync::atomic::AtomicBool,
    data_from_busy_read: std::sync::atomic::AtomicBool,
    pub(crate) account_mutation: tokio::sync::Mutex<()>,
    refresh_locks: RefreshLocks,
}

enum AuthStorageBackend {
    File(FileAuthStorageBackend),
    InMemory(InMemoryAuthStorageBackend),
}

impl AuthStorage {
    pub fn create(auth_path: &str) -> Self {
        let normalized = normalize_path(auth_path, &crate::paths::PathInputOptions::default());
        let storage = Self {
            storage: AuthStorageBackend::File(FileAuthStorageBackend::new(&normalized)),
            auth_path: Some(normalized),
            data: std::sync::Mutex::new(AuthStorageData::new()),
            runtime_overrides: std::sync::Mutex::new(HashMap::new()),
            extension_oauth_providers: std::sync::Mutex::new(HashMap::new()),
            errors: std::sync::Mutex::new(Vec::new()),
            notices: std::sync::Mutex::new(Vec::new()),
            seen_in_memory: std::sync::Mutex::new(std::collections::HashSet::new()),
            taken_notices: std::sync::Mutex::new(std::collections::HashSet::new()),
            replacements: std::sync::Mutex::new(HashMap::new()),
            load_error: std::sync::Mutex::new(None),
            busy_reads: std::sync::atomic::AtomicUsize::new(0),
            data_loaded: std::sync::atomic::AtomicBool::new(false),
            data_from_busy_read: std::sync::atomic::AtomicBool::new(false),
            account_mutation: tokio::sync::Mutex::new(()),
            refresh_locks: std::sync::Mutex::new(HashMap::new()),
        };
        storage.reload();
        storage
    }

    pub fn prepare_facts_auth_file(auth_path: &str) -> Result<(), String> {
        let backend = FileAuthStorageBackend::new(auth_path);
        backend.ensure_parent_dir()?;
        let _guard = acquire_lock_sync(&backend.auth_path, FILE_STORAGE_SYNC_LOCK_BUDGET_MS)
            .map_err(|error: CredentialStoreBusyError| error.message())?;
        backend.ensure_file_exists()
    }

    pub fn create_default() -> Self {
        Self::create(
            &Path::new(&get_agent_dir())
                .join("auth.json")
                .to_string_lossy(),
        )
    }

    pub fn in_memory(data: AuthStorageData) -> Self {
        let backend = InMemoryAuthStorageBackend::default();
        let _ = backend.with_lock(|_| Ok(((), Some(serialize_auth_data(&data)))));
        let storage = Self {
            storage: AuthStorageBackend::InMemory(backend),
            auth_path: None,
            data: std::sync::Mutex::new(AuthStorageData::new()),
            runtime_overrides: std::sync::Mutex::new(HashMap::new()),
            extension_oauth_providers: std::sync::Mutex::new(HashMap::new()),
            errors: std::sync::Mutex::new(Vec::new()),
            notices: std::sync::Mutex::new(Vec::new()),
            seen_in_memory: std::sync::Mutex::new(std::collections::HashSet::new()),
            taken_notices: std::sync::Mutex::new(std::collections::HashSet::new()),
            replacements: std::sync::Mutex::new(HashMap::new()),
            load_error: std::sync::Mutex::new(None),
            busy_reads: std::sync::atomic::AtomicUsize::new(0),
            data_loaded: std::sync::atomic::AtomicBool::new(false),
            data_from_busy_read: std::sync::atomic::AtomicBool::new(false),
            account_mutation: tokio::sync::Mutex::new(()),
            refresh_locks: std::sync::Mutex::new(HashMap::new()),
        };
        storage.reload();
        storage
    }

    pub fn storage_path(&self) -> Option<&str> {
        self.auth_path.as_deref()
    }

    pub(crate) fn refresh_lock(
        &self,
        provider_id: &str,
        slot_name: &str,
    ) -> Arc<tokio::sync::Mutex<()>> {
        self.refresh_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry((provider_id.to_owned(), slot_name.to_owned()))
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// Why the store could not be loaded on its last read, or `None` once any read or write finds
    /// it good again (senpi#4413).
    pub fn get_load_error(&self) -> Option<crate::auth_store_load_error::AuthStoreLoadError> {
        self.load_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn is_credential_store_busy(&self) -> bool {
        self.data_from_busy_read
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn get_busy_read_count(&self) -> usize {
        self.busy_reads.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// While another process holds `auth.json`'s lock and this store has never loaded, fills its
    /// credentials from the file read without the lock (#6841).
    pub async fn read_while_busy(&self) {
        if !self.is_credential_store_busy()
            || self.data_loaded.load(std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        let Some(auth_path) = self.auth_path.clone() else {
            return;
        };
        let timeout = std::time::Duration::from_millis(FILE_STORAGE_SYNC_LOCK_BUDGET_MS);
        let Ok(Ok(Ok(Some(content)))) = tokio::time::timeout(
            timeout,
            tokio::task::spawn_blocking(move || read_auth_file(&auth_path)),
        )
        .await
        else {
            return;
        };
        if let Ok((data, _, _)) = Self::parse_storage_content(Some(&content))
            && self.is_credential_store_busy()
            && !self.data_loaded.load(std::sync::atomic::Ordering::SeqCst)
        {
            *self
                .data
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = data;
        }
    }

    /// Holds the backend's per-slot refresh lock across a token exchange (senpi#6849 / refresh lock).
    pub async fn with_refresh_lock<T>(
        &self,
        provider_id: &str,
        slot_name: &str,
        action: impl AsyncFnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        match &self.storage {
            AuthStorageBackend::File(backend) => {
                backend
                    .with_refresh_lock(provider_id, slot_name, async move |_| action().await)
                    .await
            }
            AuthStorageBackend::InMemory(_) => action().await,
        }
    }

    pub fn errors(&self) -> Vec<String> {
        self.errors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Take every recorded load/refresh error, leaving none behind (senpi `drainErrors`).
    pub fn drain_errors(&self) -> Vec<String> {
        std::mem::take(
            &mut *self
                .errors
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    fn lock_set<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn seen_notices_path(&self) -> Option<std::path::PathBuf> {
        let auth_path = self.auth_path.as_deref()?;
        Some(
            Path::new(auth_path)
                .parent()
                .unwrap_or_else(|| Path::new(""))
                .join("auth-notices-seen.json"),
        )
    }

    fn seen_notice_ids(&self) -> std::collections::HashSet<String> {
        let Some(path) = self.seen_notices_path() else {
            return Self::lock_set(&self.seen_in_memory).clone();
        };
        let Ok(text) = std::fs::read_to_string(path) else {
            return std::collections::HashSet::new();
        };
        match serde_json::from_str::<Value>(&text) {
            Ok(Value::Array(ids)) => ids
                .iter()
                .filter_map(|id| id.as_str().map(str::to_owned))
                .collect(),
            _ => std::collections::HashSet::new(),
        }
    }

    /// Credential notices not yet marked seen; a changed problem gets a new id and shows again.
    pub fn pending_notices(&self) -> Vec<AuthNotice> {
        let seen = self.seen_notice_ids();
        Self::lock_set(&self.notices)
            .iter()
            .filter(|notice| notice.repeats || !seen.contains(&notice.id))
            .cloned()
            .collect()
    }

    /// Hands out each pending notice once per process (senpi#3486). With `persist_seen` the notices are
    /// also recorded as seen; a run nobody reads (RPC) leaves them pending.
    pub fn take_pending_notices(&self, persist_seen: bool) -> Vec<AuthNotice> {
        let taken: Vec<AuthNotice> = {
            let mut already = Self::lock_set(&self.taken_notices);
            self.pending_notices()
                .into_iter()
                .filter(|notice| already.insert(notice.id.clone()))
                .collect()
        };
        if persist_seen {
            let ids: Vec<String> = taken.iter().map(|notice| notice.id.clone()).collect();
            self.mark_notices_seen(&ids);
        }
        taken
    }

    /// Records notices as shown. Ids of problems that no longer exist are dropped. A failed write never
    /// aborts startup: it is recorded as an error and the notice may be shown once more.
    pub fn mark_notices_seen(&self, ids: &[String]) {
        if ids.is_empty() {
            return;
        }
        let Some(path) = self.seen_notices_path() else {
            Self::lock_set(&self.seen_in_memory).extend(ids.iter().cloned());
            return;
        };
        let current: std::collections::HashSet<String> = Self::lock_set(&self.notices)
            .iter()
            .map(|notice| notice.id.clone())
            .collect();
        let mut seen: Vec<String> = Vec::new();
        for id in self
            .seen_notice_ids()
            .into_iter()
            .chain(ids.iter().cloned())
        {
            if current.contains(&id) && !seen.contains(&id) {
                seen.push(id);
            }
        }
        seen.sort();
        let path_text = path.to_string_lossy().into_owned();
        let body = serde_json::to_string_pretty(&seen).unwrap_or_else(|_| "[]".to_owned());
        if let Err(reason) = write_auth_file(&path_text, &body) {
            Self::lock_set(&self.errors).push(format!(
                "Could not record which credential notices were shown ({path_text}): {reason}. They may be shown again on the next start; check that the file is writable."
            ));
        }
    }

    /// The last replacement a login made for this provider, once; the caller shows it to the user.
    pub fn take_replacement(&self, provider: &str) -> Option<CredentialReplacement> {
        Self::lock_set(&self.replacements).remove(provider)
    }

    /// A login of the other kind replaces the provider's credential: back the previous bytes up first
    /// and remember the replacement for `take_replacement`. Loading never switches which credential bills.
    fn note_replacement(
        &self,
        provider: &str,
        previous: Option<&Value>,
        next: &Value,
        content: Option<&str>,
    ) -> Option<CredentialReplacement> {
        let previous_kind = credential_kind(previous?)?;
        if credential_kind(next) == Some(previous_kind) {
            return None;
        }
        let replacement = CredentialReplacement {
            replaced: previous_kind,
            backup_path: backup_auth_file(self.auth_path.as_deref(), content),
        };
        Self::lock_set(&self.replacements).insert(provider.to_owned(), replacement.clone());
        Some(replacement)
    }

    fn parse_storage_content(
        content: Option<&str>,
    ) -> Result<(AuthStorageData, bool, bool), String> {
        let Some(content) = content else {
            return Ok((AuthStorageData::new(), false, false));
        };
        // senpi `parseStorageContent` reads with `parseAuthDocument`: only the read-only store validates entries.
        let parsed = crate::auth_store_load_error::parse_auth_document(content)
            .map_err(|error| error.message())?;
        let (repaired, repaired_flag) = repair_poisoned_pool_slots(&parsed);
        let (migrated, migrated_flag) = migrate_legacy_provider_keys(&repaired);
        Ok((migrated, repaired_flag, migrated_flag))
    }

    /// Reload credentials from storage; a written repair or migration invalidates the revision.
    pub fn reload(&self) {
        let _ = self.reload_checking_busy();
    }

    /// Reload credentials from storage, returning `true` when `auth.json` could not be locked
    /// because another writer held the lock.
    pub fn reload_checking_busy(&self) -> bool {
        let mut skipped = None;
        let mut parsed_ok = false;
        let mut parse_load_error: Option<crate::auth_store_load_error::AuthStoreLoadError> = None;
        let mut is_busy_err = false;
        let result: Result<(AuthStorageData, bool, bool), String> = match &self.storage {
            AuthStorageBackend::File(backend) => {
                let mut acquire_and_read = || -> Result<(AuthStorageData, bool, bool), String> {
                    backend.ensure_parent_dir()?;
                    let mut guard = match acquire_lock_sync(
                        &backend.auth_path,
                        FILE_STORAGE_SYNC_LOCK_BUDGET_MS,
                    ) {
                        Ok(guard) => guard,
                        Err(busy) => {
                            is_busy_err = true;
                            return Err(busy.message());
                        }
                    };
                    backend.ensure_file_exists()?;
                    let loaded =
                        read_auth_file_with_stamp(&backend.auth_path).and_then(|current| {
                            let (current, stamp) = match current {
                                Some((text, stamp)) => (text, stamp),
                                None => ("{}".to_owned(), None),
                            };
                            crate::auth_store_load_error::parse_auth_document(&current)
                                .map(|doc| (current, stamp, doc))
                        });
                    let (current, file_stamp, doc) = match loaded {
                        Ok(loaded) => loaded,
                        Err(load_err) => {
                            invalidate_stored_credential_cache(&backend.auth_path);
                            let msg = load_err.message();
                            parse_load_error = Some(load_err);
                            return Err(msg);
                        }
                    };
                    let (repaired_data, repaired) = repair_poisoned_pool_slots(&doc);
                    let (migrated_data, migrated_flag) =
                        migrate_legacy_provider_keys(&repaired_data);
                    let moved = crate::anthropic_legacy_sign_out::sign_out_legacy_claude_logins(
                        &migrated_data,
                    );
                    let data = moved.data;
                    let migrated = migrated_flag || moved.migrated;
                    parsed_ok = true;
                    skipped = moved.skipped;
                    if migrated {
                        backup_auth_file(self.auth_path.as_deref(), Some(&current));
                    }
                    guard.assert_held()?;
                    if repaired || migrated {
                        let next = serialize_auth_data(&data);
                        if !guard.broker_write(&next)? {
                            write_auth_file(&backend.auth_path, &next)?;
                        } else {
                            invalidate_stored_credential_cache(&backend.auth_path);
                        }
                    } else if let Some(stamp) = file_stamp {
                        // PERF-DIVERGENCE(senpi packages/coding-agent/src/core/auth-storage.ts):
                        // seed the stat-validated read cache from the initial locked load so the
                        // startup availability refresh does not re-open and re-parse auth.json.
                        update_stored_credential_cache(
                            &backend.auth_path,
                            stamp,
                            Arc::new(data.clone()),
                        );
                    }
                    Ok((data, repaired, migrated))
                };
                acquire_and_read()
            }
            AuthStorageBackend::InMemory(backend) => backend.with_lock(|current| {
                let (data, repaired, migrated, moved_skip) = match current {
                    None => (AuthStorageData::new(), false, false, None),
                    Some(text) => {
                        let doc = match crate::auth_store_load_error::parse_auth_document(text) {
                            Ok(doc) => doc,
                            Err(load_err) => {
                                let msg = load_err.message();
                                parse_load_error = Some(load_err);
                                return Err(msg);
                            }
                        };
                        let (repaired_data, repaired_flag) = repair_poisoned_pool_slots(&doc);
                        let (migrated_data, migrated_flag) =
                            migrate_legacy_provider_keys(&repaired_data);
                        let moved = crate::anthropic_legacy_sign_out::sign_out_legacy_claude_logins(
                            &migrated_data,
                        );
                        (
                            moved.data,
                            repaired_flag,
                            migrated_flag || moved.migrated,
                            moved.skipped,
                        )
                    }
                };
                parsed_ok = true;
                skipped = moved_skip;
                Ok(((data, repaired, migrated), None))
            }),
        };
        if let Some(reason) = skipped {
            let message = format!(
                "A Claude login in auth.json was left unchanged because {reason}. Claude logins from the old sign-in are no longer used; sign in again with Claude: run /login anthropic-subscription."
            );
            let mut errors = self
                .errors
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !errors.contains(&message) {
                errors.push(message);
            }
        }
        match result {
            Ok((data, _, _)) => {
                let mut notices = unused_login_notices(&data);
                notices.extend(sign_in_required_notices(&data));
                *Self::lock_set(&self.notices) = notices;
                *self
                    .data
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = data;
                self.data_loaded
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                self.data_from_busy_read
                    .store(false, std::sync::atomic::Ordering::SeqCst);
                *self
                    .load_error
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                false
            }
            Err(error) => {
                if !parsed_ok {
                    let described = crate::auth_store_load_error::describe_auth_store_load_failure(
                        parse_load_error.as_ref(),
                        None,
                        is_busy_err,
                        false,
                        None,
                    );
                    let mut guard = self
                        .load_error
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let repeated = described.is_some() && *guard == described;
                    if let Some(err) = described {
                        *guard = Some(err);
                    }
                    drop(guard);
                    if !repeated {
                        self.errors
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(error);
                    }
                    if is_busy_err && !self.data_loaded.load(std::sync::atomic::Ordering::SeqCst) {
                        self.busy_reads
                            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        self.data_from_busy_read
                            .store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                } else {
                    self.errors
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(error);
                }
                is_busy_err
            }
        }
    }

    pub fn set_runtime_api_key(&self, provider: &str, api_key: &str) {
        self.runtime_overrides
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(provider.to_owned(), api_key.to_owned());
    }

    pub fn remove_runtime_api_key(&self, provider: &str) {
        self.runtime_overrides
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(provider);
    }

    /// Whether a non-persistent runtime API key is set for the provider. senpi's
    /// `getProviderAuthStatus` reports `source: "runtime"` for exactly this case.
    pub fn has_runtime_api_key(&self, provider: &str) -> bool {
        self.runtime_overrides
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(provider)
    }

    /// The non-persistent runtime API key for a provider, if one is set.
    pub fn runtime_api_key(&self, provider: &str) -> Option<String> {
        self.runtime_overrides
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(provider)
            .cloned()
    }

    pub fn get(&self, provider: &str) -> Option<Value> {
        read_by_provider_id(
            &self
                .data
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            provider,
        )
    }

    pub fn get_provider_env(&self, provider: &str) -> Option<HashMap<String, String>> {
        credential_env(&self.get(provider)?)
    }

    /// The API key for a provider: runtime override, then stored credential, then the environment.
    pub async fn get_api_key(&self, provider: &str) -> Option<String> {
        if let Some(runtime) = self
            .runtime_overrides
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(provider)
            .cloned()
        {
            return Some(runtime);
        }
        if let Some(credential) = self.get(provider)
            && let Some(key) = credential_key(&credential)
        {
            if !is_command_config_value(key) {
                return Some(key.to_owned());
            }
            let env = credential_env(&credential);
            if let Some(resolved) = resolve_config_value(key, env.as_ref()).await {
                return Some(resolved);
            }
        }
        maho_ai::env_api_keys::get_env_api_key(provider, None)
    }

    /// senpi `list`: stored credential metadata, with every runtime-override provider reported as
    /// an api-key entry (replacing any stored entry for that provider in place).
    pub fn list(&self) -> Vec<(String, CredentialKind)> {
        let mut entries: Vec<(String, CredentialKind)> = self
            .data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter_map(|(provider_id, credential)| {
                credential_kind(credential).map(|kind| (provider_id.clone(), kind))
            })
            .collect();
        let mut runtime: Vec<String> = self
            .runtime_overrides
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect();
        runtime.sort();
        for provider_id in runtime {
            match entries.iter_mut().find(|(id, _)| *id == provider_id) {
                Some(entry) => entry.1 = CredentialKind::ApiKey,
                None => entries.push((provider_id, CredentialKind::ApiKey)),
            }
        }
        entries
    }

    /// Stores a credential for a provider; a None value deletes the entry.
    pub fn set(&self, provider_id: &str, credential: Option<Value>) -> Result<(), String> {
        self.set_noting_replacement(provider_id, credential)
            .map(|_| ())
    }

    /// `set` that reports a replaced credential of the other kind (senpi#3448): the previous bytes are
    /// backed up first and the replacement is kept for `take_replacement`.
    pub fn set_noting_replacement(
        &self,
        provider_id: &str,
        credential: Option<Value>,
    ) -> Result<Option<CredentialReplacement>, String> {
        let mut cached = self
            .data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        type Applied = (
            (AuthStorageData, Option<CredentialReplacement>),
            Option<String>,
        );
        let apply = |current: Option<&str>| -> Result<Applied, String> {
            let (mut data, _, _) = Self::parse_storage_content(current)?;
            let mut replacement = None;
            match &credential {
                Some(value) => {
                    replacement =
                        self.note_replacement(provider_id, data.get(provider_id), value, current);
                    data.insert(provider_id.to_owned(), value.clone());
                }
                None => {
                    data.remove(provider_id);
                }
            }
            let serialized = serialize_auth_data(&data);
            Ok(((data, replacement), Some(serialized)))
        };
        let outcome = match &self.storage {
            AuthStorageBackend::File(backend) => backend.with_lock(apply),
            AuthStorageBackend::InMemory(backend) => backend.with_lock(apply),
        };
        match outcome {
            Ok((data, replacement)) => {
                *cached = data;
                *self
                    .load_error
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                Ok(replacement)
            }
            Err(error) => {
                self.errors
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(error.clone());
                Err(error)
            }
        }
    }

    /// Atomically appends a completed OAuth login to the provider's credential pool.
    /// The receipt is returned only after the serialized auth.json write succeeds.
    pub async fn append_oauth_account(
        &self,
        provider_id: &str,
        credential: OAuthCredential,
        signal: Option<AbortSignal>,
    ) -> Result<Option<AccountLoginReceipt>, String> {
        self.append_login_account(provider_id, Credential::OAuth(credential), signal)
            .await
    }

    /// senpi `Models.login`'s `credentials.modify(appendLoginSlot)`: appends a completed api-key
    /// or OAuth login to the provider's credential pool (`login-N` beside existing slots). The
    /// receipt is returned only after the serialized auth.json write succeeds.
    pub async fn append_login_account(
        &self,
        provider_id: &str,
        flat: Credential,
        signal: Option<AbortSignal>,
    ) -> Result<Option<AccountLoginReceipt>, String> {
        let _mutation = self.account_mutation.lock().await;
        if let Some(signal) = &signal {
            signal.throw_if_aborted().map_err(|reason| reason.message)?;
        }
        let mut receipt = None;
        let apply = |current: Option<&str>| -> Result<(AuthStorageData, Option<String>), String> {
            if let Some(signal) = &signal {
                signal.throw_if_aborted().map_err(|reason| reason.message)?;
            }
            let (mut data, _, _) = Self::parse_storage_content(current)?;
            let raw_content = current;
            let stored_value = data.get(provider_id).cloned();
            // A pool holds one kind: a login of the other kind replaces the credential instead of
            // joining it as a slot nothing can project (senpi#3448); the replaced bytes are backed up.
            let flat_kind = match flat {
                Credential::OAuth(_) => CredentialKind::Oauth,
                _ => CredentialKind::ApiKey,
            };
            let replaces = stored_value
                .as_ref()
                .and_then(credential_kind)
                .is_some_and(|kind| kind != flat_kind);
            if replaces {
                let probe = serde_json::json!({ "type": if flat_kind == CredentialKind::Oauth { "oauth" } else { "api_key" } });
                self.note_replacement(provider_id, stored_value.as_ref(), &probe, raw_content);
            }
            let current = stored_value
                .filter(|_| !replaces)
                .map(|value| {
                    serde_json::from_value::<maho_ai::auth::pool::slots::PooledCredential>(value)
                        .map_err(|error| error.to_string())
                })
                .transpose()?;
            let pooled = maho_ai::auth::pool::slots::PooledCredential::from(flat.clone());
            let next =
                maho_ai::auth::pool::slots::append_login_slot(current, pooled, |name, origin| {
                    receipt = Some(AccountLoginReceipt {
                        provider_id: provider_id.to_owned(),
                        name: name.to_owned(),
                        origin: match origin {
                            maho_ai::auth::pool::slots::LoginSlotOrigin::Generated => {
                                AccountLoginOrigin::Generated
                            }
                            maho_ai::auth::pool::slots::LoginSlotOrigin::Provider => {
                                AccountLoginOrigin::Provider
                            }
                        },
                    });
                })?;
            let stored = serde_json::to_value(maho_ai::auth::pool::login_id::stamp_login(
                next.to_stored_credential(),
            ))
            .map_err(|error| error.to_string())?;
            data.insert(provider_id.to_owned(), stored);
            Ok((data.clone(), Some(serialize_auth_data(&data))))
        };
        let mut cached = self
            .data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let result: Result<AuthStorageData, String> = match &self.storage {
            AuthStorageBackend::File(backend) => backend.with_lock(apply),
            AuthStorageBackend::InMemory(backend) => backend.with_lock(apply),
        };
        match result {
            Ok(data) => {
                *cached = data;
                *self
                    .load_error
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                Ok(receipt)
            }
            Err(error) => {
                self.errors
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(error.clone());
                Err(error)
            }
        }
    }

    /// senpi `modify`: reads the provider's stored credential, runs `f`, and writes the result in one
    /// critical section under the auth.json file lock, so a credential rotated by another process
    /// between the read and the write cannot be overwritten. `f` returning `None` leaves the entry
    /// unchanged and yields the current value.
    pub async fn modify_credential<F, Fut>(
        &self,
        provider_id: &str,
        f: F,
    ) -> Result<Option<Value>, String>
    where
        F: FnOnce(Option<Value>) -> Fut,
        Fut: std::future::Future<Output = Result<Option<Value>, String>>,
    {
        self.mutate_credential(provider_id, f, false).await
    }

    /// Mutates the latest stored credential, deleting on `None`, under the account and file locks.
    /// Unlike `modify_credential`, this method acquires `account_mutation` itself.
    ///
    /// # Errors
    /// Returns storage, serialization, or callback errors without committing a callback failure.
    pub async fn modify_or_delete_credential<F, Fut>(
        &self,
        provider_id: &str,
        f: F,
    ) -> Result<Option<Value>, String>
    where
        F: FnOnce(Option<Value>) -> Fut,
        Fut: std::future::Future<Output = Result<Option<Value>, String>>,
    {
        let _mutation = self.account_mutation.lock().await;
        self.mutate_credential(provider_id, f, true).await
    }

    async fn mutate_credential<F, Fut>(
        &self,
        provider_id: &str,
        f: F,
        delete_on_none: bool,
    ) -> Result<Option<Value>, String>
    where
        F: FnOnce(Option<Value>) -> Fut,
        Fut: std::future::Future<Output = Result<Option<Value>, String>>,
    {
        let outcome: Result<(AuthStorageData, Option<Value>), String> = match &self.storage {
            AuthStorageBackend::File(backend) => {
                backend
                    .with_lock_async(async move |current| {
                        let (mut data, _, _) = Self::parse_storage_content(current)?;
                        let existing = read_by_provider_id(&data, provider_id);
                        let Some(next) = f(existing.clone()).await? else {
                            if delete_on_none {
                                data.remove(provider_id);
                                let serialized = serialize_auth_data(&data);
                                return Ok(((data, None), Some(serialized)));
                            }
                            return Ok(((data, existing), None));
                        };
                        self.note_replacement(provider_id, existing.as_ref(), &next, current);
                        data.insert(provider_id.to_owned(), next.clone());
                        let serialized = serialize_auth_data(&data);
                        Ok(((data, Some(next)), Some(serialized)))
                    })
                    .await
            }
            AuthStorageBackend::InMemory(backend) => {
                let content = backend.content();
                match Self::parse_storage_content(content.as_deref()) {
                    Err(error) => Err(error),
                    Ok((mut data, _, _)) => {
                        let existing = read_by_provider_id(&data, provider_id);
                        match f(existing.clone()).await {
                            Err(error) => Err(error),
                            Ok(None) if delete_on_none => {
                                data.remove(provider_id);
                                let serialized = serialize_auth_data(&data);
                                backend
                                    .with_lock(|_| Ok(((), Some(serialized))))
                                    .map(|()| (data, None))
                            }
                            Ok(None) => Ok((data, existing)),
                            Ok(Some(next)) => {
                                self.note_replacement(
                                    provider_id,
                                    existing.as_ref(),
                                    &next,
                                    content.as_deref(),
                                );
                                data.insert(provider_id.to_owned(), next.clone());
                                let serialized = serialize_auth_data(&data);
                                backend
                                    .with_lock(|_| Ok(((), Some(serialized))))
                                    .map(|()| (data, Some(next)))
                            }
                        }
                    }
                }
            }
        };
        match outcome {
            Ok((data, result)) => {
                *self
                    .data
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = data;
                *self
                    .load_error
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                Ok(result)
            }
            Err(error) => {
                self.errors
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(error.clone());
                Err(error)
            }
        }
    }

    /// senpi `delete`: drops the runtime override as well as the stored credential.
    pub fn delete(&self, provider_id: &str) -> Result<(), String> {
        self.remove_runtime_api_key(provider_id);
        self.set(provider_id, None)
    }

    pub fn set_many(&mut self, credentials: &[(String, Value)]) -> Result<(), String> {
        for (provider_id, credential) in credentials {
            self.set(provider_id, Some(credential.clone()))?;
        }
        Ok(())
    }

    pub fn has(&self, provider_id: &str) -> bool {
        self.get(provider_id).is_some()
    }

    pub fn set_cached(&mut self, provider_id: &str, credential: Value) {
        self.data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(provider_id.to_owned(), credential);
    }

    /// Records the file revision the in-memory snapshot was read from.
    pub fn revision(&self) -> Option<String> {
        self.auth_path
            .as_deref()
            .and_then(get_file_content_revision)
    }

    pub fn register_oauth_provider(&self, provider_id: &str, oauth: Arc<dyn OAuthAuth>) {
        self.extension_oauth_providers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(provider_id.to_string(), oauth);
    }

    pub fn unregister_oauth_provider(&self, provider_id: &str) {
        self.extension_oauth_providers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(provider_id);
    }

    pub fn get_oauth_providers(
        &self,
    ) -> Result<Vec<OAuthProviderInfo>, maho_ai::models::ModelsError> {
        let dynamic = self
            .extension_oauth_providers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut results: Vec<OAuthProviderInfo> = dynamic
            .iter()
            .map(|(id, oauth)| OAuthProviderInfo {
                id: id.clone(),
                name: oauth.name().to_string(),
            })
            .collect();
        // senpi `getOAuthProviders`: builtins are every builtin provider that declares OAuth, named
        // by that OAuth method (so Radius is included and names match the login flow).
        for provider in maho_ai::providers::all::builtin_providers()? {
            let Some(oauth) = provider.auth().and_then(|auth| auth.oauth.as_ref()) else {
                continue;
            };
            if !dynamic.contains_key(provider.id()) {
                results.push(OAuthProviderInfo {
                    id: provider.id().to_owned(),
                    name: oauth.name().to_owned(),
                });
            }
        }
        Ok(results)
    }

    pub async fn login(
        &self,
        provider_id: &str,
        callbacks: Arc<dyn OAuthLoginCallbacks>,
    ) -> Result<(), String> {
        let dynamic = self
            .extension_oauth_providers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(provider_id)
            .cloned();
        let oauth = match dynamic {
            Some(flow) => flow,
            None => maho_ai::auth::oauth::load::load_builtin_oauth(provider_id)
                .await
                .map_err(|err| err.to_string())?
                .ok_or_else(|| format!("Unknown OAuth provider: {provider_id}"))?,
        };
        let signal = callbacks
            .signal()
            .unwrap_or_else(|| AbortController::new().signal());
        let interaction = ProviderAuthInteraction::new(
            signal.clone(),
            Arc::new(LegacyInteraction { callbacks, signal }),
        );
        let credential = oauth
            .login(&interaction)
            .await
            .map_err(|err| err.to_string())?;
        let val =
            serde_json::to_value(Credential::OAuth(credential)).map_err(|err| err.to_string())?;
        self.set(provider_id, Some(val))
    }

    pub async fn oauth_login(
        &self,
        provider_id: &str,
        callbacks: Arc<dyn OAuthLoginCallbacks>,
    ) -> Result<(), String> {
        self.login(provider_id, callbacks).await
    }

    pub fn logout(&self, provider: &str) -> Result<(), String> {
        self.runtime_overrides
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(provider);
        self.delete(provider)
    }

    pub fn oauth_logout(&self, provider: &str) -> Result<(), String> {
        self.logout(provider)
    }
}
/// One-shot auth.json provider-key migration for the provider rename: a credential stored under a
/// legacy provider id is rewritten under its canonical id, moved VERBATIM. Completion is derived
/// from the data, not a marker, so an older binary re-introducing a legacy key still migrates.
pub fn migrate_legacy_provider_keys(data: &AuthStorageData) -> (AuthStorageData, bool) {
    let mut next: Option<AuthStorageData> = None;
    for (legacy_id, canonical_id) in maho_ai::legacy_provider_ids::LEGACY_PROVIDER_IDS {
        let Some(legacy) = data.get(*legacy_id) else {
            continue;
        };
        if !legacy.is_object() {
            continue;
        }
        let target = next.get_or_insert_with(|| data.clone());
        target.remove(*legacy_id);
        if !target.contains_key(*canonical_id) {
            target.insert((*canonical_id).to_owned(), legacy.clone());
        }
    }
    match next {
        Some(next) => (next, true),
        None => (data.clone(), false),
    }
}

/// Timestamped 0o600 copy of the pre-migration bytes, written before the migrated document replaces
/// them. A same-millisecond collision gets a numeric suffix instead of overwriting the backup.
pub fn backup_auth_file(auth_path: Option<&str>, content: Option<&str>) -> Option<String> {
    let auth_path = auth_path?;
    let content = content?;
    let stamp = jiff::Timestamp::now()
        .strftime("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
        .replace([':', '.'], "-");
    let mut backup_path = format!("{auth_path}.backup-{stamp}");
    let mut attempt = 1;
    while Path::new(&backup_path).exists() {
        backup_path = format!("{auth_path}.backup-{stamp}-{attempt}");
        attempt += 1;
    }
    write_auth_file(&backup_path, content).ok()?;
    Some(backup_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_ai::auth::types::OAuthCredential;
    #[cfg(windows)]
    use maho_tool_child::owner_only::dacl_summary;
    use serde_json::json;

    fn api_key(key: &str) -> Value {
        json!({ "type": "api_key", "key": key })
    }

    #[test]
    fn work_after_the_write_still_runs_under_the_lock() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("auth.json").to_string_lossy().into_owned();
        let storage = FileAuthStorageBackend::new(&path);
        let mut ran = false;
        storage
            .with_lock_then(
                |_| Ok(((), Some("{\"a\":1}".to_owned()))),
                || {
                    ran = true;
                    assert_eq!(std::fs::read_to_string(&path).expect("auth"), "{\"a\":1}");
                    assert!(acquire_lock_sync(&path, 0).is_err());
                    Ok(())
                },
            )
            .expect("stored");
        assert!(ran);
        acquire_lock_sync(&path, 0).expect("released");
    }

    #[tokio::test]
    async fn conditional_delete_holds_file_lock_through_callback_and_commit() {
        // Given independent storage instances sharing one auth.json file.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("auth.json").to_string_lossy().into_owned();
        let deleting = AuthStorage::create(&path);
        deleting.set("p", Some(api_key("old"))).expect("seed");
        let writing = AuthStorage::create(&path);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let deletion = deleting.modify_or_delete_credential("p", move |current| async move {
            assert_eq!(current, Some(api_key("old")));
            entered_tx.send(()).expect("entry subscriber");
            release_rx.await.expect("release");
            Ok(None)
        });
        tokio::pin!(deletion);
        assert!(futures::poll!(deletion.as_mut()).is_pending());
        tokio::time::timeout(std::time::Duration::from_secs(5), entered_rx)
            .await
            .expect("entry deadline")
            .expect("entered");
        let login = writing.modify_credential("p", |current| async move {
            assert_eq!(current, None);
            Ok(Some(api_key("new")))
        });
        tokio::pin!(login);
        assert!(futures::poll!(login.as_mut()).is_pending());
        // When the suspended deletion commits and releases the cross-instance file lock.
        release_tx.send(()).expect("release subscriber");
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(5), deletion)
                .await
                .expect("delete deadline")
                .expect("delete")
                .is_none()
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), login)
            .await
            .expect("login deadline")
            .expect("login");
        // Then the later login observes the deletion and survives on disk.
        assert_eq!(read_stored_credential("p", &path), Some(api_key("new")));
    }

    #[tokio::test]
    async fn conditional_mutation_distinguishes_noop_delete_and_failure() {
        // Given file and memory stores with a credential and an unrelated provider.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("auth.json");
        for storage in [
            AuthStorage::create(&path.to_string_lossy()),
            AuthStorage::in_memory(AuthStorageData::new()),
        ] {
            storage.set("p", Some(api_key("old"))).expect("seed");
            storage
                .set("other", Some(api_key("keep")))
                .expect("seed sibling");
            // When a no-op and a failed conditional mutation precede an explicit deletion.
            let unchanged = storage
                .modify_credential("p", |_| async { Ok(None) })
                .await
                .expect("no-op");
            assert_eq!(unchanged, Some(api_key("old")));
            let failure = storage
                .modify_or_delete_credential("p", |_| async { Err("callback failed".to_owned()) })
                .await;
            assert!(failure.is_err());
            assert_eq!(storage.get("p"), Some(api_key("old")));
            let deleted = storage
                .modify_or_delete_credential("p", |_| async { Ok(None) })
                .await
                .expect("delete");
            // Then deletion removes only its provider, in the cache and persistent backend.
            assert_eq!(deleted, None);
            assert_eq!(storage.get("p"), None);
            assert_eq!(storage.get("other"), Some(api_key("keep")));
            let persisted = storage
                .modify_credential("p", |current| async move {
                    assert_eq!(current, None);
                    Ok(None)
                })
                .await
                .expect("latest backend read");
            assert_eq!(persisted, None);
        }
    }

    #[test]
    fn parses_a_valid_store_and_rejects_malformed_credentials() {
        let data =
            parse_auth_json("{\"anthropic\":{\"type\":\"api_key\",\"key\":\"k\"}}").expect("data");
        assert_eq!(
            credential_kind(&data["anthropic"]),
            Some(CredentialKind::ApiKey)
        );
        assert_eq!(credential_key(&data["anthropic"]), Some("k"));

        assert_eq!(
            parse_auth_json("[]").expect_err("error"),
            "Invalid auth.json: expected an object"
        );
        assert_eq!(
            parse_auth_json("{\"x\":{\"type\":\"nope\"}}").expect_err("error"),
            "Invalid auth.json credential for provider \"x\""
        );
        assert!(parse_auth_json("{\"x\":{\"type\":\"api_key\",\"key\":5}}").is_err());
        assert!(parse_auth_json("{\"x\":{\"type\":\"api_key\",\"env\":{\"a\":1}}}").is_err());
        assert!(parse_auth_json("{\"x\":{\"type\":\"oauth\",\"access\":\"a\"}}").is_err());
        assert!(
            parse_auth_json(
                "{\"x\":{\"type\":\"oauth\",\"access\":\"a\",\"refresh\":\"r\",\"expires\":1}}"
            )
            .is_ok()
        );
        assert!(
            parse_auth_json("not json")
                .expect_err("error")
                .starts_with("Failed to read auth.json: ")
        );
    }

    #[test]
    fn reads_a_credential_under_the_canonical_then_the_legacy_key() {
        let mut data = AuthStorageData::new();
        data.insert("claude-sdk-oauth".to_owned(), api_key("legacy"));
        assert_eq!(
            credential_key(
                &read_by_provider_id(&data, "anthropic-subscription").expect("credential")
            ),
            Some("legacy")
        );
        assert!(read_by_provider_id(&data, "missing").is_none());
        data.insert("anthropic-subscription".to_owned(), api_key("canonical"));
        assert_eq!(
            credential_key(
                &read_by_provider_id(&data, "anthropic-subscription").expect("credential")
            ),
            Some("canonical")
        );
    }

    #[test]
    fn migrates_legacy_provider_keys_verbatim_and_lets_the_canonical_entry_win() {
        let mut data = AuthStorageData::new();
        data.insert("openai-codex".to_owned(), json!({ "type": "api_key", "key": "k", "accounts": [ { "name": "login-1" } ], "pinned": "login-1" }));
        let (migrated, flag) = migrate_legacy_provider_keys(&data);
        assert!(flag);
        assert!(!migrated.contains_key("openai-codex"));
        assert_eq!(migrated["chatgpt-subscription"]["pinned"], "login-1");
        assert_eq!(
            migrated["chatgpt-subscription"]["accounts"][0]["name"],
            "login-1"
        );

        let (again, flag) = migrate_legacy_provider_keys(&migrated);
        assert!(!flag);
        assert_eq!(again, migrated);

        let mut conflict = AuthStorageData::new();
        conflict.insert("openai-codex".to_owned(), api_key("legacy"));
        conflict.insert("chatgpt-subscription".to_owned(), api_key("canonical"));
        let (resolved, flag) = migrate_legacy_provider_keys(&conflict);
        assert!(flag);
        assert_eq!(
            credential_key(&resolved["chatgpt-subscription"]),
            Some("canonical")
        );
        assert!(!resolved.contains_key("openai-codex"));

        let mut non_object = AuthStorageData::new();
        non_object.insert("openai-codex".to_owned(), Value::from("inspect me"));
        let (untouched, flag) = migrate_legacy_provider_keys(&non_object);
        assert!(!flag);
        assert!(untouched.contains_key("openai-codex"));
    }

    #[test]
    fn heals_a_poisoned_pool_slot_carrying_the_managed_sentinel() {
        let data = parse_auth_json(
            "{\"anthropic-subscription\":{\"type\":\"oauth\",\"access\":\"anthropic-subscription-managed\",\"refresh\":\"anthropic-subscription-managed\",\"expires\":0,\"pinned\":\"login-1\",\"accounts\":[{\"name\":\"login-1\",\"access\":\"anthropic-subscription-managed\",\"refresh\":\"anthropic-subscription-managed\"},{\"name\":\"login-2\",\"access\":\"real\",\"refresh\":\"r\"}]},\"anthropic\":{\"type\":\"api_key\",\"key\":\"flat\",\"accounts\":[{\"name\":\"default\",\"key\":\"flat\"}]}}",
        )
        .expect("data");
        let (repaired, flag) = repair_poisoned_pool_slots(&data);
        assert!(flag);
        let accounts = repaired["anthropic-subscription"]["accounts"]
            .as_array()
            .expect("accounts");
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0]["name"], "login-2");
        assert!(repaired["anthropic-subscription"].get("pinned").is_none());
        assert_eq!(
            repaired["anthropic"]["accounts"]
                .as_array()
                .expect("accounts")
                .len(),
            1
        );
        let (_again, flag) = repair_poisoned_pool_slots(&repaired);
        assert!(!flag);
    }

    #[test]
    #[cfg(unix)]
    fn writes_the_store_with_mode_600_and_preserves_a_wider_existing_mode() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        write_auth_file(&path, "{}").expect("write");
        assert_eq!(
            std::fs::metadata(&path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        set_mode(&path, 0o640).expect("mode");
        write_auth_file(&path, "{\"a\":1}").expect("write");
        assert_eq!(
            std::fs::metadata(&path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777,
            0o640
        );
        let leftovers: Vec<String> = std::fs::read_dir(tmp.path())
            .expect("read_dir")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn the_file_backend_creates_the_parent_directory_and_the_store() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp
            .path()
            .join("agent/auth.json")
            .to_string_lossy()
            .into_owned();
        let backend = FileAuthStorageBackend::new(&path);
        backend
            .with_lock(|current| {
                assert_eq!(current, Some("{}"));
                Ok(((), None))
            })
            .expect("lock");
        assert!(Path::new(&path).exists());
    }

    #[tokio::test]
    async fn the_async_backend_writes_the_next_document() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        let backend = FileAuthStorageBackend::new(&path);
        backend
            .with_lock_async(async |_current| Ok(((), Some("{\"a\":1}".to_owned()))))
            .await
            .expect("write");
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "{\"a\":1}");
    }

    #[test]
    fn read_stored_credential_is_a_one_off_read_without_resolution() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        std::fs::write(
            &path,
            "{\"anthropic\":{\"type\":\"api_key\",\"key\":\"!cmd\"}}",
        )
        .expect("write");
        let credential = read_stored_credential("anthropic", &path).expect("credential");
        assert_eq!(credential_key(&credential), Some("!cmd"));
        assert!(read_stored_credential("missing", &path).is_none());
        assert!(read_stored_credential("anthropic", "/definitely/not/here.json").is_none());
    }

    #[test]
    fn a_read_only_store_reads_and_refuses_mutations() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        std::fs::write(
            &path,
            "{\"anthropic\":{\"type\":\"api_key\",\"key\":\"k\"}}",
        )
        .expect("write");
        let store = ReadOnlyAuthStorage::new(&path).expect("store");
        assert_eq!(
            store.list(),
            vec![("anthropic".to_owned(), CredentialKind::ApiKey)]
        );
        assert_eq!(store.modify().expect_err("error"), READ_ONLY_ERROR);
        assert_eq!(store.delete().expect_err("error"), READ_ONLY_ERROR);
        assert!(ReadOnlyAuthStorage::new("/definitely/not/here.json").is_err());
    }

    #[tokio::test]
    async fn the_auth_storage_sets_reads_and_deletes_credentials() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        let storage = AuthStorage::create(&path);
        assert!(storage.get("anthropic").is_none());
        storage
            .set("anthropic", Some(api_key("stored")))
            .expect("set");
        assert_eq!(
            storage.get_api_key("anthropic").await.as_deref(),
            Some("stored")
        );
        assert_eq!(
            storage.list(),
            vec![("anthropic".to_owned(), CredentialKind::ApiKey)]
        );
        assert!(storage.has("anthropic"));

        storage.set_runtime_api_key("anthropic", "runtime");
        assert_eq!(
            storage.get_api_key("anthropic").await.as_deref(),
            Some("runtime")
        );
        storage.remove_runtime_api_key("anthropic");
        assert_eq!(
            storage.get_api_key("anthropic").await.as_deref(),
            Some("stored")
        );

        storage.delete("anthropic").expect("delete");
        assert!(storage.get("anthropic").is_none());
        let persisted = std::fs::read_to_string(&path).expect("read");
        assert_eq!(persisted, "{}\n");
    }

    #[tokio::test]
    async fn append_oauth_account_preserves_existing_accounts_and_pin_on_disk() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        let storage = AuthStorage::create(&path);
        storage.set("chatgpt-subscription", Some(json!({
            "type": "oauth", "access": "first-a", "refresh": "first-r", "expires": 1.0,
            "accounts": [{"name":"default","access":"first-a","refresh":"first-r","expires":1.0,"source":"login"}],
            "pinned": "default"
        }))).expect("seed");

        let receipt = storage
            .append_oauth_account(
                "chatgpt-subscription",
                OAuthCredential::new("second-a", "second-r", 2.0),
                None,
            )
            .await
            .expect("append")
            .expect("generated account receipt");

        assert_eq!(receipt.provider_id, "chatgpt-subscription");
        assert_eq!(receipt.name, "login-2");
        assert_eq!(receipt.origin, AccountLoginOrigin::Generated);
        let disk: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read persisted auth"))
                .expect("json");
        assert_eq!(disk["chatgpt-subscription"]["pinned"], "default");
        assert_eq!(
            disk["chatgpt-subscription"]["accounts"]
                .as_array()
                .expect("accounts")
                .len(),
            2
        );
        assert_eq!(
            disk["chatgpt-subscription"]["accounts"][1]["access"],
            "second-a"
        );
        assert_eq!(
            storage.get("chatgpt-subscription").expect("cached pool")["accounts"]
                .as_array()
                .expect("accounts")
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn api_key_login_preserves_pool_metadata_without_environment_relocation() {
        let initial = json!({"type":"api_key","key":"first","accounts":[{"name":"default","key":"first"}],"pinned":"default","providerMetadata":{"tenant":"t"}});
        let storage =
            AuthStorage::in_memory(AuthStorageData::from_iter([("p".into(), initial.clone())]));
        let credential = maho_ai::auth::types::ApiKeyCredential {
            key: Some("second".into()),
            ..Default::default()
        };
        let receipt = storage
            .append_login_account("p", Credential::ApiKey(credential), None)
            .await
            .expect("append")
            .expect("receipt");
        let stored = storage.get("p").expect("stored pool");
        assert_eq!(receipt.name, "login-2");
        assert_eq!(stored["accounts"][1]["key"], "second");
        assert_eq!(stored["pinned"], "default");
        assert_eq!(stored["providerMetadata"], initial["providerMetadata"]);
        assert!(stored.get("env").is_none());
    }

    #[tokio::test]
    async fn append_oauth_account_rejects_cancellation_without_changing_disk_or_cache() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        let initial = "{\n  \"chatgpt-subscription\": {\n    \"type\": \"oauth\",\n    \"access\": \"first-a\",\n    \"refresh\": \"first-r\",\n    \"expires\": 1.0\n  }\n}\n";
        std::fs::write(&path, initial).expect("seed auth file");
        let storage = AuthStorage::create(&path);
        let controller = AbortController::new();
        controller.abort(None);

        let error = storage
            .append_oauth_account(
                "chatgpt-subscription",
                OAuthCredential::new("second-a", "second-r", 2.0),
                Some(controller.signal()),
            )
            .await
            .expect_err("cancelled append");

        assert!(!error.is_empty());
        assert_eq!(
            std::fs::read_to_string(&path).expect("read auth file"),
            initial
        );
        assert_eq!(
            storage
                .get("chatgpt-subscription")
                .expect("cached credential")["access"],
            "first-a"
        );
    }

    #[tokio::test]
    async fn a_command_config_key_is_resolved_at_read_time() {
        let storage = AuthStorage::in_memory(AuthStorageData::new());
        storage
            .set("anthropic", Some(api_key("!echo resolved-key")))
            .expect("set");
        assert_eq!(
            storage.get_api_key("anthropic").await.as_deref(),
            Some("resolved-key")
        );
        crate::resolve_config_value::clear_config_value_cache();
    }

    #[tokio::test]
    async fn an_in_memory_store_never_touches_disk_and_serves_the_environment_last() {
        let mut data = AuthStorageData::new();
        data.insert("anthropic".to_owned(), api_key("stored"));
        let storage = AuthStorage::in_memory(data);
        assert!(storage.storage_path().is_none());
        assert_eq!(
            storage.get_api_key("anthropic").await.as_deref(),
            Some("stored")
        );
        assert!(storage.get_api_key("not-a-provider").await.is_none());
    }

    #[test]
    fn a_migration_writes_a_timestamped_backup_before_the_rewrite() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        let original =
            "{\n  \"openai-codex\": {\n    \"type\": \"api_key\",\n    \"key\": \"k\"\n  }\n}";
        std::fs::write(&path, original).expect("write");
        let storage = AuthStorage::create(&path);
        assert!(storage.get("chatgpt-subscription").is_some());
        let rewritten = std::fs::read_to_string(&path).expect("read");
        assert!(!rewritten.contains("openai-codex"));
        assert!(rewritten.contains("chatgpt-subscription"));
        let backups: Vec<String> = std::fs::read_dir(tmp.path())
            .expect("read_dir")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".backup-"))
            .collect();
        assert_eq!(backups.len(), 1);
        let backup = std::fs::read_to_string(tmp.path().join(&backups[0])).expect("read");
        assert_eq!(backup, original);
        assert!(storage.errors().is_empty());
    }

    #[test]
    fn a_malformed_store_is_reported_and_the_snapshot_stays_empty() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        std::fs::write(&path, "{\"anthropic\":{\"type\":\"api_key\",\"key\":").expect("write");
        let storage = AuthStorage::create(&path);
        assert!(storage.get("anthropic").is_none());
        assert_eq!(storage.errors().len(), 1);
        assert!(storage.errors()[0].contains("it is not valid JSON"));
    }

    #[test]
    fn unreadable_auth_document_keeps_loaded_snapshot_and_reports_error() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        std::fs::write(&path, r#"{"openai":{"type":"api_key","key":"stored"}}"#)
            .expect("write valid auth");
        let storage = AuthStorage::create(&path);
        assert!(storage.get("openai").is_some());
        let invalid = b"\xffinvalid";
        std::fs::write(&path, invalid).expect("write invalid UTF-8");
        storage.reload();
        assert!(storage.get("openai").is_some());
        assert!(!storage.errors().is_empty());
        assert_eq!(std::fs::read(&path).expect("read auth"), invalid);
    }

    #[tokio::test]
    async fn a_store_that_is_not_text_is_never_replaced_by_a_login() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        let damaged = b"{\"openai\":{\"type\":\"api_key\",\"key\":\"\xff\"}}";
        std::fs::write(&path, damaged).expect("write");
        let storage = AuthStorage::create(&path);
        let error = storage
            .set("anthropic", Some(api_key("new")))
            .expect_err("refused");
        assert!(error.contains("could not be read"), "{error}");
        assert_eq!(std::fs::read(&path).expect("read"), damaged);

        let error = FileAuthStorageBackend::new(&path)
            .with_lock_async(async |_current| Ok(((), Some("{}".to_owned()))))
            .await
            .expect_err("refused");
        assert!(error.contains("could not be read"), "{error}");
        assert_eq!(std::fs::read(&path).expect("read"), damaged);
    }

    #[test]
    fn a_utf16_store_keeps_its_credentials_when_another_is_added() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        let utf16: Vec<u8> = "\u{feff}{\"openai\":{\"type\":\"api_key\",\"key\":\"old\"}}"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        std::fs::write(&path, utf16).expect("write");
        let storage = AuthStorage::create(&path);
        assert_eq!(storage.get("openai"), Some(api_key("old")));
        storage.set("anthropic", Some(api_key("new"))).expect("set");
        let saved = std::fs::read_to_string(&path).expect("UTF-8");
        assert_eq!(
            serde_json::from_str::<Value>(&saved).expect("json"),
            json!({"openai": api_key("old"), "anthropic": api_key("new")})
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_store_stays_a_link_and_its_target_changes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let target = tmp.path().join("dotfiles.json");
        std::fs::write(&target, "{}").expect("write");
        let link = tmp.path().join("auth.json");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        AuthStorage::create(&link.to_string_lossy())
            .set("openai", Some(api_key("k")))
            .expect("set");
        assert_eq!(std::fs::read_link(&link).expect("still a link"), target);
        let saved = std::fs::read_to_string(&target).expect("read");
        assert_eq!(
            serde_json::from_str::<Value>(&saved).expect("json"),
            json!({"openai": api_key("k")})
        );
    }

    // senpi `parseStorageContent` reads with `parseAuthDocument`: an entry the read-only validator would refuse
    // does not fail the mutable store or hide its other credentials.
    #[test]
    fn an_entry_of_unknown_shape_does_not_fail_the_store() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        std::fs::write(
            &path,
            "{\"x\":{\"type\":\"bogus\"},\"openai\":{\"type\":\"api_key\",\"key\":\"k\"}}",
        )
        .expect("write");
        let storage = AuthStorage::create(&path);
        assert!(storage.errors().is_empty());
        assert!(storage.get("openai").is_some());
    }

    #[test]
    fn drain_errors_returns_recorded_errors_once() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        std::fs::write(&path, "[]").expect("write");
        let storage = AuthStorage::create(&path);
        assert_eq!(storage.drain_errors().len(), 1);
        assert!(storage.drain_errors().is_empty());
        assert!(storage.errors().is_empty());
    }

    struct FauxOAuth {
        name: String,
        credential: OAuthCredential,
    }

    #[async_trait::async_trait]
    impl OAuthAuth for FauxOAuth {
        fn name(&self) -> &str {
            &self.name
        }
        async fn login(
            &self,
            _interaction: &ProviderAuthInteraction,
        ) -> anyhow::Result<OAuthCredential> {
            Ok(self.credential.clone())
        }
        async fn refresh(
            &self,
            credential: &OAuthCredential,
            _signal: &AbortSignal,
        ) -> anyhow::Result<OAuthCredential> {
            Ok(credential.clone())
        }
        async fn to_auth(
            &self,
            credential: &OAuthCredential,
        ) -> anyhow::Result<maho_ai::auth::types::ModelAuth> {
            Ok(maho_ai::auth::types::ModelAuth {
                api_key: Some(credential.access.clone()),
                ..Default::default()
            })
        }
    }

    struct CancelledOAuth;

    #[async_trait::async_trait]
    impl OAuthAuth for CancelledOAuth {
        fn name(&self) -> &str {
            "Cancelled"
        }
        async fn login(
            &self,
            interaction: &ProviderAuthInteraction,
        ) -> anyhow::Result<OAuthCredential> {
            let res = interaction
                .prompt(AuthPrompt {
                    kind: AuthPromptKind::Select {
                        message: "Choose".into(),
                        options: vec![],
                    },
                    signal: None,
                })
                .await?;
            Ok(OAuthCredential::new(res, "r", 1000.0))
        }
        async fn refresh(
            &self,
            credential: &OAuthCredential,
            _signal: &AbortSignal,
        ) -> anyhow::Result<OAuthCredential> {
            Ok(credential.clone())
        }
        async fn to_auth(
            &self,
            credential: &OAuthCredential,
        ) -> anyhow::Result<maho_ai::auth::types::ModelAuth> {
            Ok(maho_ai::auth::types::ModelAuth {
                api_key: Some(credential.access.clone()),
                ..Default::default()
            })
        }
    }

    struct TestCallbacks {
        cancelled: bool,
    }

    impl OAuthLoginCallbacks for TestCallbacks {
        fn on_auth(&self, _info: OAuthAuthInfo) {}
        fn on_device_code(&self, _info: OAuthDeviceCodeInfo) {}
        fn on_prompt(&self, _prompt: OAuthPrompt) -> maho_ai::types::BoxFuture<'_, String> {
            Box::pin(async move { String::new() })
        }
        fn on_select(
            &self,
            _prompt: OAuthSelectPrompt,
        ) -> maho_ai::types::BoxFuture<'_, Option<String>> {
            let cancelled = self.cancelled;
            Box::pin(async move {
                if cancelled {
                    None
                } else {
                    Some("selected".into())
                }
            })
        }
    }

    #[test]
    fn extension_registered_oauth_provider_appears_in_get_oauth_providers() {
        let storage = AuthStorage::in_memory(AuthStorageData::new());
        let oauth = Arc::new(FauxOAuth {
            name: "Anthropic Subscription (Claude Pro/Max)".into(),
            credential: OAuthCredential::new("a", "r", 123.0),
        });
        storage.register_oauth_provider("anthropic-subscription", oauth);
        let providers = storage.get_oauth_providers().expect("builtin providers");
        assert!(providers.iter().any(|p| p.id == "anthropic-subscription"
            && p.name == "Anthropic Subscription (Claude Pro/Max)"));
    }

    #[tokio::test]
    async fn login_runs_the_extension_oauth_flow_and_stores_the_credential() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        let storage = AuthStorage::create(&path);
        let credential = OAuthCredential::new("a", "r", 123.0);
        let oauth = Arc::new(FauxOAuth {
            name: "Anthropic Subscription".into(),
            credential: credential.clone(),
        });
        storage.register_oauth_provider("anthropic-subscription", oauth);
        let callbacks = Arc::new(TestCallbacks { cancelled: false });
        storage
            .login("anthropic-subscription", callbacks)
            .await
            .expect("login");

        let stored = storage.get("anthropic-subscription").expect("stored");
        assert_eq!(stored.get("type").and_then(Value::as_str), Some("oauth"));
        assert_eq!(stored.get("access").and_then(Value::as_str), Some("a"));
        assert_eq!(stored.get("refresh").and_then(Value::as_str), Some("r"));
        assert_eq!(stored.get("expires").and_then(Value::as_f64), Some(123.0));

        // Verify disk file
        let disk_content = std::fs::read_to_string(&path).expect("read");
        let disk_json: Value = serde_json::from_str(&disk_content).expect("json");
        assert_eq!(disk_json["anthropic-subscription"]["type"], "oauth");
        assert_eq!(disk_json["anthropic-subscription"]["access"], "a");
        assert_eq!(disk_json["anthropic-subscription"]["refresh"], "r");
        assert_eq!(disk_json["anthropic-subscription"]["expires"], 123.0);

        // Logout removes it from disk
        storage.logout("anthropic-subscription").expect("logout");
        assert!(storage.get("anthropic-subscription").is_none());
        let disk_after = std::fs::read_to_string(&path).expect("read");
        let disk_after_json: Value = serde_json::from_str(&disk_after).expect("json");
        assert!(
            !disk_after_json
                .as_object()
                .unwrap()
                .contains_key("anthropic-subscription")
        );
    }

    #[test]
    fn unregister_oauth_provider_hides_the_provider_again() {
        let storage = AuthStorage::in_memory(AuthStorageData::new());
        storage.register_oauth_provider(
            "anthropic-subscription",
            Arc::new(FauxOAuth {
                name: "x".into(),
                credential: OAuthCredential::new("", "", 0.0),
            }),
        );
        storage.unregister_oauth_provider("anthropic-subscription");
        let ids: Vec<String> = storage
            .get_oauth_providers()
            .expect("builtin providers")
            .into_iter()
            .map(|p| p.id)
            .collect();
        assert!(!ids.contains(&"anthropic-subscription".to_string()));
    }

    #[test]
    fn builtin_oauth_providers_come_from_provider_auth_declarations() {
        let providers = AuthStorage::in_memory(AuthStorageData::new())
            .get_oauth_providers()
            .expect("builtin providers");
        // The pinned Anthropic Messages provider declares API-key auth only; subscription OAuth
        // belongs to the separately registered anthropic-subscription extension.
        assert!(!providers.iter().any(|p| p.id == "anthropic"));
        assert!(providers.iter().any(|p| p.id == "radius"));
        assert!(
            providers
                .iter()
                .any(|p| p.id == "devin" && p.name == "Devin")
        );
    }

    #[test]
    fn builtin_providers_still_enumerate_after_dynamic_registration() {
        let storage = AuthStorage::in_memory(AuthStorageData::new());
        storage.register_oauth_provider(
            "anthropic-subscription",
            Arc::new(FauxOAuth {
                name: "x".into(),
                credential: OAuthCredential::new("", "", 0.0),
            }),
        );
        let ids: Vec<String> = storage
            .get_oauth_providers()
            .expect("builtin providers")
            .into_iter()
            .map(|p| p.id)
            .collect();
        assert!(ids.contains(&"radius".to_string()));
        assert!(ids.contains(&"devin".to_string()));
        assert!(ids.contains(&"anthropic-subscription".to_string()));
    }

    #[tokio::test]
    async fn logout_removes_stored_credential_and_runtime_key() {
        let storage = AuthStorage::in_memory(AuthStorageData::new());
        storage.set("anthropic", Some(api_key("stored"))).unwrap();
        storage.set_runtime_api_key("anthropic", "runtime");
        assert!(storage.has("anthropic"));
        assert!(storage.has_runtime_api_key("anthropic"));

        storage.logout("anthropic").unwrap();
        assert!(!storage.has("anthropic"));
        assert!(!storage.has_runtime_api_key("anthropic"));
    }

    #[tokio::test]
    async fn delete_clears_the_runtime_key_and_list_reports_runtime_only_providers() {
        let storage = AuthStorage::in_memory(AuthStorageData::new());
        storage.set_runtime_api_key("openai", "runtime");
        assert_eq!(
            storage.list(),
            vec![("openai".to_owned(), CredentialKind::ApiKey)]
        );

        storage.delete("openai").unwrap();
        assert!(!storage.has_runtime_api_key("openai"));
        assert!(storage.list().is_empty());
        assert_eq!(
            storage
                .get_api_key("openai")
                .await
                .filter(|key| key == "runtime"),
            None
        );
    }

    #[tokio::test]
    async fn cancelled_login_leaves_auth_json_unchanged() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        let initial_json =
            "{\n  \"existing\": {\n    \"type\": \"api_key\",\n    \"key\": \"k\"\n  }\n}\n";
        std::fs::write(&path, initial_json).unwrap();

        let storage = AuthStorage::create(&path);
        storage.register_oauth_provider("cancelled-prov", Arc::new(CancelledOAuth));
        let callbacks = Arc::new(TestCallbacks { cancelled: true });

        let err = storage
            .login("cancelled-prov", callbacks)
            .await
            .unwrap_err();
        assert!(err.contains("Login cancelled"));

        let content_after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(content_after, initial_json);
        assert!(storage.get("cancelled-prov").is_none());
        assert!(storage.get("existing").is_some());
    }

    #[tokio::test]
    async fn unknown_oauth_provider_returns_error() {
        let storage = AuthStorage::in_memory(AuthStorageData::new());
        let callbacks = Arc::new(TestCallbacks { cancelled: false });
        let err = storage
            .login("unknown-provider-xyz", callbacks)
            .await
            .unwrap_err();
        assert_eq!(err, "Unknown OAuth provider: unknown-provider-xyz");
    }

    #[test]
    fn serialized_data_round_trips_with_key_order_preserved() {
        let mut data = AuthStorageData::new();
        data.insert("z-provider".to_owned(), api_key("z"));
        data.insert("a-provider".to_owned(), api_key("a"));
        let serialized = serialize_auth_data(&data);
        assert!(serialized.starts_with("{\n  \"z-provider\""));
        assert!(serialized.ends_with('\n'));
        assert_eq!(parse_auth_json(&serialized).expect("data"), data);
    }
    #[test]
    #[cfg(windows)]
    fn auth_file_acl_is_exactly_one_ace_for_the_current_user() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        write_auth_file(&path, "{}").expect("write");
        assert_eq!(dacl_summary(Path::new(&path)), (1, true));
        write_auth_file(&path, "{\"a\":1}").expect("rewrite");
        assert_eq!(dacl_summary(Path::new(&path)), (1, true));
    }

    #[test]
    #[cfg(windows)]
    fn auth_file_acl_tightens_a_permissive_existing_file_on_open() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        std::fs::write(&path, "{}").expect("seed");
        let grant = std::process::Command::new("icacls")
            .args([path.as_str(), "/grant", "*S-1-5-32-545:R"])
            .output()
            .expect("icacls");
        assert!(grant.status.success(), "icacls grant Users read");
        assert!(
            dacl_summary(Path::new(&path)).0 > 1,
            "file starts permissive"
        );
        FileAuthStorageBackend::new(&path)
            .with_lock(|_| Ok(((), None)))
            .expect("open");
        assert_eq!(dacl_summary(Path::new(&path)), (1, true));
    }

    fn parse_count_for(path: &str) -> usize {
        let normalized = normalize_path(path, &crate::paths::PathInputOptions::default());
        AUTH_FILE_PARSE_COUNTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&normalized)
            .copied()
            .unwrap_or(0)
    }

    #[test]
    fn stat_validated_cache_avoids_reparsing_300_entry_auth_json() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        let mut data = AuthStorageData::new();
        for idx in 0..300 {
            data.insert(
                format!("provider-{idx:03}"),
                api_key(&format!("secret-key-{idx:03}")),
            );
        }
        write_auth_file(&path, &serialize_auth_data(&data)).expect("write 300-entry auth.json");

        let before = parse_count_for(&path);
        for round in 0..3 {
            for idx in 0..300 {
                let provider = format!("provider-{idx:03}");
                let expected = format!("secret-key-{idx:03}");
                let cred = read_stored_credential(&provider, &path).expect("credential");
                assert_eq!(
                    credential_key(&cred),
                    Some(expected.as_str()),
                    "round {round} provider {provider}"
                );
            }
        }
        let after = parse_count_for(&path);
        assert_eq!(
            after - before,
            1,
            "900 repeated lookups across 300 providers must parse auth.json exactly once"
        );
    }

    #[test]
    fn stat_validated_cache_sees_external_atomic_rename_immediately() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json");
        let path_str = path.to_string_lossy().into_owned();
        let tmp_next = tmp.path().join("auth.json.next");

        std::fs::write(
            &path,
            r#"{"anthropic":{"type":"api_key","key":"token-01"}}"#,
        )
        .expect("seed");
        assert_eq!(
            credential_key(&read_stored_credential("anthropic", &path_str).expect("v1")),
            Some("token-01")
        );

        // External process rotates with exact same byte length via atomic rename.
        std::fs::write(
            &tmp_next,
            r#"{"anthropic":{"type":"api_key","key":"token-02"}}"#,
        )
        .expect("write staged");
        std::fs::rename(&tmp_next, &path).expect("atomic rename");

        assert_eq!(
            credential_key(&read_stored_credential("anthropic", &path_str).expect("v2")),
            Some("token-02")
        );
    }

    #[test]
    fn stat_validated_cache_sees_external_in_place_write_immediately() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json");
        let path_str = path.to_string_lossy().into_owned();

        std::fs::write(&path, r#"{"openai":{"type":"api_key","key":"old-key-1"}}"#).expect("seed");
        assert_eq!(
            credential_key(&read_stored_credential("openai", &path_str).expect("v1")),
            Some("old-key-1")
        );

        // Different-length in-place overwrite.
        std::fs::write(
            &path,
            r#"{"openai":{"type":"api_key","key":"rotated-longer-key"}}"#,
        )
        .expect("in-place write different length");
        assert_eq!(
            credential_key(&read_stored_credential("openai", &path_str).expect("v2")),
            Some("rotated-longer-key")
        );

        // Same-length in-place overwrite.
        std::fs::write(
            &path,
            r#"{"openai":{"type":"api_key","key":"rotated-second-key"}}"#,
        )
        .expect("in-place write same length");
        assert_eq!(
            credential_key(&read_stored_credential("openai", &path_str).expect("v3")),
            Some("rotated-second-key")
        );
    }

    #[test]
    fn stat_validated_cache_evicts_on_file_deletion_without_stale_leak() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json");
        let path_str = path.to_string_lossy().into_owned();

        std::fs::write(&path, r#"{"anthropic":{"type":"api_key","key":"live"}}"#).expect("seed");
        assert_eq!(
            credential_key(&read_stored_credential("anthropic", &path_str).expect("live")),
            Some("live")
        );

        std::fs::remove_file(&path).expect("delete auth.json");
        assert!(
            read_stored_credential("anthropic", &path_str).is_none(),
            "deleted auth.json must not serve stale cached credentials"
        );
    }

    #[test]
    fn stat_validated_cache_evicts_on_corrupt_json_without_stale_fallback() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json");
        let path_str = path.to_string_lossy().into_owned();

        std::fs::write(&path, r#"{"anthropic":{"type":"api_key","key":"valid"}}"#).expect("seed");
        assert_eq!(
            credential_key(&read_stored_credential("anthropic", &path_str).expect("valid")),
            Some("valid")
        );

        std::fs::write(&path, "{not valid json").expect("corrupt auth.json");
        assert!(
            read_stored_credential("anthropic", &path_str).is_none(),
            "corrupt auth.json must evict cache and never return stale credentials"
        );
    }

    #[test]
    fn stat_validated_cache_preserves_legacy_provider_id_alias_lookup() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();

        // Store under legacy key `openai-codex` and read via canonical `chatgpt-subscription`.
        write_auth_file(
            &path,
            r#"{"openai-codex":{"type":"api_key","key":"legacy-codex-key"}}"#,
        )
        .expect("write legacy");
        let before = parse_count_for(&path);
        let via_canonical =
            read_stored_credential("chatgpt-subscription", &path).expect("canonical lookup");
        let via_legacy = read_stored_credential("openai-codex", &path).expect("legacy lookup");
        assert_eq!(credential_key(&via_canonical), Some("legacy-codex-key"));
        assert_eq!(credential_key(&via_legacy), Some("legacy-codex-key"));
        assert_eq!(parse_count_for(&path) - before, 1);
    }

    #[test]
    fn stat_validated_cache_is_invalidated_by_auth_storage_mutations() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        let storage = AuthStorage::create(&path);
        storage
            .set("anthropic", Some(api_key("v1")))
            .expect("set v1");
        assert_eq!(
            credential_key(&read_stored_credential("anthropic", &path).expect("v1")),
            Some("v1")
        );
        storage
            .set("anthropic", Some(api_key("v2")))
            .expect("set v2");
        assert_eq!(
            credential_key(&read_stored_credential("anthropic", &path).expect("v2")),
            Some("v2")
        );
        storage.delete("anthropic").expect("delete");
        assert!(read_stored_credential("anthropic", &path).is_none());
    }

    #[test]
    fn stat_validated_cache_handles_concurrent_multithread_reads_and_writes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        write_auth_file(&path, r#"{"anthropic":{"type":"api_key","key":"k0"}}"#).expect("seed");

        let barrier = Arc::new(std::sync::Barrier::new(5));
        let mut handles = Vec::new();

        // 1 writer thread doing 40 atomic rotations via write_auth_file.
        {
            let path = path.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                for i in 1..=40 {
                    let body = format!(r#"{{"anthropic":{{"type":"api_key","key":"k{i}"}}}}"#);
                    write_auth_file(&path, &body).expect("concurrent write");
                }
            }));
        }

        // 4 reader threads hammering read_stored_credential concurrently.
        for _ in 0..4 {
            let path = path.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                for _ in 0..100 {
                    if let Some(cred) = read_stored_credential("anthropic", &path) {
                        let key = credential_key(&cred).expect("key");
                        assert!(key.starts_with('k'), "unexpected key {key}");
                    }
                }
            }));
        }

        for handle in handles {
            handle.join().expect("thread join");
        }
        assert_eq!(
            credential_key(&read_stored_credential("anthropic", &path).expect("final")),
            Some("k40")
        );
    }

    #[test]
    fn stat_validated_cache_enforces_max_entries_bound() {
        let tmp = tempfile::tempdir().expect("tempdir");
        for idx in 0..(AUTH_FILE_CACHE_MAX_ENTRIES + 8) {
            let path = tmp
                .path()
                .join(format!("auth-{idx}.json"))
                .to_string_lossy()
                .into_owned();
            write_auth_file(
                &path,
                &format!(r#"{{"anthropic":{{"type":"api_key","key":"k{idx}"}}}}"#),
            )
            .expect("write");
            let cred = read_stored_credential("anthropic", &path).expect("read");
            assert_eq!(credential_key(&cred), Some(format!("k{idx}").as_str()));
        }
        let len = AUTH_FILE_CACHE
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        assert!(
            len <= AUTH_FILE_CACHE_MAX_ENTRIES,
            "cache size {len} exceeded bound {AUTH_FILE_CACHE_MAX_ENTRIES}"
        );
    }
}
