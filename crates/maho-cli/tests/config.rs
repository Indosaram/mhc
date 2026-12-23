use maho_cli::config::resolve_shipped_asset_dir;
#[test]
fn asset_override_requires_probe_and_falls_back_to_installation() {
    let root = tempfile::tempdir().unwrap();
    let preferred = root.path().join("preferred");
    let installed = root.path().join("installed");
    std::fs::create_dir_all(preferred.join("theme")).unwrap();
    assert_eq!(
        resolve_shipped_asset_dir(&preferred, &installed, "theme", "dark.json"),
        installed.join("theme")
    );
    std::fs::write(preferred.join("theme/dark.json"), "{}").unwrap();
    assert_eq!(
        resolve_shipped_asset_dir(&preferred, &installed, "theme", "dark.json"),
        preferred.join("theme")
    );
}

// senpi config.test.ts "shipped asset directories": a foreign PACKAGE_DIR root that does not ship an
// asset answers with the running install; one that ships it wins. The running install is a native
// binary layout built from the repository's real asset files.
#[test]
fn upstream_shipped_asset_directories_prefer_a_root_that_ships_them() {
    let workspace = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let sources = [
        (
            "theme",
            workspace.join("crates/maho-interactive/src/theme/dark.json"),
        ),
        (
            "export-html",
            workspace.join("crates/maho-core/src/export_html/templates/template.html"),
        ),
        (
            "assets",
            workspace.join("crates/maho-interactive/assets/clankolas.png"),
        ),
    ];
    let installed = tempfile::tempdir().unwrap();
    for (directory, probe) in maho_cli::config::SHIPPED_ASSETS {
        let source = &sources
            .iter()
            .find(|(name, _)| *name == directory)
            .expect("asset source")
            .1;
        std::fs::create_dir_all(installed.path().join(directory)).unwrap();
        std::fs::copy(source, installed.path().join(directory).join(probe))
            .expect("real shipped asset");
        let foreign = tempfile::tempdir().unwrap();
        let resolved =
            resolve_shipped_asset_dir(foreign.path(), installed.path(), directory, probe);
        assert!(
            resolved.join(probe).exists(),
            "{directory}: the running install answers"
        );
        assert_eq!(resolved, installed.path().join(directory));
        let relocated = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(relocated.path().join(directory)).unwrap();
        std::fs::write(relocated.path().join(directory).join(probe), "").unwrap();
        assert_eq!(
            resolve_shipped_asset_dir(relocated.path(), installed.path(), directory, probe),
            relocated.path().join(directory),
            "{directory}: the override wins"
        );
    }
}

#[test]
fn expand_tilde_path_normalizes_like_normalize_path() {
    let home = maho_core::config::home_dir();
    assert_eq!(maho_cli::config::expand_tilde_path("~"), home);
    assert_eq!(
        maho_cli::config::expand_tilde_path("/abs/out.html"),
        "/abs/out.html"
    );
}

/// The agent directory the binary selects with nothing but `vars` in its environment.
fn selected_agent_dir(vars: &[(&str, &std::path::Path)]) -> std::path::PathBuf {
    let cwd = tempfile::tempdir().expect("temp dir");
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_mhc"));
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .envs(vars.iter().copied())
        .current_dir(cwd.path())
        .args(["config", "agent-dir", "--json"]);
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    let output = command.output().expect("mhc");
    assert!(output.status.success(), "{output:?}");
    let record: serde_json::Value = serde_json::from_slice(&output.stdout).expect("json record");
    std::path::PathBuf::from(record["dir"].as_str().expect("dir"))
}

#[test]
fn an_empty_home_falls_back_to_the_user_profile() {
    let profile = tempfile::tempdir().unwrap();
    assert_eq!(
        selected_agent_dir(&[
            ("HOME", std::path::Path::new("")),
            ("USERPROFILE", profile.path()),
        ]),
        profile.path().join(".omo").join("agent")
    );
}

#[cfg(unix)]
#[test]
fn a_missing_home_falls_back_to_the_account_home() {
    let account = maho_config::account_home().expect("account home");
    assert_eq!(selected_agent_dir(&[]), account.join(".omo").join("agent"));
}
