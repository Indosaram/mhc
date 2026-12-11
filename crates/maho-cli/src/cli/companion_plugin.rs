//! `mhc senpi-install install|uninstall`: registers (or unregisters) the OmO JavaScript Senpi
//! companion plugin in the `packages` list of the shared agent directory's `settings.json`
//! (docs/cleanroom/specs/cli-surface.md section 3). The plugin comes from the OmO JavaScript
//! distribution and is not shipped with mhc; this command only edits settings. It prints one JSON
//! line per run; the keys are an interface scripts parse.

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const PLUGIN_PATH_ENV: &str = "OMO_SENPI_PLUGIN_PATH";
pub const PLUGIN_PACKAGE_NAME: &str = "@code-yeongyu/omo-senpi";
/// Older mhc builds wrote a launcher at `~/.local/bin/omo` carrying this text; uninstall removes it.
pub const LAUNCHER_MARKER: &str = "omo-local-launcher";
const DEFAULT_PLUGIN_DIR: &str = "packages/omo-senpi/plugin";
/// Sibling packages of an OmO checkout whose tools the plugin already provides.
const SHADOWING_PACKAGES: [&str; 2] = ["packages/pi-goal", "packages/pi-webfetch"];

const USAGE: &str = "Usage: mhc senpi-install install|uninstall

Registers (install) or unregisters (uninstall) the OmO Senpi companion plugin in the packages
list of <agent dir>/settings.json, backing the file up first. Prints one JSON line.

The plugin directory is $OMO_SENPI_PLUGIN_PATH when set, else ./packages/omo-senpi/plugin.
The plugin is part of the OmO JavaScript distribution; mhc does not ship it.
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Install,
    Uninstall,
}

impl Action {
    fn name(self) -> &'static str {
        match self {
            Self::Install => "install",
            Self::Uninstall => "uninstall",
        }
    }
}

/// Every location one run reads or writes.
#[derive(Debug, Clone)]
pub struct Paths {
    pub cwd: PathBuf,
    pub agent_dir: PathBuf,
    pub home: PathBuf,
    pub plugin_dir: PathBuf,
}

/// `mhc senpi-install ...`; returns the exit code. Usage errors are `Err` (stderr, exit 1).
pub fn run_senpi_install_command(args: &[String]) -> Result<i32, String> {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        maho_core::output_guard::maho_write_stdout(USAGE);
        return Ok(0);
    }
    let action = match args {
        [action] if action == "install" => Action::Install,
        [action] if action == "uninstall" => Action::Uninstall,
        _ => {
            return Err(format!(
                "mhc senpi-install: the action must be `install` or `uninstall`\n\n{USAGE}"
            ));
        }
    };
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    let plugin = std::env::var(PLUGIN_PATH_ENV)
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_PLUGIN_DIR.to_owned());
    let paths = Paths {
        plugin_dir: resolve(&cwd, &plugin),
        agent_dir: PathBuf::from(maho_core::config::get_agent_dir()),
        home: PathBuf::from(maho_core::config::home_dir()),
        cwd,
    };
    let (line, code) = match run(action, &paths) {
        Ok(result) => (result, 0),
        Err(error) => (json!({"ok": false, "error": error}), 1),
    };
    maho_core::output_guard::maho_write_stdout(&format!("{line}\n"));
    Ok(code)
}

/// Performs `action`; the `Ok` value is the success result line.
pub fn run(action: Action, paths: &Paths) -> Result<Value, String> {
    if action == Action::Install {
        validate_plugin_dir(&paths.plugin_dir)?;
    }
    let settings_path = paths.agent_dir.join("settings.json");
    let (original_bytes, before) = read_settings(&settings_path)?;
    let plugin = paths.plugin_dir.to_string_lossy().into_owned();
    let packages = packages_of(&before, &settings_path)?;
    let mut after = before.clone();
    let removed = match action {
        Action::Install => {
            let mut next = install_packages(packages.unwrap_or_default(), &plugin, paths);
            if !next.contains(&plugin) {
                next.push(plugin.clone());
            }
            after.insert("packages".to_owned(), json!(next));
            None
        }
        Action::Uninstall => {
            let mut removed = false;
            if let Some(packages) = packages {
                let listed = packages.len();
                let kept: Vec<String> = packages
                    .into_iter()
                    .filter(|entry| *entry != plugin)
                    .collect();
                removed = kept.len() != listed;
                after.insert("packages".to_owned(), json!(kept));
            }
            Some(removed)
        }
    };
    let backup_path = write_settings(&paths.agent_dir, &settings_path, original_bytes, &after)?;
    if action == Action::Uninstall {
        remove_old_launcher(&paths.home)?;
    }
    Ok(json!({
        "ok": true,
        "action": action.name(),
        "agent_dir": paths.agent_dir.to_string_lossy(),
        "settings_path": settings_path.to_string_lossy(),
        "plugin_path": plugin,
        "launcher_path": Value::Null,
        "changed": after != before,
        "backup_path": backup_path.to_string_lossy(),
        "removed": removed,
    }))
}

