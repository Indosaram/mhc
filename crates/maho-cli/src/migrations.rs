use serde_json::{Map, Value};
use std::fs;
use std::path::Path;
pub struct MigrationResult {
    pub migrated_auth_providers: Vec<String>,
    pub deprecation_warnings: Vec<String>,
}
pub fn run_migrations(cwd: &Path, home: &Path, agent: &Path) -> std::io::Result<MigrationResult> {
    run_migrations_with_lock(cwd, home, agent, true)
}
pub fn run_migrations_with_lock(
    cwd: &Path,
    home: &Path,
    agent: &Path,
    acquire_lock: bool,
) -> std::io::Result<MigrationResult> {
    if !acquire_lock {
        return Ok(MigrationResult {
            migrated_auth_providers: Vec::new(),
            deprecation_warnings: Vec::new(),
        });
    }
    if maho_core::config::config_flat_layout() {
        let migration = crate::brand_dir_migration::migrate_engine_state_to_brand_dir(
            &home.join(".senpi/agent"),
            &home.join(maho_core::config::config_dir_name()),
        )?;
        if migration.migrated && !migration.copied.is_empty() {
            crate::cli::stdout_guard::write_line(&format!(
                "\x1b[32mCopied existing settings from {} to {}\x1b[39m\n",
                migration.from.display(),
                migration.to.display()
            ));
            crate::cli::stdout_guard::write_line(
                "\x1b[2mThe original directory is untouched; the two installs keep separate state from now on.\x1b[22m\n",
            );
        }
    }
    let mut warnings = Vec::new();
    let migrated_auth_providers = migrate_auth_to_auth_json(agent, &mut warnings)?;
    for warning in warnings {
        maho_core::output_guard::maho_write_stderr(&format!("Warning: {warning}\n"));
    }
    let completed = crate::migrations_state::read_completed_scan_migrations(agent);
    if !completed.contains("restoreDrainedPiDirs") {
        crate::pi_dir_restore::restore_drained_pi_dirs(&completed, home, agent)?;
    }
    if !completed.contains("migrateLegacySenpiDirs") {
        crate::legacy_senpi_dir_migration::migrate_legacy_senpi_dirs(cwd, home, agent)?;
    }
    if !completed.contains("migrateSessionsFromAgentRoot") {
        migrate_sessions_from_agent_root(agent)?;
    }
    migrate_tools_to_bin(agent)?;
    migrate_keybindings_config_file(agent)?;
    let deprecation_warnings =
        crate::extension_system_migration::migrate_extension_system(cwd, agent);
    if completed.len() != crate::migrations_state::SCAN_MIGRATIONS.len() {
        crate::migrations_state::write_completed_scan_migrations(
            &crate::migrations_state::SCAN_MIGRATIONS,
            agent,
        )?;
    }
    Ok(MigrationResult {
        migrated_auth_providers,
        deprecation_warnings,
    })
}

pub fn show_deprecation_warnings(warnings: &[String]) -> std::io::Result<()> {
    use std::io::Write;
    if warnings.is_empty() {
        return Ok(());
    }
    for warning in warnings {
        println!("\x1b[33mWarning: {warning}\x1b[39m");
    }
    println!("\x1b[33m\nMove your extensions to the extensions/ directory.\x1b[39m");
    println!(
        "\x1b[33mMigration guide: https://github.com/earendil-works/pi/blob/main/packages/coding-agent/CHANGELOG.md#extensions-migration\x1b[39m"
    );
    println!(
        "\x1b[33mDocumentation: https://github.com/earendil-works/pi/blob/main/packages/coding-agent/docs/extensions.md\x1b[39m"
    );
    println!("\x1b[2m\nPress any key to continue...\x1b[22m");
    std::io::stdout().flush()?;
    crossterm::terminal::enable_raw_mode()?;
    let result = loop {
        match crossterm::event::read() {
            Ok(crossterm::event::Event::Key(key))
                if key.kind != crossterm::event::KeyEventKind::Release =>
            {
                break Ok(());
            }
            Ok(_) => {}
            Err(error) => break Err(error),
        }
    };
    let restored = crossterm::terminal::disable_raw_mode();
    result?;
    restored?;
    println!();
    Ok(())
}

