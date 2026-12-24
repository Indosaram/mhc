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
/// has for a provider wins, and an API key leaves `settings.json` only when `auth.json` holds that key.
///
/// A source that cannot be read, or a store that cannot be written, gives a warning and changes no
/// credential file: the next start tries again.
pub fn migrate_auth_to_auth_json(
    agent: &Path,
    warnings: &mut Vec<String>,
) -> std::io::Result<Vec<String>> {
    let auth = agent.join("auth.json");
    // Left by older versions when a start was interrupted.
    let pending = agent.join(".auth-migration-in-progress");
    let oauth = agent.join("oauth.json");
    let settings = agent.join("settings.json");
    let half_finished = auth.try_exists()? && pending.try_exists()?;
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
            remove_mark(&pending)?;
            return Ok(Vec::new());
        }
    };
    let oauth_credentials = match oauth_data {
        Some(Value::Object(data)) => Some(data),
        _ => None,
    };
    let api_keys: Vec<(String, Value)> = settings_data
        .as_ref()
        .and_then(|settings| settings.get("apiKeys"))
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(_, key)| key.is_string())
        .map(|(provider, key)| (provider.clone(), key.clone()))
        .collect();
    // OAuth goes first: it is authoritative for its provider, as in the legacy lookup.
    let mut found: Vec<(String, Value)> = Vec::new();
    for (provider, credential) in oauth_credentials.iter().flatten() {
        let mut entry = Map::new();
        entry.insert("type".to_owned(), Value::String("oauth".to_owned()));
        if let Value::Object(credential) = credential {
            entry.extend(credential.clone());
        }
        found.push((provider.clone(), Value::Object(entry)));
    }
    for (provider, key) in &api_keys {
        let entry = serde_json::json!({"type":"api_key", "key":key});
        found.push((provider.clone(), entry));
    }
    let (stored, providers) = if found.is_empty() {
        (Map::new(), Vec::new())
    } else {
        match add_credentials(&auth, found) {
            Ok(added) => added,
            Err(error) => {
                warnings.push(format!(
                    "Skipped credential migration to {}: {error}. The next start tries again.",
                    auth.display()
                ));
                return Ok(Vec::new());
            }
        }
    };
    let moved = |provider: &str, key: &Value| {
        stored
            .get(provider)
            .is_some_and(|credential| credential.get("key") == Some(key))
    };
    if let Some(mut value) = settings_data
        && api_keys.iter().any(|(provider, key)| moved(provider, key))
        && let Some(keys) = value.get_mut("apiKeys").and_then(Value::as_object_mut)
    {
        keys.retain(|provider, key| !moved(provider, key));
        if keys.is_empty()
            && let Some(object) = value.as_object_mut()
        {
            object.remove("apiKeys");
        }
        if let Err(error) =
            maho_support::replace_file(&settings, &serde_json::to_vec_pretty(&value)?, None)
        {
            warnings.push(format!(
                "The API keys in {} are in {} now, but could not be removed there: {error}",
                settings.display(),
                auth.display()
            ));
        }
    }
    if oauth_credentials.is_some()
        && let Err(error) = maho_support::rename_over(&oauth, &agent.join("oauth.json.migrated"))
    {
        warnings.push(format!(
            "The credentials in {} are in {} now, but it could not be renamed: {error}",
            oauth.display(),
            auth.display()
        ));
    }
    remove_mark(&pending)?;
    Ok(providers)
}

fn remove_mark(mark: &Path) -> std::io::Result<()> {
    match fs::remove_file(mark) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Adds the credentials of the providers `auth` has none for, under its lock. Returns everything the store
/// then holds and the providers that were added.
fn add_credentials(
    auth: &Path,
    found: Vec<(String, Value)>,
) -> Result<(Map<String, Value>, Vec<String>), String> {
    maho_core::auth_storage::FileAuthStorageBackend::new(&auth.to_string_lossy()).with_lock(
        |current| {
            let mut stored: Map<String, Value> = match current.map(str::trim) {
                None | Some("") => Map::new(),
                Some(text) => serde_json::from_str(text).map_err(|error| error.to_string())?,
            };
            let mut added = Vec::new();
            for (provider, credential) in found {
                if !stored.contains_key(&provider) {
                    stored.insert(provider.clone(), credential);
                    added.push(provider);
                }
            }
            let next = if added.is_empty() {
                None
            } else {
                Some(serde_json::to_string_pretty(&stored).map_err(|error| error.to_string())?)
            };
            Ok(((stored, added), next))
        },
    )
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

    #[test]
    fn a_stored_credential_wins_and_a_key_it_displaces_stays_in_the_settings() {
        let agent = tempfile::tempdir().expect("agent dir");
        let path = |name: &str| agent.path().join(name);
        let stored = serde_json::json!({
            "openai": {"type": "api_key", "key": "new"},
            "groq": {"type": "api_key", "key": "same"},
        });
        fs::write(path("auth.json"), stored.to_string()).expect("auth.json");
        fs::write(
            path("oauth.json"),
            r#"{"anthropic":{"access":"a","refresh":"r","expires":1}}"#,
        )
        .expect("oauth.json");
        fs::write(
            path("settings.json"),
            r#"{"apiKeys":{"openai":"old","groq":"same","anthropic":"key"}}"#,
        )
        .expect("settings.json");

        for added in [&["anthropic"][..], &[]] {
            let (result, warnings) = migrate(agent.path());
            assert_eq!(result.expect("migrated"), added);
            assert!(warnings.is_empty(), "{warnings:?}");
            let auth = read_json(&path("auth.json")).expect("auth.json");
            assert_eq!(auth["openai"], stored["openai"]);
            assert_eq!(auth["groq"], stored["groq"]);
            assert_eq!(auth["anthropic"]["access"], "a");
            assert_eq!(
                read_json(&path("settings.json")).expect("settings.json"),
                serde_json::json!({"apiKeys": {"openai": "old", "anthropic": "key"}})
            );
            assert!(path("oauth.json.migrated").exists());
            assert!(!path("oauth.json").exists());
        }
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