fn resolve(base: &Path, value: &str) -> PathBuf {
    let path = Path::new(value);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    };
    PathBuf::from(maho_core::paths::lexical_resolve(&joined.to_string_lossy()))
}

fn package_name(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join("package.json")).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    value.get("name")?.as_str().map(str::to_owned)
}

fn validate_plugin_dir(dir: &Path) -> Result<(), String> {
    let shown = dir.display();
    if !dir.is_dir() {
        return Err(format!(
            "companion plugin directory {shown} does not exist; the plugin comes from the OmO \
             JavaScript distribution (packages/omo-senpi/plugin), is not shipped with mhc, and can \
             be pointed at with {PLUGIN_PATH_ENV}"
        ));
    }
    match package_name(dir) {
        Some(name) if name == PLUGIN_PACKAGE_NAME => {}
        Some(name) => {
            return Err(format!(
                "{shown}/package.json names {name:?}, not {PLUGIN_PACKAGE_NAME:?}"
            ));
        }
        None => {
            return Err(format!(
                "{shown} has no readable package.json with a name (expected {PLUGIN_PACKAGE_NAME:?})"
            ));
        }
    }
    let runtime = dir.join("runtime/ast-grep-mcp");
    let manifest_path = runtime.join("manifest.json");
    if !manifest_path.exists() {
        return Ok(());
    }
    let manifest: Value = std::fs::read_to_string(&manifest_path)
        .map_err(|error| error.to_string())
        .and_then(|text| serde_json::from_str(&text).map_err(|error| error.to_string()))
        .map_err(|error| format!("{} is unreadable: {error}", manifest_path.display()))?;
    let script = runtime.join("cli.js");
    let bytes = std::fs::read(&script)
        .map_err(|error| format!("{} is missing or unreadable: {error}", script.display()))?;
    let actual = format!("{:x}", Sha256::digest(&bytes));
    let expected = manifest
        .get("sha256")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if expected != actual {
        return Err(format!(
            "{} sha256 {actual} does not match the manifest value {expected:?} in {shown}",
            script.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Some(mode) = manifest.get("mode").and_then(Value::as_u64) {
            let bits = std::fs::metadata(&script)
                .map_err(|error| error.to_string())?
                .permissions()
                .mode()
                & 0o777;
            if u64::from(bits) != mode {
                return Err(format!(
                    "{} has mode {bits:o}, the manifest in {shown} requires {mode:o}",
                    script.display()
                ));
            }
        }
    }
    Ok(())
}

/// A settings file as read: its original bytes (`None` when absent) and the parsed object.
type SettingsFile = (Option<Vec<u8>>, Map<String, Value>);

/// Reads the settings file at `path`; a missing file reads as an empty object.
fn read_settings(path: &Path) -> Result<SettingsFile, String> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((None, Map::new()));
        }
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(object)) => Ok((Some(bytes), object)),
        _ => Err(format!("{} is not a JSON object", path.display())),
    }
}

