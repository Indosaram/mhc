use maho_cli::migrations::run_migrations;
use std::fs;
fn fixture() -> (
    tempfile::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    let root = tempfile::tempdir().expect("tempdir");
    let home = root.path().join("home");
    let cwd = root.path().join("project");
    let agent = home.join(".omo/agent");
    fs::create_dir_all(&agent).expect("mkdir");
    fs::create_dir_all(&cwd).expect("mkdir");
    (root, home, cwd, agent)
}
#[test]
fn first_run_moves_sessions_and_records_completed_scans() {
    let (_root, home, cwd, agent) = fixture();
    fs::write(
        agent.join("planted.jsonl"),
        "{\"type\":\"session\",\"cwd\":\"/tmp/marker-planted-cwd\"}\n",
    )
    .expect("write");
    fs::create_dir(cwd.join(".pi")).expect("mkdir");
    fs::write(cwd.join(".pi/settings.json"), "{}").expect("write");
    run_migrations(&cwd, &home, &agent).expect("migrate");
    assert!(
        agent
            .join("sessions/--tmp-marker-planted-cwd--/planted.jsonl")
            .exists()
    );
    assert!(cwd.join(".omo/settings.json").exists());
    assert!(cwd.join(".pi/settings.json").exists());
    assert_eq!(
        maho_cli::migrations_state::read_completed_scan_migrations(&agent).len(),
        3
    );
}
#[test]
fn second_run_skips_scans_when_marker_is_present() {
    let (_root, home, cwd, agent) = fixture();
    maho_cli::migrations_state::write_completed_scan_migrations(
        &maho_cli::migrations_state::SCAN_MIGRATIONS,
        &agent,
    )
    .expect("marker");
    fs::write(
        agent.join("planted.jsonl"),
        "{\"type\":\"session\",\"cwd\":\"/tmp/example\"}\n",
    )
    .expect("write");
    run_migrations(&cwd, &home, &agent).expect("migrate");
    assert!(agent.join("planted.jsonl").exists());
}
#[test]
fn malformed_marker_runs_scans_when_schema_is_unknown() {
    let (_root, home, cwd, agent) = fixture();
    fs::write(
        agent.join("migrations-state.json"),
        "{\"schemaVersion\":999,\"completed\":[]}",
    )
    .expect("marker");
    fs::write(
        agent.join("planted.jsonl"),
        "{\"type\":\"session\",\"cwd\":\"/tmp/example\"}\n",
    )
    .expect("write");
    run_migrations(&cwd, &home, &agent).expect("migrate");
    assert!(!agent.join("planted.jsonl").exists());
    assert!(
        agent
            .join("sessions/--tmp-example--/planted.jsonl")
            .exists()
    );
}
#[test]
fn a_session_with_a_very_long_cwd_moves_to_the_folder_sessions_are_read_from() {
    let (_root, home, cwd, agent) = fixture();
    let long = format!("/work/{}", "x".repeat(300));
    fs::write(
        agent.join("planted.jsonl"),
        format!("{{\"type\":\"session\",\"cwd\":\"{long}\"}}\n"),
    )
    .expect("write");
    run_migrations(&cwd, &home, &agent).expect("migrate");
    let folder =
        maho_core::session_manager::get_default_session_dir_path(&long, &agent.to_string_lossy());
    assert!(!agent.join("planted.jsonl").exists());
    assert!(std::path::Path::new(&folder).join("planted.jsonl").exists());
}
#[test]
fn preserves_existing_files_when_merging_nested_legacy_config() {
    let (_root, home, cwd, agent) = fixture();
    fs::write(agent.join("settings.json"), "{}").expect("write");
    let old = home.join(".omo/.pi/agent");
    fs::create_dir_all(&old).expect("mkdir");
    fs::write(old.join("settings.json"), "legacy").expect("write");
    fs::write(old.join("models.json"), "{}").expect("write");
    run_migrations(&cwd, &home, &agent).expect("migrate");
    assert_eq!(fs::read(agent.join("settings.json")).expect("read"), b"{}");
    assert!(agent.join("models.json").exists());
    assert!(old.join("settings.json").exists());
}
#[test]
fn copies_brand_state_without_overwriting_or_copying_cache() {
    let root = tempfile::tempdir().expect("tempdir");
    let old = root.path().join("old");
    let new = root.path().join("new");
    fs::create_dir_all(old.join("cache")).expect("mkdir");
    fs::write(old.join("models.json"), "{}").expect("write");
    let result = maho_cli::brand_dir_migration::migrate_engine_state_to_brand_dir(&old, &new)
        .expect("migrate");
    assert!(result.migrated);
    assert!(old.join("models.json").exists());
    assert!(new.join("models.json").exists());
    assert!(!new.join("cache").exists());
}

#[cfg(unix)]
#[test]
fn brand_copy_preserves_symbolic_links_instead_of_dereferencing() {
    let root = tempfile::tempdir_in(".").expect("isolated relative tree");
    let old = root.path().join("old");
    let new = root.path().join("new");
    fs::create_dir(&old).expect("legacy directory");
    fs::write(root.path().join("external"), "external fixture").expect("external fixture");
    std::os::unix::fs::symlink("../external", old.join("linked")).expect("relative link");
    maho_cli::brand_dir_migration::migrate_engine_state_to_brand_dir(&old, &new)
        .expect("migration");
    assert!(
        fs::symlink_metadata(new.join("linked"))
            .expect("destination metadata")
            .file_type()
            .is_symlink()
    );
    assert!(
        fs::read_link(new.join("linked"))
            .expect("link target")
            .is_absolute()
    );
    assert_eq!(
        fs::canonicalize(new.join("linked")).expect("target"),
        fs::canonicalize(root.path().join("external")).expect("source path")
    );
    assert_eq!(
        fs::read_to_string(root.path().join("external")).expect("source"),
        "external fixture"
    );
}