fn read_json(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(maho_core::text::strip_bom(&text)).ok()
}
fn write_json(path: &Path, value: &Value, newline: bool) -> std::io::Result<()> {
    let mut text = serde_json::to_string_pretty(value)?;
    if newline {
        text.push('\n');
    }
    maho_support::replace_file(path, text.as_bytes(), None)
}
/// The JSON of a file an older version kept credentials in, `None` when there is no file. Every error
/// names the file.
fn read_auth_source(path: &Path) -> std::io::Result<Option<Value>> {
    let named = |kind, cause: &dyn std::fmt::Display| {
        std::io::Error::new(kind, format!("{}: {cause}", path.display()))
    };
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(named(error.kind(), &error)),
    };
    let invalid = std::io::ErrorKind::InvalidData;
    let text = maho_support::decode_text(&bytes).map_err(|error| named(invalid, &error))?;
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|error| named(invalid, &error))
}

/// Moves the credentials of `oauth.json` and of `apiKeys` in `settings.json` to `auth.json`.
///
/// Runs on every start, whether or not there is an `auth.json`: any command creates an empty one, also when
/// a source could not be read, and a repaired source must still be moved. A credential `auth.json` already
/// has for a provider wins, and the legacy one goes to [`DISPLACED`]. A credential never stays in its source:
/// signing out only empties `auth.json`, and the next start would sign in again with what is left there.
///
/// A source that cannot be read or changed, or a store that cannot be written, gives a warning and the next
/// start tries again.
pub fn migrate_auth_to_auth_json(
    agent: &Path,
    warnings: &mut Vec<String>,
) -> std::io::Result<Vec<String>> {
    let auth = agent.join("auth.json");
    // Left by older versions when a start was interrupted.
    let pending = agent.join(".auth-migration-in-progress");
    let oauth = agent.join("oauth.json");
    let settings = agent.join("settings.json");
    let mut providers = Vec::new();
    let mut displaced = Vec::new();
    let mut step = |found: Vec<Legacy>, clean: &dyn Fn() -> std::io::Result<()>| {
        move_credentials(agent, found, clean, &mut displaced).map(|added| providers.extend(added))
    };
    let half_finished = auth.try_exists()? && pending.try_exists()?;
    let mut moved = if agent.join(MOVING).try_exists()? {
        step(Vec::new(), &|| Ok(()))
    } else {
        Ok(())
    };
    let (oauth_data, settings_data) = match (read_auth_source(&oauth), read_auth_source(&settings))
    {
        (Ok(oauth_data), Ok(settings_data)) => (oauth_data, settings_data),
        (Err(error), _) | (_, Err(error)) if half_finished => return Err(error),
        (oauth_data, settings_data) => {
            for error in [oauth_data.err(), settings_data.err()]
                .into_iter()
                .flatten()
            {
                warnings.push(format!(
                    "Skipped credential migration from {error}. Fix the file, then restart {}.",
                    maho_core::config::app_command()
                ));
            }
            (None, None)
        }
    };
    // OAuth goes first: it is authoritative for its provider, as in the legacy lookup.
    if moved.is_ok()
        && let Some(Value::Object(data)) = oauth_data
    {
        let found = data.into_iter().map(|(provider, credential)| {
            let mut entry = Map::new();
            entry.insert("type".to_owned(), Value::String("oauth".to_owned()));
            if let Value::Object(credential) = credential {
                entry.extend(credential);
            }
            Legacy {
                provider,
                credential: Value::Object(entry),
            }
        });
        moved = step(found.collect(), &|| {
            match maho_support::rename_over(&oauth, &agent.join("oauth.json.migrated")) {
                // Another start was faster.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                result => result,
            }
        });
    }
    let api_keys: Vec<Legacy> = settings_data
        .as_ref()
        .and_then(|settings| settings.get("apiKeys")?.as_object())
        .into_iter()
        .flatten()
        .filter(|(_, key)| key.is_string())
        .map(|(provider, key)| Legacy {
            provider: provider.clone(),
            credential: serde_json::json!({"type":"api_key", "key":key}),
        })
        .collect();
    if moved.is_ok() && !api_keys.is_empty() {
        let moving = api_keys.clone();
        moved = step(api_keys, &|| remove_api_keys(&settings, &moving));
    }
    if let Err(error) = moved {
        warnings.push(format!(
            "Skipped credential migration to {}: {error}. The next start tries again.",
            auth.display()
        ));
    }
    if !displaced.is_empty() {
        warnings.push(format!(
            "{} already has a credential for {}. The older one is kept in {} and is not used.",
            auth.display(),
            displaced.join(", "),
            agent.join(DISPLACED).display()
        ));
    }
    match fs::remove_file(&pending) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(providers),
    }
}