fn packages_of(settings: &Map<String, Value>, path: &Path) -> Result<Option<Vec<String>>, String> {
    let Some(value) = settings.get("packages") else {
        return Ok(None);
    };
    value
        .as_array()
        .and_then(|entries| {
            entries
                .iter()
                .map(|entry| entry.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
        })
        .map(Some)
        .ok_or_else(|| {
            format!(
                "`packages` in {} is not an array of strings",
                path.display()
            )
        })
}

/// Deduplicates and drops stale plugin copies and shadowing sibling packages; order is kept.
fn install_packages(packages: Vec<String>, plugin: &str, paths: &Paths) -> Vec<String> {
    let shadowing: Vec<PathBuf> = SHADOWING_PACKAGES
        .iter()
        .map(|relative| resolve(&paths.cwd, relative))
        .collect();
    let mut kept: Vec<String> = Vec::new();
    for entry in packages {
        if kept.contains(&entry) {
            continue;
        }
        if entry != plugin {
            let target = resolve(&paths.agent_dir, &entry);
            let stale_copy = target != paths.plugin_dir
                && target.is_dir()
                && package_name(&target).as_deref() == Some(PLUGIN_PACKAGE_NAME);
            if stale_copy || shadowing.contains(&target) {
                continue;
            }
        }
        kept.push(entry);
    }
    kept
}

/// Backs the settings up, then replaces them atomically; returns the backup path. A symlinked
/// settings file (dotfiles) is written through to its target, which keeps its mode.
fn write_settings(
    agent_dir: &Path,
    settings_path: &Path,
    original: Option<Vec<u8>>,
    settings: &Map<String, Value>,
) -> Result<PathBuf, String> {
    std::fs::create_dir_all(agent_dir)
        .map_err(|error| format!("cannot create {}: {error}", agent_dir.display()))?;
    let target = write_target(settings_path)?;
    let directory = target.parent().unwrap_or(agent_dir);
    let permissions = std::fs::metadata(&target)
        .ok()
        .map(|metadata| metadata.permissions());
    let backup = original.unwrap_or_else(|| b"{}\n".to_vec());
    let backup_path = create_backup(settings_path, &backup)?;
    let mut text = serde_json::to_string_pretty(settings).map_err(|error| error.to_string())?;
    text.push('\n');
    let mut temporary = tempfile::NamedTempFile::new_in(directory)
        .map_err(|error| format!("cannot write in {}: {error}", directory.display()))?;
    temporary
        .write_all(text.as_bytes())
        .and_then(|()| temporary.as_file().sync_all())
        .map_err(|error| format!("cannot write settings: {error}"))?;
    if let Some(permissions) = permissions {
        temporary
            .as_file()
            .set_permissions(permissions)
            .map_err(|error| format!("cannot keep the mode of {}: {error}", target.display()))?;
    }
    temporary
        .persist(&target)
        .map_err(|error| format!("cannot replace {}: {}", target.display(), error.error))?;
    Ok(backup_path)
}

/// The file a settings write replaces: the settings path, or for a symlink its final target so
/// the link survives. A link whose target is missing is refused rather than replaced.
fn write_target(settings_path: &Path) -> Result<PathBuf, String> {
    match std::fs::symlink_metadata(settings_path) {
        Ok(metadata) if metadata.file_type().is_symlink() => std::fs::canonicalize(settings_path)
            .map_err(|error| {
                format!(
                    "cannot resolve the symlink {}: {error}",
                    settings_path.display()
                )
            }),
        _ => Ok(settings_path.to_path_buf()),
    }
}

/// `<settings>.<unix seconds>.backup`, else `<settings>.<unix seconds>-<n>.backup` with the
/// smallest free `n`; created with create-new so an existing backup is never overwritten.
fn create_backup(settings_path: &Path, bytes: &[u8]) -> Result<PathBuf, String> {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let base = settings_path.to_string_lossy();
    for attempt in 0u32.. {
        let candidate = PathBuf::from(if attempt == 0 {
            format!("{base}.{seconds}.backup")
        } else {
            format!("{base}.{seconds}-{attempt}.backup")
        });
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut file) => {
                file.write_all(bytes)
                    .map_err(|error| format!("cannot write {}: {error}", candidate.display()))?;
                return Ok(candidate);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(format!("cannot create {}: {error}", candidate.display())),
        }
    }
    Err("no free backup name".to_owned())
}

