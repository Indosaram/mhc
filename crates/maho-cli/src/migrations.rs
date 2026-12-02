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
    let migrated_auth_providers = migrate_auth_to_auth_json(agent)?;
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
    fs::write(path, text)
}
pub fn migrate_auth_to_auth_json(agent: &Path) -> std::io::Result<Vec<String>> {
    let auth = agent.join("auth.json");
    let pending = agent.join(".auth-migration-in-progress");
    let persisted = auth.try_exists()?;
    if persisted && !pending.try_exists()? {
        return Ok(Vec::new());
    }
    let mut migrated = Map::new();
    let mut providers = Vec::new();
    let oauth = agent.join("oauth.json");
    let settings = agent.join("settings.json");
    let read_source = |path: &Path| -> std::io::Result<Option<Value>> {
        match fs::read_to_string(path) {
            Ok(text) => Ok(Some(serde_json::from_str(maho_core::text::strip_bom(
                &text,
            ))?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    };
    let oauth_data = read_source(&oauth)?;
    let archive_oauth = matches!(oauth_data, Some(Value::Object(_)));
    if let Some(Value::Object(data)) = oauth_data {
        for (provider, credential) in data {
            let mut entry = Map::new();
            entry.insert("type".to_owned(), Value::String("oauth".to_owned()));
            if let Value::Object(credential) = credential {
                entry.extend(credential);
            }
            providers.push(provider.clone());
            migrated.insert(provider, Value::Object(entry));
        }
    }
    let mut cleaned_settings = None;
    if let Some(mut value) = read_source(&settings)?
        && let Some(keys) = value.get_mut("apiKeys").and_then(Value::as_object_mut)
    {
        let before = keys.len();
        keys.retain(|provider, key| {
            if migrated.contains_key(provider) {
                // OAuth is authoritative for this provider, as in the legacy lookup.
                return false;
            }
            if !key.is_string() {
                return true;
            }
            providers.push(provider.clone());
            migrated.insert(
                provider.clone(),
                serde_json::json!({"type":"api_key", "key":key}),
            );
            false
        });
        if keys.is_empty() {
            value
                .as_object_mut()
                .expect("settings object")
                .remove("apiKeys");
            cleaned_settings = Some(value);
        } else if keys.len() != before {
            cleaned_settings = Some(value);
        }
    }
    if !persisted && migrated.is_empty() {
        return Ok(providers);
    }
    if persisted {
        // Never clean up a legacy credential that changed since publication.
        let existing = read_source(&auth)?;
        if !existing
            .as_ref()
            .and_then(Value::as_object)
            .is_some_and(|data| {
                migrated
                    .iter()
                    .all(|(provider, value)| data.get(provider) == Some(value))
            })
        {
            return Err(std::io::Error::other(
                "auth migration sources no longer match auth.json",
            ));
        }
    } else {
        if !pending.try_exists()? {
            fs::File::create_new(&pending)?;
        }
        maho_core::auth_storage::write_auth_file(
            &auth.to_string_lossy(),
            &serde_json::to_string_pretty(&migrated)?,
        )
        .map_err(std::io::Error::other)?;
    }
    // Archive OAuth last: its entries take precedence over same-provider API keys.
    if let Some(value) = cleaned_settings {
        let mut staged = tempfile::NamedTempFile::new_in(agent)?;
        serde_json::to_writer_pretty(&mut staged, &value)?;
        staged
            .as_file()
            .set_permissions(fs::metadata(&settings)?.permissions())?;
        staged.persist(&settings)?;
    }
    if archive_oauth {
        fs::rename(oauth, agent.join("oauth.json.migrated"))?;
    }
    fs::remove_file(pending)?;
    Ok(providers)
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
        let trimmed = cwd
            .strip_prefix('/')
            .or_else(|| cwd.strip_prefix('\\'))
            .unwrap_or(cwd);
        let safe: String = trimmed
            .chars()
            .map(|c| {
                if matches!(c, '/' | '\\' | ':') {
                    '-'
                } else {
                    c
                }
            })
            .collect();
        let directory = agent.join("sessions").join(format!("--{safe}--"));
        let target = directory.join(entry.file_name());
        if target.exists() {
            continue;
        }
        fs::create_dir_all(directory)?;
        fs::rename(entry.path(), target)?;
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