/// Legacy credentials that lost against the one in `auth.json`. Nothing reads them back.
const DISPLACED: &str = "legacy-credentials.json";
/// Credentials that left their source and may not have reached `auth.json` yet.
const MOVING: &str = ".legacy-credentials-moving.json";

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Legacy {
    provider: String,
    credential: Value,
}

fn read_legacy(path: &Path) -> Result<Vec<Legacy>, String> {
    let failed = |error: String| format!("{}: {error}", path.display());
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| failed(error.to_string())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(failed(error.to_string())),
    }
}

/// Readable by the owner only, like `auth.json`.
fn write_legacy(path: &Path, legacy: &[Legacy]) -> Result<(), String> {
    let text = serde_json::to_string_pretty(legacy).map_err(|error| error.to_string())?;
    maho_core::auth_storage::write_auth_file(&path.to_string_lossy(), &text)
}

/// Moves the credentials `found` in one source, and those an interrupted start left in [`MOVING`]. `clean` takes
/// them out of the source. Everything happens under the lock of `auth.json` and each credential is written to
/// its next place before it leaves the last one. Returns the providers added.
fn move_credentials(
    agent: &Path,
    found: Vec<Legacy>,
    clean: &dyn Fn() -> std::io::Result<()>,
    displaced: &mut Vec<String>,
) -> Result<Vec<String>, String> {
    let auth = agent.join("auth.json");
    let moving = agent.join(MOVING);
    let storage = maho_core::auth_storage::FileAuthStorageBackend::new(&auth.to_string_lossy());
    let action = |current: Option<&str>| {
        let mut stored: Map<String, Value> = match current.map(str::trim) {
            None | Some("") => Map::new(),
            Some(text) => serde_json::from_str(text).map_err(|error| error.to_string())?,
        };
        let left = read_legacy(&moving)?;
        let mut kept = read_legacy(&agent.join(DISPLACED))?;
        let kept_before = kept.len();
        let mut added = Vec::new();
        for legacy in left.iter().cloned().chain(found) {
            match stored.get(&legacy.provider) {
                None => {
                    stored.insert(legacy.provider.clone(), legacy.credential.clone());
                    added.push(legacy);
                }
                Some(winner) if *winner == legacy.credential => {}
                Some(_) => {
                    displaced.push(legacy.provider.clone());
                    if !kept.contains(&legacy) {
                        kept.push(legacy);
                    }
                }
            }
        }
        if kept.len() > kept_before {
            write_legacy(&agent.join(DISPLACED), &kept)?;
        }
        if added != left {
            write_legacy(&moving, &added)?;
        }
        if let Err(error) = clean() {
            // Still in the source, so it must not become active: signing out could not remove it.
            write_legacy(&moving, &left)?;
            return Err(error.to_string());
        }
        let next = if added.is_empty() {
            None
        } else {
            Some(serde_json::to_string_pretty(&stored).map_err(|error| error.to_string())?)
        };
        let added = added.into_iter().map(|legacy| legacy.provider).collect();
        Ok((added, next))
    };
    // Still under the lock: a start between the two would find the note and, after a sign-out, sign in again.
    storage.with_lock_then(action, || match fs::remove_file(&moving) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("{}: {error}", moving.display()))
        }
        _ => Ok(()),
    })
}