fn remove_old_launcher(home: &Path) -> Result<(), String> {
    let launcher = home.join(".local/bin/omo");
    let Ok(bytes) = std::fs::read(&launcher) else {
        return Ok(());
    };
    if String::from_utf8_lossy(&bytes).contains(LAUNCHER_MARKER) {
        std::fs::remove_file(&launcher)
            .map_err(|error| format!("cannot remove {}: {error}", launcher.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _root: tempfile::TempDir,
        paths: Paths,
    }

    impl Fixture {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let base = root.path().to_path_buf();
            let paths = Paths {
                cwd: base.join("checkout"),
                agent_dir: base.join("agent"),
                home: base.join("home"),
                plugin_dir: base.join("checkout/packages/omo-senpi/plugin"),
            };
            std::fs::create_dir_all(&paths.cwd).unwrap();
            Self { _root: root, paths }
        }

        fn with_plugin(self) -> Self {
            write_package(&self.paths.plugin_dir, PLUGIN_PACKAGE_NAME);
            self
        }

        fn settings_path(&self) -> PathBuf {
            self.paths.agent_dir.join("settings.json")
        }

        fn write_settings(&self, text: &str) {
            std::fs::create_dir_all(&self.paths.agent_dir).unwrap();
            std::fs::write(self.settings_path(), text).unwrap();
        }

        fn settings(&self) -> Value {
            serde_json::from_slice(&std::fs::read(self.settings_path()).unwrap()).unwrap()
        }

        fn plugin(&self) -> String {
            self.paths.plugin_dir.to_string_lossy().into_owned()
        }
    }

    fn write_package(dir: &Path, name: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("package.json"), json!({"name": name}).to_string()).unwrap();
    }

    #[test]
    fn install_deduplicates_appends_the_plugin_and_backs_up_the_original() {
        // Given settings with a duplicate entry and another key, and a valid plugin.
        let fixture = Fixture::new().with_plugin();
        let original = r#"{"editor":"vim","packages":["alpha","alpha"]}"#;
        fixture.write_settings(original);
        // When installing.
        let result = run(Action::Install, &fixture.paths).unwrap();
        // Then the packages are deduplicated plus the plugin, the other key stays, a backup holds the original.
        let settings = fixture.settings();
        assert_eq!(settings["packages"], json!(["alpha", fixture.plugin()]));
        assert_eq!(settings["editor"], json!("vim"));
        assert_eq!(result["changed"], json!(true));
        assert_eq!(result["ok"], json!(true));
        assert_eq!(result["removed"], Value::Null);
        let backup = PathBuf::from(result["backup_path"].as_str().unwrap());
        assert_eq!(std::fs::read(backup).unwrap(), original.as_bytes());
    }

    #[test]
    fn a_second_install_changes_nothing_but_still_makes_a_distinct_backup() {
        // Given an installed plugin.
        let fixture = Fixture::new().with_plugin();
        let first = run(Action::Install, &fixture.paths).unwrap();
        let installed = fixture.settings();
        // When installing again.
        let second = run(Action::Install, &fixture.paths).unwrap();
        // Then the settings are unchanged and the second backup has its own name.
        assert_eq!(fixture.settings(), installed);
        assert_eq!(second["changed"], json!(false));
        assert_ne!(first["backup_path"], second["backup_path"]);
        assert!(Path::new(second["backup_path"].as_str().unwrap()).exists());
    }

    #[test]
    fn install_drops_a_relative_entry_pointing_at_another_plugin_copy() {
        // Given a stale copy of the plugin referenced relative to the agent directory.
        let fixture = Fixture::new().with_plugin();
        write_package(
            &fixture.paths.agent_dir.join("old-plugin"),
            PLUGIN_PACKAGE_NAME,
        );
        fixture.write_settings(r#"{"packages":["./old-plugin","beta"]}"#);
        // When installing.
        run(Action::Install, &fixture.paths).unwrap();
        // Then the stale entry is gone and the plugin is listed once.
        assert_eq!(
            fixture.settings()["packages"],
            json!(["beta", fixture.plugin()])
        );
    }

    #[test]
    fn install_drops_the_shadowing_sibling_packages_of_the_checkout() {
        // Given the checkout's pi-goal package in settings.
        let fixture = Fixture::new().with_plugin();
        let pi_goal = fixture.paths.cwd.join("packages/pi-goal");
        fixture.write_settings(&json!({"packages": [pi_goal.to_string_lossy()]}).to_string());
        // When installing.
        run(Action::Install, &fixture.paths).unwrap();
        // Then it is removed.
        assert_eq!(fixture.settings()["packages"], json!([fixture.plugin()]));
    }

    #[test]
    fn a_missing_plugin_directory_fails_without_touching_settings() {
        // Given settings but no plugin directory.
        let fixture = Fixture::new();
        fixture.write_settings(r#"{"packages":["alpha"]}"#);
        let before = std::fs::read(fixture.settings_path()).unwrap();
        // When installing.
        let error = run(Action::Install, &fixture.paths).unwrap_err();
        // Then the error names the path and the override variable, and settings are byte-identical.
        assert!(error.contains(&fixture.plugin()), "{error}");
        assert!(error.contains(PLUGIN_PATH_ENV), "{error}");
        assert_eq!(std::fs::read(fixture.settings_path()).unwrap(), before);
    }

    #[test]
    fn a_missing_plugin_directory_leaves_absent_settings_absent() {
        // Given neither a plugin nor settings.
        let fixture = Fixture::new();
        // When installing.
        assert!(run(Action::Install, &fixture.paths).is_err());
        // Then no settings file was created.
        assert!(!fixture.settings_path().exists());
    }

    #[test]
    fn a_plugin_directory_with_another_package_name_is_refused() {
        // Given a directory whose package.json names some other package.
        let fixture = Fixture::new();
        write_package(&fixture.paths.plugin_dir, "some-other-package");
        // When installing.
        let error = run(Action::Install, &fixture.paths).unwrap_err();
        // Then it fails naming the directory, and nothing is written.
        assert!(error.contains(&fixture.plugin()), "{error}");
        assert!(!fixture.settings_path().exists());
    }

    #[test]
    fn a_manifest_hash_mismatch_is_refused() {
        // Given a runtime manifest whose sha256 does not match cli.js.
        let fixture = Fixture::new().with_plugin();
        let runtime = fixture.paths.plugin_dir.join("runtime/ast-grep-mcp");
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::write(runtime.join("cli.js"), "console.log(1)\n").unwrap();
        std::fs::write(
            runtime.join("manifest.json"),
            json!({"sha256": "0".repeat(64)}).to_string(),
        )
        .unwrap();
        // When installing.
        let error = run(Action::Install, &fixture.paths).unwrap_err();
        // Then it fails naming the mismatch.
        assert!(error.contains("does not match"), "{error}");
        assert!(!fixture.settings_path().exists());
    }

    #[test]
    fn a_matching_manifest_is_accepted() {
        // Given a runtime manifest whose sha256 matches cli.js.
        let fixture = Fixture::new().with_plugin();
        let runtime = fixture.paths.plugin_dir.join("runtime/ast-grep-mcp");
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::write(runtime.join("cli.js"), "console.log(1)\n").unwrap();
        let digest = format!("{:x}", Sha256::digest(b"console.log(1)\n"));
        std::fs::write(
            runtime.join("manifest.json"),
            json!({"sha256": digest}).to_string(),
        )
        .unwrap();
        // When installing / Then it succeeds.
        assert!(run(Action::Install, &fixture.paths).is_ok());
    }

    #[test]
    fn settings_that_are_not_an_object_are_refused() {
        // Given settings.json holding an array.
        let fixture = Fixture::new().with_plugin();
        fixture.write_settings("[]");
        // When installing.
        let error = run(Action::Install, &fixture.paths).unwrap_err();
        // Then the error names the settings path.
        assert!(
            error.contains(&fixture.settings_path().to_string_lossy().into_owned()),
            "{error}"
        );
    }

    #[test]
    fn packages_that_are_not_strings_are_refused_by_both_actions() {
        // Given a packages list holding a number.
        let fixture = Fixture::new().with_plugin();
        fixture.write_settings(r#"{"packages":[1]}"#);
        // When installing or uninstalling / Then both fail.
        assert!(run(Action::Install, &fixture.paths).is_err());
        assert!(run(Action::Uninstall, &fixture.paths).is_err());
    }

    #[test]
    fn install_without_settings_backs_up_an_empty_object() {
        // Given no settings file.
        let fixture = Fixture::new().with_plugin();
        // When installing.
        let result = run(Action::Install, &fixture.paths).unwrap();
        // Then the backup holds `{}` and the new settings hold only the packages list.
        let backup = PathBuf::from(result["backup_path"].as_str().unwrap());
        assert_eq!(std::fs::read_to_string(backup).unwrap(), "{}\n");
        assert_eq!(fixture.settings(), json!({"packages": [fixture.plugin()]}));
    }

    #[test]
    fn uninstall_removes_only_the_plugin_and_reports_it_once() {
        // Given the plugin installed between two other entries.
        let fixture = Fixture::new().with_plugin();
        fixture
            .write_settings(&json!({"packages": ["alpha", fixture.plugin(), "omega"]}).to_string());
        // When uninstalling twice.
        let first = run(Action::Uninstall, &fixture.paths).unwrap();
        let second = run(Action::Uninstall, &fixture.paths).unwrap();
        // Then the entry is gone with the others in order, and only the first run removed something.
        assert_eq!(fixture.settings()["packages"], json!(["alpha", "omega"]));
        assert_eq!(first["removed"], json!(true));
        assert_eq!(first["action"], json!("uninstall"));
        assert_eq!(second["removed"], json!(false));
    }

    #[test]
    fn uninstall_needs_no_plugin_directory() {
        // Given settings naming a plugin directory that no longer exists.
        let fixture = Fixture::new();
        fixture.write_settings(&json!({"packages": [fixture.plugin()]}).to_string());
        // When uninstalling / Then it succeeds and removes the entry.
        let result = run(Action::Uninstall, &fixture.paths).unwrap();
        assert_eq!(result["removed"], json!(true));
    }

    #[test]
    fn uninstall_deletes_only_a_launcher_carrying_the_marker() {
        // Given an old launcher with the marker.
        let fixture = Fixture::new();
        let launcher = fixture.paths.home.join(".local/bin/omo");
        std::fs::create_dir_all(launcher.parent().unwrap()).unwrap();
        std::fs::write(&launcher, format!("#!/bin/sh\n# {LAUNCHER_MARKER}\n")).unwrap();
        // When uninstalling / Then it is deleted.
        run(Action::Uninstall, &fixture.paths).unwrap();
        assert!(!launcher.exists());
        // Given a user's own file at that path.
        std::fs::write(&launcher, "#!/bin/sh\nexec real-omo \"$@\"\n").unwrap();
        // When uninstalling / Then it is kept.
        run(Action::Uninstall, &fixture.paths).unwrap();
        assert!(launcher.exists());
    }

    #[test]
    fn install_reports_no_launcher_and_creates_none() {
        // Given a valid plugin.
        let fixture = Fixture::new().with_plugin();
        // When installing.
        let result = run(Action::Install, &fixture.paths).unwrap();
        // Then no launcher is reported or written.
        assert_eq!(result["launcher_path"], Value::Null);
        assert!(!fixture.paths.home.join(".local/bin").exists());
    }

    #[test]
    fn a_successful_install_leaves_no_temporary_file_behind() {
        // Given a successful install.
        let fixture = Fixture::new().with_plugin();
        run(Action::Install, &fixture.paths).unwrap();
        // When listing the agent directory.
        let names: Vec<String> = std::fs::read_dir(&fixture.paths.agent_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        // Then it holds only settings.json and its backup.
        assert_eq!(names.len(), 2, "{names:?}");
        assert!(names.iter().any(|name| name == "settings.json"));
        assert!(names.iter().any(|name| name.ends_with(".backup")));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_settings_file_is_written_through_and_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        // Given settings.json linked to a 0644 file in a dotfiles directory.
        let fixture = Fixture::new().with_plugin();
        let dotfiles = fixture.paths.home.join("dotfiles");
        std::fs::create_dir_all(&dotfiles).unwrap();
        let linked = dotfiles.join("settings.json");
        std::fs::write(&linked, r#"{"theme":"dark"}"#).unwrap();
        std::fs::set_permissions(&linked, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::create_dir_all(&fixture.paths.agent_dir).unwrap();
        std::os::unix::fs::symlink(&linked, fixture.settings_path()).unwrap();
        // When installing.
        run(Action::Install, &fixture.paths).unwrap();
        // Then the link stays, its target holds the new settings and keeps its mode.
        let link = std::fs::symlink_metadata(fixture.settings_path()).unwrap();
        assert!(link.file_type().is_symlink());
        let written: Value = serde_json::from_slice(&std::fs::read(&linked).unwrap()).unwrap();
        assert_eq!(written["theme"], json!("dark"));
        assert_eq!(written["packages"], json!([fixture.plugin()]));
        let mode = std::fs::metadata(&linked).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o644);
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_settings_symlink_is_refused_and_left_alone() {
        // Given settings.json linked to a file that does not exist.
        let fixture = Fixture::new().with_plugin();
        let missing = fixture.paths.home.join("dotfiles/settings.json");
        std::fs::create_dir_all(&fixture.paths.agent_dir).unwrap();
        std::os::unix::fs::symlink(&missing, fixture.settings_path()).unwrap();
        // When installing.
        let error = run(Action::Install, &fixture.paths).unwrap_err();
        // Then it fails naming the link, the link is untouched and nothing else is written.
        assert!(error.contains("symlink"), "{error}");
        assert_eq!(
            std::fs::read_link(fixture.settings_path()).unwrap(),
            missing
        );
        assert!(!missing.exists());
        assert_eq!(
            std::fs::read_dir(&fixture.paths.agent_dir).unwrap().count(),
            1
        );
    }
}
