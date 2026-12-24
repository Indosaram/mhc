use crate::environment::lookup;
use maho_support::{ProgramSearch, find_program};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    path::{Path, PathBuf},
    sync::LazyLock,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorAgentNotInstalledError;
impl std::fmt::Display for CursorAgentNotInstalledError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(install_guidance(cfg!(windows)))
    }
}
impl std::error::Error for CursorAgentNotInstalledError {}
fn install_guidance(windows: bool) -> &'static str {
    if windows {
        "Cursor CLI is not installed. Install it with `irm 'https://cursor.com/install?win32=true' | iex` in PowerShell, then restart mhc."
    } else {
        "Cursor CLI is not installed. Install it with `curl https://cursor.com/install -fsS | bash`, then ensure ~/.local/bin is on your PATH."
    }
}

/// The cursor-agent to start, to be passed to [`cursor_agent_command`].
///
/// Windows installs resolve to the `index.js` of a version folder rather than to the
/// `cursor-agent.cmd` launcher, so that no cmd.exe or PowerShell stands between mhc and node.
pub fn resolve_default(
    environment: &BTreeMap<String, String>,
    settings_path: Option<&str>,
    home: &Path,
) -> Result<String, CursorAgentNotInstalledError> {
    resolve_cursor_agent_executable(environment, settings_path, home, cfg!(windows))
        .map(|path| path.to_string_lossy().into_owned())
        .ok_or(CursorAgentNotInstalledError)
}
fn resolve_cursor_agent_executable(
    environment: &BTreeMap<String, String>,
    settings_path: Option<&str>,
    home: &Path,
    windows: bool,
) -> Option<PathBuf> {
    let env = |name: &str| lookup(environment, name, windows).map(OsString::from);
    let cwd = std::env::current_dir().unwrap_or_default();
    let search = ProgramSearch {
        env: &env,
        cwd: &cwd,
        windows,
    };
    let configured = [
        lookup(environment, "SENPI_CURSOR_CLI_OAUTH_EXECUTABLE", windows),
        lookup(environment, "CURSOR_AGENT_EXECUTABLE", windows),
        settings_path,
    ]
    .into_iter()
    .flatten()
    .find_map(|path| find_program(path, &search));
    if !windows {
        return configured
            .or_else(|| find_program("cursor-agent", &search))
            .or_else(|| {
                newest_unix_version(&home.join(".local/share/cursor-agent/versions"), &search)
            });
    }
    configured
        .map(skip_windows_launcher)
        .or_else(|| {
            let local_app_data = lookup(environment, "LOCALAPPDATA", windows)
                .filter(|path| !path.is_empty())
                .map_or_else(|| home.join("AppData").join("Local"), PathBuf::from);
            newest_windows_version(&local_app_data.join("cursor-agent").join("versions"))
        })
        .or_else(|| find_program("cursor-agent", &search).map(skip_windows_launcher))
}
fn newest_unix_version(versions: &Path, search: &ProgramSearch<'_>) -> Option<PathBuf> {
    let mut directories: Vec<_> = std::fs::read_dir(versions)
        .ok()?
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .collect();
    directories.sort();
    directories
        .iter()
        .rev()
        .find_map(|directory| find_program(directory.join("cursor-agent").to_str()?, search))
}
/// The installer's `cursor-agent.cmd` starts the `node.exe` beside it, or else the newest version
/// folder; go there directly. Any other program, and a launcher without either, is kept.
fn skip_windows_launcher(program: PathBuf) -> PathBuf {
    if !program
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("cmd"))
    {
        return program;
    }
    program
        .parent()
        .and_then(|directory| {
            windows_entry_point(directory)
                .or_else(|| newest_windows_version(&directory.join("versions")))
        })
        .unwrap_or(program)
}
fn windows_entry_point(directory: &Path) -> Option<PathBuf> {
    let entry_point = directory.join("index.js");
    (entry_point.is_file() && directory.join("node.exe").is_file()).then_some(entry_point)
}
fn newest_windows_version(versions: &Path) -> Option<PathBuf> {
    std::fs::read_dir(versions)
        .ok()?
        .filter_map(|entry| {
            let name = entry.ok()?.file_name().into_string().ok()?;
            let entry_point = windows_entry_point(&versions.join(&name))?;
            Some((windows_version_date(&name)?, name, entry_point))
        })
        .max()
        .map(|(_, _, entry_point)| entry_point)
}
/// The date of a version folder, by the pattern of Cursor's own launcher. It leaves out the
/// `<version>.new` and `<version>.previous` folders of an update.
fn windows_version_date(name: &str) -> Option<[u32; 3]> {
    static VERSION: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"^([0-9]{4})\.([0-9]{1,2})\.([0-9]{1,2})(?:-[0-9]{2}-[0-9]{2}-[0-9]{2})?-[a-f0-9]+$",
        )
        .expect("version folder pattern")
    });
    let parts = VERSION.captures(name)?;
    Some([
        parts[1].parse().ok()?,
        parts[2].parse().ok()?,
        parts[3].parse().ok()?,
    ])
}
/// A command for a resolved cursor-agent with the filtered environment and no console window.
pub(crate) fn cursor_agent_command(
    executable: &Path,
    home: &str,
    environment: &BTreeMap<String, String>,
) -> tokio::process::Command {
    let (program, entry_point) = invocation(executable, cfg!(windows));
    let mut command = tokio::process::Command::new(program);
    command
        .args(entry_point)
        .env_clear()
        .envs(crate::environment::non_utf8_environment())
        .envs(crate::environment::cursor_agent_environment(
            home,
            environment,
        ))
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    command
}
/// The program to start and its leading argument: a Windows `index.js` runs in the node beside it.
fn invocation(executable: &Path, windows: bool) -> (PathBuf, Option<&Path>) {
    let is_entry_point = executable
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("index.js"));
    if windows && is_entry_point {
        (executable.with_file_name("node.exe"), Some(executable))
    } else {
        (executable.into(), None)
    }
}
pub async fn probe_cursor_agent_version(
    executable: &Path,
    home: &str,
    environment: &BTreeMap<String, String>,
) -> anyhow::Result<String> {
    let mut command = cursor_agent_command(executable, home, environment);
    command.arg("--version");
    let output =
        tokio::time::timeout(std::time::Duration::from_secs(10), command.output()).await??;
    if !output.status.success() {
        anyhow::bail!("cursor-agent --version failed: {}", output.status);
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().into())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn environment(entries: &[(&str, &Path)]) -> BTreeMap<String, String> {
        entries
            .iter()
            .map(|(name, path)| ((*name).to_owned(), text(path).to_owned()))
            .collect()
    }
    fn text(path: &Path) -> &str {
        path.to_str().expect("UTF-8 path")
    }
    fn install(path: PathBuf) -> PathBuf {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
        std::fs::write(&path, "").expect("file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
                .expect("permissions");
        }
        path
    }
    fn install_windows_version(versions: &Path, name: &str) -> PathBuf {
        install(versions.join(name).join("node.exe"));
        install(versions.join(name).join("index.js"))
    }
    #[cfg(unix)]
    #[test]
    fn provider_override_first() {
        let root = tempfile::tempdir().expect("root");
        let specific = install(root.path().join("specific"));
        let fallback = install(root.path().join("fallback"));
        let settings = install(root.path().join("settings"));
        let environment = environment(&[
            ("SENPI_CURSOR_CLI_OAUTH_EXECUTABLE", &specific),
            ("CURSOR_AGENT_EXECUTABLE", &fallback),
        ]);
        assert_eq!(
            resolve_cursor_agent_executable(
                &environment,
                Some(text(&settings)),
                root.path(),
                false
            ),
            Some(specific)
        );
    }
    #[cfg(unix)]
    #[test]
    fn cursor_override_second() {
        let root = tempfile::tempdir().expect("root");
        let fallback = install(root.path().join("fallback"));
        let settings = install(root.path().join("settings"));
        let environment = environment(&[("CURSOR_AGENT_EXECUTABLE", &fallback)]);
        assert_eq!(
            resolve_cursor_agent_executable(
                &environment,
                Some(text(&settings)),
                root.path(),
                false
            ),
            Some(fallback)
        );
    }
    #[cfg(unix)]
    #[test]
    fn settings_after_invalid_environment() {
        let root = tempfile::tempdir().expect("root");
        let settings = install(root.path().join("settings"));
        let environment = environment(&[(
            "SENPI_CURSOR_CLI_OAUTH_EXECUTABLE",
            &root.path().join("missing"),
        )]);
        assert_eq!(
            resolve_cursor_agent_executable(
                &environment,
                Some(text(&settings)),
                root.path(),
                false
            ),
            Some(settings)
        );
    }
    #[cfg(unix)]
    #[test]
    fn path_skips_empty_entries() {
        let root = tempfile::tempdir().expect("root");
        let second = install(root.path().join("second/cursor-agent"));
        let path = format!(":{0}/first::{0}/second:", text(root.path()));
        assert_eq!(
            resolve_cursor_agent_executable(
                &environment(&[("PATH", Path::new(&path))]),
                None,
                root.path(),
                false
            ),
            Some(second)
        );
    }
    #[cfg(unix)]
    #[test]
    fn path_search_uses_first_available_nonempty_entry() {
        let root = tempfile::tempdir().expect("root");
        let first = install(root.path().join("first/cursor-agent"));
        install(root.path().join("second/cursor-agent"));
        let path = format!("{0}/first:{0}/second", text(root.path()));
        assert_eq!(
            resolve_cursor_agent_executable(
                &environment(&[("PATH", Path::new(&path))]),
                None,
                root.path(),
                false
            ),
            Some(first)
        );
    }
    #[cfg(unix)]
    #[test]
    fn newest_installed_version() {
        let home = tempfile::tempdir().expect("home");
        let versions = home.path().join(".local/share/cursor-agent/versions");
        install(versions.join("2026.08.10-old/cursor-agent"));
        let newest = install(versions.join("2026.08.11-new/cursor-agent"));
        install(versions.join("README"));
        assert_eq!(
            resolve_cursor_agent_executable(&BTreeMap::new(), None, home.path(), false),
            Some(newest)
        );
    }
    #[test]
    fn missing_binary_typed() {
        let home = tempfile::tempdir().expect("home");
        let missing = home.path().join("missing");
        assert_eq!(
            resolve_default(&BTreeMap::new(), Some(text(&missing)), home.path()),
            Err(CursorAgentNotInstalledError)
        );
        assert_eq!(
            resolve_cursor_agent_executable(
                &BTreeMap::new(),
                Some(text(&missing)),
                home.path(),
                true
            ),
            None
        );
    }
    #[test]
    fn install_guidance_names_the_remedies() {
        let unix = install_guidance(false);
        assert!(unix.contains("https://cursor.com/install -fsS | bash"));
        assert!(unix.contains("~/.local/bin"));
        let windows = install_guidance(true);
        assert!(windows.contains("irm 'https://cursor.com/install?win32=true' | iex"));
        assert!(!windows.contains("bash"));
    }
    #[test]
    fn windows_install_resolves_to_the_newest_version_folder() {
        let root = tempfile::tempdir().expect("root");
        let versions = root.path().join("cursor-agent").join("versions");
        install_windows_version(&versions, "2026.9.30-aaaaaaa");
        let newest = install_windows_version(&versions, "2026.10.19-6bbf2c4");
        install_windows_version(&versions, "2026.10.18-10-20-30-ccccccc");
        install_windows_version(&versions, "2026.12.15-99da7c2.new");
        install_windows_version(&versions, "2026.12.14-99da7c2.previous");
        install(versions.join("2026.12.16-ddddddd").join("node.exe"));
        // An older agent on PATH does not win over the installed versions.
        let bin = root.path().join("bin");
        install(bin.join("cursor-agent.exe"));
        let environment = environment(&[("LocalAppData", root.path()), ("Path", &bin)]);
        assert_eq!(
            resolve_cursor_agent_executable(&environment, None, &root.path().join("home"), true),
            Some(newest.clone())
        );
        assert_eq!(
            invocation(&newest, true),
            (newest.with_file_name("node.exe"), Some(newest.as_path()))
        );
    }
    #[test]
    fn windows_default_install_is_found_without_local_app_data() {
        let home = tempfile::tempdir().expect("home");
        let versions = home
            .path()
            .join("AppData")
            .join("Local")
            .join("cursor-agent")
            .join("versions");
        let installed = install_windows_version(&versions, "2026.10.19-6bbf2c4");
        assert_eq!(
            resolve_cursor_agent_executable(&BTreeMap::new(), None, home.path(), true),
            Some(installed)
        );
    }
    #[test]
    fn windows_launcher_on_path_leads_to_the_versions_beside_it() {
        let root = tempfile::tempdir().expect("root");
        let bin = root.path().join("tools");
        let launcher = install(bin.join("cursor-agent.cmd"));
        install(bin.join("cursor-agent.ps1"));
        let path = format!("{};{}", text(&root.path().join("empty")), text(&bin));
        let environment = environment(&[("Path", Path::new(&path))]);
        let home = root.path().join("home");
        assert_eq!(
            resolve_cursor_agent_executable(&environment, None, &home, true),
            Some(launcher.clone()),
            "a launcher without versions is the last fallback"
        );
        assert_eq!(invocation(&launcher, true), (launcher.clone(), None));
        let installed = install_windows_version(&bin.join("versions"), "2026.10.19-6bbf2c4");
        assert_eq!(
            resolve_cursor_agent_executable(&environment, None, &home, true),
            Some(installed.clone())
        );
        assert_eq!(
            resolve_cursor_agent_executable(&BTreeMap::new(), Some(text(&launcher)), &home, true),
            Some(installed),
            "a configured launcher is skipped the same way"
        );
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn version_probe_runs_version_with_explicit_environment_rooted_in_home() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().expect("directory");
        let executable = directory.path().join("cursor-agent");
        let home = directory.path().join("home");
        std::fs::create_dir(&home).expect("home");
        let script = format!(
            "#!/bin/sh\n[ \"$1\" = --version ] || exit 2\n[ \"$HOME\" = '{}' ] || exit 3\n[ \"$AGENT_CLI_CREDENTIAL_STORE\" = file ] || exit 4\n[ -z \"$SSH_CONNECTION\" ] || exit 5\nprintf '2026.08.11-e8db854\\n'\n",
            home.display()
        );
        std::fs::write(&executable, script).expect("script");
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
            .expect("permissions");
        let environment = BTreeMap::from([
            (
                "SSH_CONNECTION".to_owned(),
                "10.0.0.1 50000 10.0.0.2 22".to_owned(),
            ),
            ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
        ]);
        let version = probe_cursor_agent_version(
            &executable,
            home.to_str().expect("utf8 home"),
            &environment,
        )
        .await
        .expect("version");
        assert_eq!(version, "2026.08.11-e8db854");
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn a_value_that_is_not_utf8_reaches_cursor_agent_only_by_an_allowed_name() {
        use maho_support::test_env::{has_not_utf8_variables, report_command};
        if !has_not_utf8_variables(concat!(
            module_path!(),
            "::a_value_that_is_not_utf8_reaches_cursor_agent_only_by_an_allowed_name"
        )) {
            return;
        }
        let output = cursor_agent_command(Path::new("/bin/sh"), "/", &BTreeMap::new())
            .arg("-c")
            .arg(report_command("FORCE_COLOR", "DATA"))
            .output()
            .await
            .expect("run");
        assert_eq!(output.stdout, b"data|none");
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn version_probe_rejects_a_failing_executable() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().expect("directory");
        let executable = directory.path().join("cursor-agent");
        std::fs::write(&executable, "#!/bin/sh\nexit 9\n").expect("script");
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
            .expect("permissions");
        assert!(
            probe_cursor_agent_version(
                &executable,
                directory.path().to_str().expect("home"),
                &BTreeMap::new()
            )
            .await
            .is_err()
        );
    }
}