#[test]
fn brand_copy_skips_desktop_reserved_directories_case_insensitively() {
    let root = tempfile::tempdir().expect("tempdir");
    let old = root.path().join("old");
    let new = root.path().join("new");
    fs::create_dir_all(old.join("Desktop.init-test")).expect("desktop init dir");
    fs::create_dir_all(old.join("desktop")).expect("desktop dir");
    fs::write(old.join("Desktop.init-test/state"), "desktop").expect("desktop content");
    fs::write(old.join("desktop/state"), "desktop").expect("desktop content");
    maho_cli::brand_dir_migration::migrate_engine_state_to_brand_dir(&old, &new).expect("migrate");
    // senpi `isDesktopReserved` folds case only on darwin/win32 (case-insensitive filesystems).
    assert_eq!(
        new.join("Desktop.init-test").exists(),
        !cfg!(any(target_os = "macos", target_os = "windows"))
    );
    assert!(!new.join("desktop").exists());
}

#[test]
fn legacy_merge_copies_without_removing_and_skips_regenerable_entries() {
    let root = tempfile::tempdir().expect("tempdir");
    let old = root.path().join("old");
    let new = root.path().join("new");
    fs::create_dir_all(old.join("cache")).expect("cache");
    fs::create_dir_all(old.join("nested")).expect("nested");
    fs::write(old.join("cache/item"), "cache").expect("cache item");
    fs::write(old.join("nested/settings.json"), "legacy").expect("nested settings");
    maho_cli::legacy_senpi_dir_migration::migrate_path_preserving_existing(&old, &new, "test")
        .expect("migrate");
    assert!(old.join("nested/settings.json").exists());
    assert_eq!(
        fs::read(new.join("nested/settings.json")).expect("copied setting"),
        b"legacy"
    );
    assert!(!new.join("cache").exists());
}
// senpi keybindings-migration.test.ts: runMigrations rewrites old key names in keybindings.json.
#[test]
fn upstream_keybindings_old_names_are_rewritten_to_namespaced_ids() {
    let (_root, home, cwd, agent) = fixture();
    fs::write(
        agent.join("keybindings.json"),
        "{\n  \"cursorUp\": [\"up\", \"ctrl+p\"],\n  \"expandTools\": \"ctrl+x\"\n}\n",
    )
    .expect("write");
    run_migrations(&cwd, &home, &agent).expect("migrate");
    let migrated: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(agent.join("keybindings.json")).unwrap()).unwrap();
    assert_eq!(
        migrated,
        serde_json::json!({"tui.editor.cursorUp": ["up", "ctrl+p"], "app.tools.expand": "ctrl+x"})
    );
}
#[test]
fn upstream_keybindings_keep_the_namespaced_value_when_both_names_exist() {
    let (_root, home, cwd, agent) = fixture();
    fs::write(
        agent.join("keybindings.json"),
        "{\"expandTools\": \"ctrl+x\", \"app.tools.expand\": \"ctrl+y\"}",
    )
    .expect("write");
    run_migrations(&cwd, &home, &agent).expect("migrate");
    let migrated: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(agent.join("keybindings.json")).unwrap()).unwrap();
    assert_eq!(migrated, serde_json::json!({"app.tools.expand": "ctrl+y"}));
}
// senpi config-value-migration.test.ts: migrations never rewrite credential values and never fail
// on an unreadable models.json.
#[test]
fn upstream_uppercase_auth_values_stay_unchanged() {
    let (_root, home, cwd, agent) = fixture();
    let auth = serde_json::json!({
        "anthropic": {"type": "api_key", "key": "ANTHROPIC_API_KEY"},
        "openai": {"type": "api_key", "key": "$OPENAI_API_KEY"},
        "opencode": {"type": "api_key", "key": "public"},
        "github": {"type": "oauth", "access": "ACCESS_TOKEN", "refresh": "REFRESH_TOKEN", "expires": 1},
    });
    fs::write(
        agent.join("auth.json"),
        format!("{}\n", serde_json::to_string_pretty(&auth).unwrap()),
    )
    .expect("write");
    run_migrations(&cwd, &home, &agent).expect("migrate");
    let migrated: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(agent.join("auth.json")).unwrap()).unwrap();
    assert_eq!(migrated, auth);
}
#[test]
fn upstream_malformed_or_blank_models_json_survives_migrations_byte_identical() {
    for content in ["{\n  \"providers\": {\n", ""] {
        let (_root, home, cwd, agent) = fixture();
        fs::write(agent.join("models.json"), content).expect("write");
        run_migrations(&cwd, &home, &agent).expect("migrations do not fail");
        assert_eq!(
            fs::read_to_string(agent.join("models.json")).unwrap(),
            content
        );
    }
}
#[cfg(unix)]
#[test]
fn moving_api_keys_keeps_a_symlinked_settings_file() {
    let (_root, home, cwd, agent) = fixture();
    let dotfile = home.join("settings-dotfile.json");
    fs::write(&dotfile, r#"{"theme":"dark","apiKeys":{"openai":"k"}}"#).expect("write");
    let link = agent.join("settings.json");
    std::os::unix::fs::symlink(&dotfile, &link).expect("symlink");
    run_migrations(&cwd, &home, &agent).expect("migrate");
    assert_eq!(fs::read_link(&link).expect("still a link"), dotfile);
    let settings: serde_json::Value =
        serde_json::from_slice(&fs::read(&dotfile).expect("read")).expect("json");
    assert_eq!(settings["theme"], "dark");
    assert!(settings.get("apiKeys").is_none());
}