/// Takes the keys in `moved` out of the settings. A key that was added or changed since they were read stays for
/// the next start.
fn remove_api_keys(settings: &Path, moved: &[Legacy]) -> std::io::Result<()> {
    let mut parsed = Ok(());
    maho_core::settings_manager::with_path_lock(&settings.to_string_lossy(), &mut |current| {
        let mut value: Value = match serde_json::from_str(current?) {
            Ok(value) => value,
            Err(error) => {
                parsed = Err(error);
                return None;
            }
        };
        let keys = value.get_mut("apiKeys")?.as_object_mut()?;
        let before = keys.len();
        keys.retain(|provider, key| {
            !moved
                .iter()
                .any(|legacy| legacy.provider == *provider && legacy.credential["key"] == *key)
        });
        if keys.len() == before {
            return None;
        }
        if keys.is_empty() {
            value.as_object_mut()?.remove("apiKeys");
        }
        Some(format!("{value:#}"))
    })
    .map_err(std::io::Error::other)?;
    Ok(parsed?)
}

pub fn migrate_sessions_from_agent_root(agent: &Path) -> std::io::Result<()> {
    let entries = match fs::read_dir(agent) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        if entry.path().extension().is_none_or(|ext| ext != "jsonl") {
            continue;
        }
        if !entry.path().metadata()?.is_file() {
            continue;
        }
        let text = match fs::read_to_string(entry.path()) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => continue,
            Err(e) => return Err(e),
        };
        let Some(first) = text.lines().next() else {
            continue;
        };
        let Ok(header) = serde_json::from_str::<Value>(first) else {
            continue;
        };
        if header.get("type").and_then(Value::as_str) != Some("session") {
            continue;
        }
        let Some(cwd) = header
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
        else {
            continue;
        };
        let directory = std::path::PathBuf::from(
            maho_core::session_manager::get_default_session_dir_path(cwd, &agent.to_string_lossy()),
        );
        let target = directory.join(entry.file_name());
        if target.exists() {
            continue;
        }
        fs::create_dir_all(directory)?;
        maho_support::rename_over(&entry.path(), &target)?;
    }
    Ok(())
}
pub fn migrate_tools_to_bin(agent: &Path) -> std::io::Result<()> {
    let mut moved = false;
    for binary in ["fd", "rg", "fd.exe", "rg.exe"] {
        let old = agent.join("tools").join(binary);
        if !old.exists() {
            continue;
        }
        let target = agent.join("bin").join(binary);
        fs::create_dir_all(agent.join("bin"))?;
        if target.exists() {
            let _ = fs::remove_file(old);
        } else if fs::rename(old, target).is_ok() {
            moved = true;
        }
    }
    if moved {
        crate::cli::stdout_guard::write_line("Migrated managed binaries tools/ → bin/\n");
    }
    Ok(())
}
pub fn migrate_keybindings_config_file(agent: &Path) -> std::io::Result<()> {
    let path = agent.join("keybindings.json");
    let Some(Value::Object(raw)) = read_json(&path) else {
        return Ok(());
    };
    let result = maho_core::keybindings::migrate_keybindings_config(&raw);
    if result.migrated {
        let _ = write_json(&path, &Value::Object(result.config), true);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MARK: &str = ".auth-migration-in-progress";

    fn migrate(agent: &Path) -> (std::io::Result<Vec<String>>, Vec<String>) {
        let mut warnings = Vec::new();
        let result = migrate_auth_to_auth_json(agent, &mut warnings);
        (result, warnings)
    }

    fn utf16(text: &str) -> Vec<u8> {
        [0xFF, 0xFE]
            .into_iter()
            .chain(text.encode_utf16().flat_map(u16::to_le_bytes))
            .collect()
    }

    #[test]
    fn an_unreadable_source_is_named_and_leaves_every_file_for_the_next_start() {
        const OAUTH: &str = r#"{"anthropic":{"access":"a","refresh":"r","expires":1}}"#;
        const KEYS: &str = r#"{"apiKeys":{"openai":"sk-test"},"theme":"dark"}"#;
        for (broken, other, readable) in [
            ("settings.json", "oauth.json", OAUTH),
            ("oauth.json", "settings.json", KEYS),
        ] {
            for bytes in [
                &b"{\"apiKeys\": "[..],
                &b"\xff\xfe{"[..],
                &b"{\"a\":\"\xe9\"}"[..],
            ] {
                let agent = tempfile::tempdir().expect("agent dir");
                let path = |name: &str| agent.path().join(name);
                fs::write(path(broken), bytes).expect("broken source");
                fs::write(path(other), readable).expect("readable source");
                fs::write(path(MARK), "").expect("mark of an interrupted start");

                let (result, warnings) = migrate(agent.path());

                assert!(result.expect("startup goes on").is_empty());
                assert_eq!(warnings.len(), 1, "{warnings:?}");
                let start = format!(
                    "Skipped credential migration from {}: ",
                    path(broken).display()
                );
                assert!(warnings[0].starts_with(&start), "{warnings:?}");
                assert_eq!(fs::read(path(broken)).expect("kept"), bytes);
                assert_eq!(fs::read_to_string(path(other)).expect("kept"), readable);
                let mut names: Vec<_> = fs::read_dir(agent.path())
                    .expect("agent dir")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect();
                names.sort();
                assert_eq!(names, ["oauth.json", "settings.json"]);

                // The next start, with the file repaired, moves both.
                let fixed = if broken == "oauth.json" { OAUTH } else { KEYS };
                fs::write(path(broken), utf16(fixed)).expect("repaired source");
                let (result, warnings) = migrate(agent.path());
                assert_eq!(result.expect("migrated"), ["anthropic", "openai"]);
                assert!(warnings.is_empty(), "{warnings:?}");
                let auth = read_json(&path("auth.json")).expect("auth.json");
                assert_eq!(auth["anthropic"]["access"], "a");
                assert_eq!(auth["openai"]["key"], "sk-test");
                assert_eq!(
                    read_json(&path("settings.json")).expect("settings.json"),
                    serde_json::json!({"theme": "dark"})
                );
            }
        }
    }

    #[test]
    fn a_half_finished_migration_with_an_unreadable_source_is_an_error_with_the_path() {
        let agent = tempfile::tempdir().expect("agent dir");
        let path = |name: &str| agent.path().join(name);
        fs::write(path("auth.json"), "{}").expect("auth.json");
        fs::write(path(MARK), "").expect("mark");
        fs::write(path("settings.json"), "{").expect("broken source");

        let (result, warnings) = migrate(agent.path());

        let error = result.expect_err("nothing may be cleaned up").to_string();
        assert!(
            error.starts_with(&path("settings.json").display().to_string()),
            "{error}"
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(path(MARK).exists());
    }

    /// Any command creates an empty auth.json, also the start that could not read the settings.
    #[test]
    fn a_repaired_source_is_moved_into_an_existing_auth_json() {
        let agent = tempfile::tempdir().expect("agent dir");
        let path = |name: &str| agent.path().join(name);
        const KEYS: &str = r#"{"apiKeys":{"groq":"gsk","openai":"sk"},"theme":"dark"}"#;
        fs::write(path("auth.json"), "{}").expect("auth.json");
        for _ in 0..2 {
            fs::write(path("settings.json"), &KEYS[..20]).expect("truncated settings");
            let (result, warnings) = migrate(agent.path());
            assert!(result.expect("startup goes on").is_empty());
            assert_eq!(warnings.len(), 1, "{warnings:?}");
        }
        fs::write(path("settings.json"), KEYS).expect("repaired settings");

        let (result, warnings) = migrate(agent.path());
        assert_eq!(result.expect("migrated"), ["groq", "openai"]);
        assert!(warnings.is_empty(), "{warnings:?}");
        let auth = read_json(&path("auth.json")).expect("auth.json");
        assert_eq!(
            auth,
            serde_json::json!({
                "groq": {"type": "api_key", "key": "gsk"},
                "openai": {"type": "api_key", "key": "sk"},
            })
        );
        assert_eq!(
            read_json(&path("settings.json")).expect("settings.json"),
            serde_json::json!({"theme": "dark"})
        );
        let (result, warnings) = migrate(agent.path());
        assert!(result.expect("nothing left").is_empty());
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    /// A legacy credential that lost must not come back when the user signs out of the one that won.
    #[test]
    fn a_displaced_credential_is_kept_aside_and_stays_unused_after_a_sign_out() {
        let agent = tempfile::tempdir().expect("agent dir");
        let path = |name: &str| agent.path().join(name);
        fs::write(
            path("auth.json"),
            r#"{"openai":{"type":"api_key","key":"new"},"groq":{"type":"api_key","key":"same"}}"#,
        )
        .expect("auth.json");
        fs::write(
            path("oauth.json"),
            r#"{"anthropic":{"access":"a","refresh":"r","expires":1}}"#,
        )
        .expect("oauth.json");
        fs::write(
            path("settings.json"),
            r#"{"apiKeys":{"openai":"old","groq":"same","anthropic":"key"},"theme":"dark"}"#,
        )
        .expect("settings.json");

        let (result, warnings) = migrate(agent.path());
        assert_eq!(result.expect("migrated"), ["anthropic"]);
        let backup = path("legacy-credentials.json");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("for openai, anthropic."),
            "{warnings:?}"
        );
        assert!(warnings[0].contains(&backup.display().to_string()));
        let auth = read_json(&path("auth.json")).expect("auth.json");
        assert_eq!(auth["openai"]["key"], "new");
        assert_eq!(auth["anthropic"]["access"], "a");
        assert_eq!(
            read_json(&backup).expect("backup"),
            serde_json::json!([
                {"provider": "openai", "credential": {"type": "api_key", "key": "old"}},
                {"provider": "anthropic", "credential": {"type": "api_key", "key": "key"}},
            ])
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&backup).expect("backup").permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert_eq!(
            read_json(&path("settings.json")).expect("settings.json"),
            serde_json::json!({"theme": "dark"})
        );

        // What /logout leaves.
        fs::write(path("auth.json"), "{}").expect("signed out");
        let (result, warnings) = migrate(agent.path());
        assert!(result.expect("nothing left").is_empty());
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            fs::read_to_string(path("auth.json")).expect("auth.json"),
            "{}"
        );
    }

    /// The start ended after the credential was noted down, before or after it left the settings.
    #[test]
    fn an_interrupted_move_is_finished_once() {
        for in_settings in [true, false] {
            let agent = tempfile::tempdir().expect("agent dir");
            let path = |name: &str| agent.path().join(name);
            fs::write(path("auth.json"), "{}").expect("auth.json");
            let moving = vec![Legacy {
                provider: "groq".to_owned(),
                credential: serde_json::json!({"type": "api_key", "key": "gsk"}),
            }];
            write_legacy(&path(MOVING), &moving).expect("note");
            let settings = if in_settings {
                r#"{"apiKeys":{"groq":"gsk"}}"#
            } else {
                "{}"
            };
            fs::write(path("settings.json"), settings).expect("settings.json");

            let (result, warnings) = migrate(agent.path());
            assert_eq!(result.expect("finished"), ["groq"]);
            assert!(warnings.is_empty(), "{warnings:?}");
            assert_eq!(
                read_json(&path("auth.json")).expect("auth.json")["groq"]["key"],
                "gsk"
            );
            assert_eq!(
                read_json(&path("settings.json")).expect("settings.json"),
                serde_json::json!({})
            );
            fs::write(path("auth.json"), "{}").expect("signed out");
            assert!(migrate(agent.path()).0.expect("nothing left").is_empty());
        }
    }

    /// A key that stays in its source would sign the user in again after every sign-out.
    #[test]
    fn a_source_that_cannot_be_changed_does_not_become_active() {
        let agent = tempfile::tempdir().expect("agent dir");
        let mut displaced = Vec::new();
        let legacy = Legacy {
            provider: "groq".to_owned(),
            credential: serde_json::json!({"type": "api_key", "key": "gsk"}),
        };
        let refuse = || Err(std::io::Error::other("read-only"));
        assert!(move_credentials(agent.path(), vec![legacy], &refuse, &mut displaced).is_err());
        assert!(migrate(agent.path()).0.expect("nothing noted").is_empty());
        assert_eq!(
            read_json(&agent.path().join("auth.json")).expect("auth.json"),
            serde_json::json!({})
        );
    }

    #[test]
    fn only_the_moved_keys_leave_the_settings() {
        let agent = tempfile::tempdir().expect("agent dir");
        let settings = agent.path().join("settings.json");
        let moved: Vec<Legacy> = [("groq", "gsk"), ("openai", "old")]
            .map(|(provider, key)| Legacy {
                provider: provider.to_owned(),
                credential: serde_json::json!({"type": "api_key", "key": key}),
            })
            .into();
        // Changed since the keys were read: openai has a new key, xai is new.
        fs::write(
            &settings,
            r#"{"apiKeys":{"groq":"gsk","openai":"new","xai":"x"},"theme":"dark"}"#,
        )
        .expect("settings.json");
        remove_api_keys(&settings, &moved).expect("removed");
        assert_eq!(
            read_json(&settings).expect("settings.json"),
            serde_json::json!({"apiKeys": {"openai": "new", "xai": "x"}, "theme": "dark"})
        );
    }

    /// Another process that saves its settings must not lose them, nor bring the key back.
    #[test]
    fn keys_do_not_leave_settings_that_another_process_has_locked() {
        const KEYS: &str = r#"{"apiKeys":{"groq":"gsk"}}"#;
        let agent = tempfile::tempdir().expect("agent dir");
        let path = |name: &str| agent.path().join(name);
        fs::write(path("settings.json"), KEYS).expect("settings.json");
        let held = maho_core::lockfile_policy::acquire_lock_sync(
            &path("settings.json").to_string_lossy(),
            0,
        )
        .expect("lock");

        let (result, warnings) = migrate(agent.path());
        assert!(result.expect("startup goes on").is_empty());
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(
            fs::read_to_string(path("settings.json")).expect("kept"),
            KEYS
        );
        assert_eq!(
            fs::read_to_string(path("auth.json")).expect("auth.json"),
            "{}"
        );

        drop(held);
        let (result, warnings) = migrate(agent.path());
        assert_eq!(result.expect("migrated"), ["groq"]);
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn a_damaged_auth_json_keeps_the_sources() {
        const KEYS: &str = r#"{"apiKeys":{"openai":"sk"}}"#;
        let agent = tempfile::tempdir().expect("agent dir");
        let path = |name: &str| agent.path().join(name);
        fs::write(path("auth.json"), "{\"a\"").expect("auth.json");
        fs::write(path("settings.json"), KEYS).expect("settings.json");
        let (result, warnings) = migrate(agent.path());
        assert!(result.expect("startup goes on").is_empty());
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(
            fs::read_to_string(path("auth.json")).expect("kept"),
            "{\"a\""
        );
        assert_eq!(
            fs::read_to_string(path("settings.json")).expect("kept"),
            KEYS
        );
    }
}
