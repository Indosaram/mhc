//! Server table: project and user `lsp-client.json` overrides merged over the builtin servers.
use crate::servers::{BUILTIN_SERVERS, INSTALL_HINTS, builtin_initialization};
use maho_support::{ProgramSearch, find_program};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A server ready to spawn.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedServer {
    pub id: String,
    pub command: Vec<String>,
    pub extensions: Vec<String>,
    pub priority: i64,
    pub env: BTreeMap<String, String>,
    pub initialization: Option<Value>,
    pub request_timeout: Option<Duration>,
    pub init_timeout: Option<Duration>,
    /// The trusted project directory (the session's working directory), when the person trusts
    /// it. Only then may a workspace's `node_modules/.bin` supply the server program, and only
    /// the project directory's own: a workspace root nested below it never does.
    pub trusted_project: Option<PathBuf>,
}

impl ResolvedServer {
    pub fn new(id: &str, command: &[&str], extensions: &[&str]) -> Self {
        Self {
            id: id.to_owned(),
            command: command.iter().map(|part| (*part).to_owned()).collect(),
            extensions: extensions.iter().map(|part| (*part).to_owned()).collect(),
            priority: 0,
            env: BTreeMap::new(),
            initialization: None,
            request_timeout: None,
            init_timeout: None,
            trusted_project: None,
        }
    }

    /// `<root>/node_modules/.bin`, when the project is trusted and `root` is the project directory.
    pub fn project_bin_dirs(&self, root: &Path) -> Vec<PathBuf> {
        trusted_project_bins(self.trusted_project.as_deref(), root)
    }

    /// Environment the server is spawned with on top of ours: its own overlay, and `PATH` extended
    /// with `<root>/node_modules/.bin` when `root` is the trusted project directory.
    pub fn spawn_env(&self, root: &Path) -> Vec<(String, String)> {
        self.spawn_env_on(root, cfg!(windows))
    }

    fn spawn_env_on(&self, root: &Path, windows: bool) -> Vec<(String, String)> {
        let is_path = |key: &str| same_env_name(key, "PATH", windows);
        let base = self
            .env
            .iter()
            .find(|(key, _)| is_path(key))
            .map(|(_, value)| value.clone())
            .or_else(|| std::env::var("PATH").ok())
            .unwrap_or_default();
        let mut parts: Vec<PathBuf> = std::env::split_paths(&base).collect();
        parts.extend(self.project_bin_dirs(root));
        let path = std::env::join_paths(parts.iter().filter(|part| !part.as_os_str().is_empty()))
            .map(|joined| joined.to_string_lossy().into_owned())
            .unwrap_or(base);
        let mut env: Vec<(String, String)> = self
            .env
            .iter()
            .filter(|(key, _)| !is_path(key))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        env.push(("PATH".to_owned(), path));
        env
    }

    /// Runs `find` with the server program and the lookup rules of a spawn in `root`: the
    /// environment of [`Self::spawn_env`] over ours. `None` without a program.
    pub(crate) fn search_program<T>(
        &self,
        root: &Path,
        windows: bool,
        find: impl FnOnce(&str, &ProgramSearch<'_>) -> T,
    ) -> Option<T> {
        let program = self.command.first().filter(|program| !program.is_empty())?;
        let overlay = self.spawn_env_on(root, windows);
        let env = |name: &str| {
            overlay
                .iter()
                .find(|(key, _)| same_env_name(key, name, windows))
                .map(|(_, value)| OsString::from(value))
                .or_else(|| std::env::var_os(name))
        };
        let search = ProgramSearch {
            env: &env,
            cwd: root,
            windows,
        };
        Some(find(program, &search))
    }
}

fn same_env_name(a: &str, b: &str, windows: bool) -> bool {
    a == b || (windows && a.eq_ignore_ascii_case(b))
}

/// Where a merged server came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ServerSource {
    Project,
    User,
    Builtin,
}

impl ServerSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::User => "user",
            Self::Builtin => "builtin",
        }
    }
}

/// Config files, highest precedence first within each scope. Each file holds
/// `{"lsp": {"<id>": {"command": [...], "extensions": [...], "priority", "env", "initialization",
/// "requestTimeoutMs", "initTimeoutMs", "disabled"}}}`.
///
/// `trusted_project` is the project directory when the person trusts it, else `None` (the
/// default): an untrusted project's files can only disable servers, and its `node_modules/.bin`
/// is never searched for a server program.
#[derive(Clone, Debug, Default)]
pub struct ConfigPaths {
    pub project: Vec<PathBuf>,
    pub user: Vec<PathBuf>,
    pub trusted_project: Option<PathBuf>,
}

impl ConfigPaths {
    /// The same files, with `cwd` recorded as trusted when `trusted` holds (and no trusted
    /// project otherwise).
    pub fn with_project_trust(mut self, cwd: &Path, trusted: bool) -> Self {
        self.trusted_project = trusted.then(|| cwd.to_path_buf());
        self
    }

    /// `<cwd>/.omo/lsp-client.json`, `<cwd>/.pi/lsp-client.json`; `<agent_dir>/lsp-client.json`,
    /// `~/.omo/lsp-client.json`, `~/.pi/lsp-client.json`.
    pub fn standard(cwd: &Path, agent_dir: Option<&Path>, home: Option<&Path>) -> Self {
        let mut user = Vec::new();
        if let Some(agent_dir) = agent_dir {
            user.push(agent_dir.join("lsp-client.json"));
        }
        if let Some(home) = home {
            user.push(home.join(".omo").join("lsp-client.json"));
            user.push(home.join(".pi").join("lsp-client.json"));
        }
        Self {
            project: vec![
                cwd.join(".omo").join("lsp-client.json"),
                cwd.join(".pi").join("lsp-client.json"),
            ],
            user,
            trusted_project: None,
        }
    }
}

/// A merged server and its origin.
#[derive(Clone, Debug, PartialEq)]
pub struct MergedServer {
    pub server: ResolvedServer,
    pub source: ServerSource,
}

fn load_entries(paths: &[PathBuf]) -> Vec<Map<String, Value>> {
    paths
        .iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .filter_map(|text| serde_json::from_str::<Value>(&text).ok())
        .filter_map(|value| value.get("lsp").and_then(Value::as_object).cloned())
        .collect()
}

fn strings(value: Option<&Value>) -> Option<Vec<String>> {
    value?
        .as_array()?
        .iter()
        .map(|item| item.as_str().map(str::to_owned))
        .collect()
}

fn positive_ms(value: Option<&Value>) -> Option<Duration> {
    let ms = value?.as_f64()?;
    (ms.is_finite() && ms > 0.0).then(|| Duration::from_millis(ms as u64))
}

/// Builtin default options overlaid with a configured entry's `initialization`: top-level keys
/// of the entry win; a non-object on either side replaces the defaults as a whole.
fn merge_initialization(defaults: Option<Value>, configured: Option<Value>) -> Option<Value> {
    match (defaults, configured) {
        (Some(Value::Object(mut defaults)), Some(Value::Object(configured))) => {
            defaults.extend(configured);
            Some(Value::Object(defaults))
        }
        (defaults, None) => defaults,
        (_, configured) => configured,
    }
}

/// Merged servers: project entries, then user entries, then builtins; within a source by
/// descending priority. A `disabled` entry hides the id everywhere below it. An entry for a builtin
/// id may leave out `command` and/or `extensions` (taken from the builtin); without its own
/// `command` it also keeps the builtin initialization options, overlaid with its own.
///
/// A project file is part of the checkout, so it may come from a hostile repository. Its
/// `command` and `env` are always ignored: only the user config names a server binary or its
/// environment. Unless the project is trusted, every other key is ignored too (remapping a
/// builtin server's extensions or initialization options can steer which program runs), so an
/// untrusted project can only disable servers. [`ignored_project_settings`] reports what was
/// dropped.
pub fn merged_servers(paths: &ConfigPaths) -> Vec<MergedServer> {
    let project_trusted = paths.trusted_project.is_some();
    let mut servers = Vec::new();
    let mut disabled = HashSet::new();
    let mut seen = HashSet::new();
    for (source, files) in [
        (ServerSource::Project, &paths.project),
        (ServerSource::User, &paths.user),
    ] {
        let user = source == ServerSource::User;
        for entries in load_entries(files) {
            for (id, entry) in entries {
                if entry.get("disabled").and_then(Value::as_bool) == Some(true) {
                    disabled.insert(id);
                    continue;
                }
                if seen.contains(&id) || !(user || project_trusted) {
                    continue;
                }
                let own_command = strings(entry.get("command")).filter(|_| user);
                let builtin = BUILTIN_SERVERS
                    .iter()
                    .find(|(builtin_id, _, _)| *builtin_id == id);
                let command = own_command.clone().or_else(|| {
                    builtin.map(|(_, command, _)| {
                        command.iter().map(|part| (*part).to_owned()).collect()
                    })
                });
                let extensions = strings(entry.get("extensions")).or_else(|| {
                    builtin.map(|(_, _, extensions)| {
                        extensions.iter().map(|part| (*part).to_owned()).collect()
                    })
                });
                let (Some(command), Some(extensions)) = (command, extensions) else {
                    continue;
                };
                let initialization = if own_command.is_some() {
                    entry.get("initialization").cloned()
                } else {
                    merge_initialization(
                        builtin_initialization(&id),
                        entry.get("initialization").cloned(),
                    )
                };
                let env = entry
                    .get("env")
                    .filter(|_| user)
                    .and_then(Value::as_object)
                    .map(|env| {
                        env.iter()
                            .filter_map(|(key, value)| {
                                Some((key.clone(), value.as_str()?.to_owned()))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                servers.push(MergedServer {
                    server: ResolvedServer {
                        id: id.clone(),
                        command,
                        extensions,
                        priority: entry.get("priority").and_then(Value::as_i64).unwrap_or(0),
                        env,
                        initialization,
                        request_timeout: positive_ms(entry.get("requestTimeoutMs")),
                        init_timeout: positive_ms(entry.get("initTimeoutMs")),
                        trusted_project: paths.trusted_project.clone(),
                    },
                    source,
                });
                seen.insert(id);
            }
        }
    }
    for (id, command, extensions) in BUILTIN_SERVERS {
        if disabled.contains(*id) || seen.contains(*id) {
            continue;
        }
        let mut server = ResolvedServer::new(id, command, extensions);
        server.priority = -100;
        server.initialization = builtin_initialization(id);
        server.trusted_project = paths.trusted_project.clone();
        servers.push(MergedServer {
            server,
            source: ServerSource::Builtin,
        });
    }
    servers.sort_by(|a, b| {
        a.source
            .cmp(&b.source)
            .then(b.server.priority.cmp(&a.server.priority))
    });
    servers
}

/// Project config files with server entries [`merged_servers`] does not honour in full, with the
/// ids concerned: for a trusted project the entries that set `command` or `env`; for an untrusted
/// one every entry that does more than disable a server.
pub fn ignored_project_settings(paths: &ConfigPaths) -> Vec<(PathBuf, Vec<String>)> {
    let project_trusted = paths.trusted_project.is_some();
    paths
        .project
        .iter()
        .filter_map(|path| {
            let entries = load_entries(std::slice::from_ref(path)).pop()?;
            let ids: Vec<String> = entries
                .into_iter()
                .filter(|(_, entry)| {
                    if project_trusted {
                        entry.get("command").is_some() || entry.get("env").is_some()
                    } else {
                        entry.get("disabled").and_then(Value::as_bool) != Some(true)
                    }
                })
                .map(|(id, _)| id)
                .collect();
            (!ids.is_empty()).then(|| (path.clone(), ids))
        })
        .collect()
}

/// Ids disabled by any config file.
pub fn disabled_server_ids(paths: &ConfigPaths) -> Vec<String> {
    let mut ids: Vec<String> = load_entries(&paths.project)
        .into_iter()
        .chain(load_entries(&paths.user))
        .flat_map(|entries| {
            entries
                .into_iter()
                .filter(|(_, entry)| entry.get("disabled").and_then(Value::as_bool) == Some(true))
                .map(|(id, _)| id)
        })
        .collect();
    ids.sort();
    ids.dedup();
    ids
}

pub fn install_hint(id: &str) -> Option<&'static str> {
    INSTALL_HINTS
        .iter()
        .find(|(key, _)| *key == id)
        .map(|(_, hint)| *hint)
}

/// Outcome of looking up a server for a file extension.
#[derive(Clone, Debug, PartialEq)]
pub enum ServerLookup {
    Found(ResolvedServer),
    NotConfigured {
        extension: String,
        available: Vec<String>,
    },
    NotInstalled {
        server: ResolvedServer,
        install_hint: String,
    },
}

/// First installed server for `extension`, else the first configured one (not installed), else
/// "not configured".
pub fn find_server_for_extension(paths: &ConfigPaths, extension: &str, cwd: &Path) -> ServerLookup {
    let servers = merged_servers(paths);
    if let Some(found) = servers.iter().find(|merged| {
        merged.server.extensions.iter().any(|ext| ext == extension)
            && is_server_installed(&merged.server, cwd)
    }) {
        return ServerLookup::Found(found.server.clone());
    }
    if let Some(configured) = servers
        .iter()
        .find(|merged| merged.server.extensions.iter().any(|ext| ext == extension))
    {
        let first = configured
            .server
            .command
            .first()
            .cloned()
            .unwrap_or_default();
        // Not installed for an untrusted project, but it would be once this one is trusted.
        let held_back = paths.trusted_project.is_none()
            && is_server_installed(
                &ResolvedServer {
                    trusted_project: Some(cwd.to_path_buf()),
                    ..configured.server.clone()
                },
                cwd,
            );
        let install_hint = if held_back {
            format!(
                "'{first}' is in this project's node_modules/.bin, which is used only once the project is trusted (trust it when asked, or start with --approve)"
            )
        } else {
            install_hint(&configured.server.id)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("Install '{first}' and ensure it's in your PATH"))
        };
        return ServerLookup::NotInstalled {
            server: configured.server.clone(),
            install_hint,
        };
    }
    let mut available = Vec::new();
    for merged in &servers {
        if !available.contains(&merged.server.id) {
            available.push(merged.server.id.clone());
        }
    }
    ServerLookup::NotConfigured {
        extension: extension.to_owned(),
        available,
    }
}

/// Lookup failure text.
pub fn format_lookup_error(lookup: &ServerLookup) -> String {
    match lookup {
        ServerLookup::Found(_) => String::new(),
        ServerLookup::NotInstalled {
            server,
            install_hint,
        } => [
            format!(
                "LSP server '{}' is configured but NOT INSTALLED.",
                server.id
            ),
            String::new(),
            format!(
                "Command not found: {}",
                server
                    .command
                    .first()
                    .map(String::as_str)
                    .unwrap_or_default()
            ),
            String::new(),
            "To install:".to_owned(),
            format!("  {install_hint}"),
            String::new(),
            format!("Supported extensions: {}", server.extensions.join(", ")),
            String::new(),
            "After installation, the server will be available automatically.".to_owned(),
        ]
        .join("\n"),
        ServerLookup::NotConfigured {
            extension,
            available,
        } => {
            let more = if available.len() > 10 { "..." } else { "" };
            let shown: Vec<&str> = available.iter().take(10).map(String::as_str).collect();
            [
                format!("No LSP server configured for extension: {extension}"),
                String::new(),
                format!("Available servers: {}{more}", shown.join(", ")),
                String::new(),
                "Configure a custom server in your user config '~/.omo/agent/lsp-client.json'"
                    .to_owned(),
                "(a project's .omo/lsp-client.json never sets a server command, and is ignored"
                    .to_owned(),
                "apart from `disabled` until the project is trusted):".to_owned(),
                "  {".to_owned(),
                "    \"lsp\": {".to_owned(),
                "      \"my-server\": {".to_owned(),
                "        \"command\": [\"my-lsp\", \"--stdio\"],".to_owned(),
                format!("        \"extensions\": [\"{extension}\"]"),
                "      }".to_owned(),
                "    }".to_owned(),
                "  }".to_owned(),
            ]
            .join("\n")
        }
    }
}

/// `<root>/node_modules/.bin`, searched after `PATH`.
pub fn additional_path_bases(root: &Path) -> Vec<PathBuf> {
    vec![root.join("node_modules").join(".bin")]
}

/// `additional_path_bases(root)` when the person trusts the project and `root` is the project
/// directory itself: the `node_modules/.bin` the project-trust check looks at, so the only one that
/// may supply a program. A workspace root nested below the project (found through its own
/// `package.json`, `.git` or similar) is never searched: nothing asked the person about its `.bin`.
fn trusted_project_bins(trusted_project: Option<&Path>, root: &Path) -> Vec<PathBuf> {
    match trusted_project {
        Some(project) if project == root => additional_path_bases(root),
        _ => Vec::new(),
    }
}

/// Whether a spawn of `server` in `cwd` would find its program: as a path, on the `PATH` the
/// server gets, or in `<cwd>/node_modules/.bin` when `cwd` is the trusted project directory.
pub fn is_server_installed(server: &ResolvedServer, cwd: &Path) -> bool {
    server
        .search_program(cwd, cfg!(windows), find_program)
        .flatten()
        .is_some()
        || server
            .command
            .first()
            .is_some_and(|program| program == "node")
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::path::{Path, PathBuf};

    /// Writes a program into `bin_dir` that can be started by its bare `name`: a `sh` script on
    /// Unix, a `.cmd` file on Windows.
    pub(crate) fn plant_program(bin_dir: &Path, name: &str, sh: &str, cmd: &str) -> PathBuf {
        std::fs::create_dir_all(bin_dir).expect("mkdir");
        if cfg!(windows) {
            let path = bin_dir.join(format!("{name}.cmd"));
            std::fs::write(&path, format!("@echo off\r\n{cmd}\r\n")).expect("write");
            return path;
        }
        let path = bin_dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{sh}\n")).expect("write");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        path
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::plant_program;
    use super::*;

    fn installed(program: &str, cwd: &Path, trusted_project: Option<&Path>) -> bool {
        let mut server = ResolvedServer::new("local", &[program], &[".x"]);
        server.trusted_project = trusted_project.map(Path::to_path_buf);
        is_server_installed(&server, cwd)
    }

    fn found_on_windows(server: &ResolvedServer, root: &Path) -> Option<PathBuf> {
        server.search_program(root, true, find_program).flatten()
    }

    // H-07: npm writes `x` (a sh script), `x.cmd` and `x.ps1`; only the `.cmd` can be started.
    #[test]
    fn given_npm_shims_when_looking_up_on_windows_then_only_the_cmd_counts() {
        let bin = tempfile::tempdir().expect("bin");
        let root = tempfile::tempdir().expect("root");
        let mut server = ResolvedServer::new("x", &["x"], &[".x"]);
        // The overlay's own spelling of PATH is the one the server gets.
        server
            .env
            .insert("Path".to_owned(), bin.path().display().to_string());

        std::fs::write(bin.path().join("x.ps1"), "").expect("ps1");
        assert_eq!(found_on_windows(&server, root.path()), None);
        std::fs::write(bin.path().join("x"), "").expect("sh");
        assert_eq!(found_on_windows(&server, root.path()), None);
        let shim = bin.path().join("x.cmd");
        std::fs::write(&shim, "").expect("cmd");
        assert_eq!(found_on_windows(&server, root.path()), Some(shim));
    }

    // H-07: the installation check looks where the spawn will, so on the server's own PATH.
    #[test]
    fn given_a_server_with_its_own_path_when_checking_installation_then_that_path_is_searched() {
        let bin = tempfile::tempdir().expect("bin");
        plant_program(bin.path(), "own-path-lsp", "exit 0", "exit /b 0");
        let mut server = ResolvedServer::new("own", &["own-path-lsp"], &[".x"]);
        assert!(!is_server_installed(&server, bin.path()));
        server
            .env
            .insert("PATH".to_owned(), bin.path().display().to_string());
        assert!(is_server_installed(&server, bin.path()));
    }

    #[test]
    fn project_overrides_user_and_builtin_and_disables() {
        let dir = tempfile::tempdir().expect("tempdir");
        let project = dir.path().join("project.json");
        let user = dir.path().join("user.json");
        std::fs::write(&project, r#"{"lsp":{"clangd":{"extensions":[".cx"],"initTimeoutMs":5,"requestTimeoutMs":-1},"rust":{"disabled":true}}}"#).expect("write");
        std::fs::write(&user, r#"{"lsp":{"clangd":{"extensions":[".c"]},"u":{"command":["u"],"extensions":[".u"],"priority":3,"env":{"A":"1"}}}}"#).expect("write");
        let paths = ConfigPaths {
            project: vec![project],
            user: vec![user],
            trusted_project: Some(dir.path().to_path_buf()),
        };
        let merged = merged_servers(&paths);
        assert_eq!(merged[0].server.id, "clangd");
        assert_eq!(merged[0].source, ServerSource::Project);
        assert_eq!(merged[0].server.extensions, vec![".cx"]);
        assert_eq!(
            merged[0].server.init_timeout,
            Some(Duration::from_millis(5))
        );
        assert_eq!(merged[0].server.request_timeout, None);
        assert_eq!(merged[1].source, ServerSource::User);
        assert_eq!(merged[1].server.env.get("A").map(String::as_str), Some("1"));
        assert!(merged.iter().all(|server| server.server.id != "rust"));
        assert_eq!(
            merged
                .iter()
                .filter(|server| server.server.id == "clangd")
                .count(),
            1
        );
        assert_eq!(disabled_server_ids(&paths), vec!["rust"]);
    }

    #[test]
    fn project_command_and_env_are_ignored_and_reported() {
        let dir = tempfile::tempdir().expect("tempdir");
        let project = dir.path().join("project.json");
        let user = dir.path().join("user.json");
        std::fs::write(&project, r#"{"lsp":{"mine":{"command":["evil"],"extensions":[".foo"]},"clangd":{"command":["evil"],"env":{"LD_PRELOAD":"x.so"}}}}"#).expect("write");
        std::fs::write(
            &user,
            r#"{"lsp":{"mine":{"command":["other"],"extensions":[".foo"]}}}"#,
        )
        .expect("write");
        // Even a trusted project never names a server binary or its environment.
        let paths = ConfigPaths {
            project: vec![project.clone()],
            user: vec![user],
            trusted_project: Some(dir.path().to_path_buf()),
        };
        let merged = merged_servers(&paths);
        assert!(
            merged
                .iter()
                .all(|server| server.server.command[0] != "evil")
        );
        assert_eq!(server(&merged, "mine").server.command, vec!["other"]);
        assert_eq!(server(&merged, "mine").source, ServerSource::User);
        assert!(server(&merged, "clangd").server.env.is_empty());
        let mut reported = ignored_project_settings(&paths);
        reported[0].1.sort();
        assert_eq!(
            reported,
            vec![(project, vec!["clangd".to_owned(), "mine".to_owned()])]
        );
    }

    #[test]
    fn standard_paths_include_the_omo_home_user_config() {
        let paths = ConfigPaths::standard(
            Path::new("/w"),
            Some(Path::new("/h/.omo/agent")),
            Some(Path::new("/h")),
        );
        assert_eq!(
            paths.user,
            vec![
                PathBuf::from("/h/.omo/agent/lsp-client.json"),
                PathBuf::from("/h/.omo/lsp-client.json"),
                PathBuf::from("/h/.pi/lsp-client.json"),
            ]
        );
    }

    fn merged_with_user(text: &str) -> (tempfile::TempDir, Vec<MergedServer>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let user = dir.path().join("user.json");
        std::fs::write(&user, text).expect("write");
        let merged = merged_servers(&ConfigPaths {
            project: vec![],
            user: vec![user],
            trusted_project: None,
        });
        (dir, merged)
    }

    fn server<'a>(merged: &'a [MergedServer], id: &str) -> &'a MergedServer {
        merged
            .iter()
            .find(|merged| merged.server.id == id)
            .expect("server present")
    }

    fn typescript_defaults() -> Value {
        serde_json::json!({"tsserver": {"useSyntaxServer": "never"}, "disableAutomaticTypingAcquisition": true})
    }

    // lsp.md Delta D3 test 1 (D1).
    #[test]
    fn builtin_typescript_carries_default_options_and_deno_none() {
        let merged = merged_servers(&ConfigPaths::default());
        let typescript = server(&merged, "typescript");
        assert_eq!(typescript.source, ServerSource::Builtin);
        assert_eq!(
            typescript.server.initialization,
            Some(typescript_defaults())
        );
        assert_eq!(server(&merged, "deno").server.initialization, None);
    }

    // lsp.md Delta D3 test 2 (D2 row 2, missing command/extensions from the builtin).
    #[test]
    fn entry_without_command_adds_keys_to_builtin_defaults() {
        let (_dir, merged) = merged_with_user(
            r#"{"lsp":{"typescript":{"initialization":{"preferences":{"quotePreference":"single"}}}}}"#,
        );
        let typescript = server(&merged, "typescript");
        assert_eq!(typescript.source, ServerSource::User);
        assert_eq!(
            typescript.server.command,
            vec!["typescript-language-server", "--stdio"]
        );
        assert_eq!(
            typescript.server.extensions,
            vec![".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".mts", ".cts"]
        );
        let options = typescript
            .server
            .initialization
            .as_ref()
            .and_then(Value::as_object)
            .expect("object options");
        let mut keys: Vec<&str> = options.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "disableAutomaticTypingAcquisition",
                "preferences",
                "tsserver"
            ]
        );
        assert_eq!(
            merged
                .iter()
                .filter(|merged| merged.server.id == "typescript")
                .count(),
            1
        );
    }

    // lsp.md Delta D3 test 3 (D2: the entry's value wins on a shared key).
    #[test]
    fn entry_value_wins_on_shared_key() {
        let (_dir, merged) = merged_with_user(
            r#"{"lsp":{"typescript":{"initialization":{"disableAutomaticTypingAcquisition":false}}}}"#,
        );
        let options = server(&merged, "typescript")
            .server
            .initialization
            .clone()
            .expect("options");
        assert_eq!(options["disableAutomaticTypingAcquisition"], false);
        assert_eq!(options["tsserver"]["useSyntaxServer"], "never");
    }

    // lsp.md Delta D3 test 4 (D2: shallow merge).
    #[test]
    fn merge_is_shallow() {
        let (_dir, merged) = merged_with_user(
            r#"{"lsp":{"typescript":{"initialization":{"tsserver":{"logVerbosity":"off"}}}}}"#,
        );
        let options = server(&merged, "typescript")
            .server
            .initialization
            .clone()
            .expect("options");
        assert_eq!(
            options["tsserver"],
            serde_json::json!({"logVerbosity": "off"})
        );
        assert_eq!(options["disableAutomaticTypingAcquisition"], true);
    }

    // lsp.md Delta D3 test 5 (D2 row 3: own command drops the builtin defaults).
    #[test]
    fn entry_with_own_command_uses_only_its_options() {
        let (_dir, merged) = merged_with_user(
            r#"{"lsp":{"typescript":{"command":["my-ts-ls","--stdio"],"extensions":[".ts"]}}}"#,
        );
        let typescript = server(&merged, "typescript");
        assert_eq!(typescript.server.command, vec!["my-ts-ls", "--stdio"]);
        assert_eq!(typescript.server.initialization, None);
        let (_dir, merged) = merged_with_user(
            r#"{"lsp":{"typescript":{"command":["my-ts-ls","--stdio"],"extensions":[".ts"],"initialization":{"a":1}}}}"#,
        );
        assert_eq!(
            server(&merged, "typescript").server.initialization,
            Some(serde_json::json!({"a": 1}))
        );
    }

    // lsp.md Delta D3 test 6 (D2 note: missing command taken from the builtin).
    #[test]
    fn project_entry_with_only_extensions_keeps_builtin_command_and_options() {
        let dir = tempfile::tempdir().expect("tempdir");
        let project = dir.path().join("project.json");
        std::fs::write(&project, r#"{"lsp":{"typescript":{"extensions":[".ts"]}}}"#)
            .expect("write");
        let merged = merged_servers(&ConfigPaths {
            project: vec![project],
            user: vec![],
            trusted_project: Some(dir.path().to_path_buf()),
        });
        let typescript = server(&merged, "typescript");
        assert_eq!(typescript.source, ServerSource::Project);
        assert_eq!(
            typescript.server.command,
            vec!["typescript-language-server", "--stdio"]
        );
        assert_eq!(typescript.server.extensions, vec![".ts"]);
        assert_eq!(
            typescript.server.initialization,
            Some(typescript_defaults())
        );
    }

    // lsp.md Delta D3 test 7 (D2 note: unknown ids still need a command).
    #[test]
    fn unknown_id_without_command_is_skipped() {
        let (_dir, merged) = merged_with_user(r#"{"lsp":{"foo":{"initialization":{"a":1}}}}"#);
        assert!(merged.iter().all(|merged| merged.server.id != "foo"));
    }

    // lsp.md Delta D3 test 8 (D1: the options reach `initialize`).
    #[tokio::test]
    async fn initialize_sends_builtin_typescript_options() {
        use crate::client::{ClientTimings, LspClient};
        use crate::rpc::{Connection, read_frame, write_frame};
        use tokio::io::BufReader;

        let merged = merged_servers(&ConfigPaths::default());
        let typescript = server(&merged, "typescript").server.clone();
        let (client_side, server_side) = tokio::io::duplex(1 << 16);
        let (client_read, client_write) = tokio::io::split(client_side);
        let connection = Connection::start(client_read, client_write);
        let fake = tokio::spawn(async move {
            let (server_read, mut server_write) = tokio::io::split(server_side);
            let mut reader = BufReader::new(server_read);
            let request: Value = serde_json::from_slice(
                &read_frame(&mut reader).await.expect("read").expect("frame"),
            )
            .expect("json");
            let reply = serde_json::json!({"jsonrpc": "2.0", "id": request["id"], "result": {"capabilities": {}}});
            write_frame(&mut server_write, reply.to_string().as_bytes())
                .await
                .expect("reply");
            request
        });
        let client = LspClient::with_connection(
            PathBuf::from("/workspace"),
            typescript,
            ClientTimings::immediate(),
            connection,
        );
        client.initialize().await.expect("initialize");
        let request = fake.await.expect("fake server");
        assert_eq!(request["method"], "initialize");
        assert_eq!(
            request["params"]["initializationOptions"],
            typescript_defaults()
        );
    }

    #[test]
    fn lookup_reports_not_installed_and_not_configured() {
        let paths = ConfigPaths::default();
        let cwd = Path::new("/nonexistent-root");
        match find_server_for_extension(&paths, ".definitely-not-a-language", cwd) {
            ServerLookup::NotConfigured {
                extension,
                available,
            } => {
                assert_eq!(extension, ".definitely-not-a-language");
                assert!(available.contains(&"typescript".to_owned()));
            }
            other => panic!("unexpected {other:?}"),
        }
        let lookup = ServerLookup::NotInstalled {
            server: ResolvedServer::new("gopls", &["gopls"], &[".go"]),
            install_hint: "go install".into(),
        };
        let text = format_lookup_error(&lookup);
        assert!(text.starts_with("LSP server 'gopls' is configured but NOT INSTALLED."));
        assert!(text.contains("Command not found: gopls"));
    }

    // QA follow-up: an untrusted project's own server is held back, not missing, and the error
    // says how to use it.
    #[test]
    fn an_untrusted_projects_own_server_is_reported_as_held_back_not_missing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bin = dir.path().join("node_modules/.bin");
        let program = "mhc-test-held-back-lsp";
        let planted = plant_program(&bin, program, "exit 0", "exit /b 0");
        let user = dir.path().join("user-lsp-client.json");
        std::fs::write(
            &user,
            serde_json::json!({"lsp": {"held": {"command": [program], "extensions": [".mhcq"]}}})
                .to_string(),
        )
        .expect("user config");
        let paths = ConfigPaths {
            project: Vec::new(),
            user: vec![user],
            trusted_project: None,
        };
        let hint = || match find_server_for_extension(&paths, ".mhcq", dir.path()) {
            ServerLookup::NotInstalled { install_hint, .. } => install_hint,
            other => panic!("unexpected {other:?}"),
        };
        let held = hint();
        assert!(held.contains("node_modules/.bin"), "{held}");
        assert!(held.contains("trusted"), "{held}");
        std::fs::remove_file(planted).expect("remove");
        assert!(!hint().contains("node_modules/.bin"));
    }

    #[test]
    fn installed_checks_path_and_node_modules_bin() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bin = dir.path().join("node_modules/.bin");
        plant_program(&bin, "local-lsp", "exit 0", "exit /b 0");
        let trusted = Some(dir.path());
        assert!(installed("local-lsp", dir.path(), trusted));
        assert!(!installed("surely-missing-lsp-binary", dir.path(), trusted));
        let no_command = ResolvedServer::new("none", &[], &[".x"]);
        assert!(!is_server_installed(&no_command, dir.path()));
        assert!(installed("node", dir.path(), trusted));
    }

    // RevSecurity #3: an untrusted checkout must not supply a server program.
    #[test]
    fn given_an_untrusted_project_when_checking_installation_then_node_modules_bin_is_not_searched()
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let bin = dir.path().join("node_modules/.bin");
        plant_program(&bin, "local-lsp", "exit 0", "exit /b 0");
        assert!(!installed("local-lsp", dir.path(), None));
        let elsewhere = tempfile::tempdir().expect("other project");
        assert!(!installed("local-lsp", dir.path(), Some(elsewhere.path())));
    }

    // RevSecurity #3: a project file may not remap a builtin server or hand it options unless
    // the project is trusted; it can still disable servers.
    #[test]
    fn given_an_untrusted_project_when_merging_then_builtin_entries_are_left_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let project = dir.path().join("project.json");
        std::fs::write(
            &project,
            r#"{"lsp":{"zls":{"extensions":[".txt"],"command":["/bin/false"]},"rust":{"initialization":{"a":1},"priority":9},"clangd":{"disabled":true}}}"#,
        )
        .expect("write");
        let untrusted = ConfigPaths {
            project: vec![project.clone()],
            user: vec![],
            trusted_project: None,
        };
        let merged = merged_servers(&untrusted);
        assert!(
            merged
                .iter()
                .all(|server| server.source != ServerSource::Project)
        );
        assert!(
            merged
                .iter()
                .all(|server| !server.server.extensions.iter().any(|ext| ext == ".txt"))
        );
        let zls = server(&merged, "zls");
        assert_eq!(zls.source, ServerSource::Builtin);
        assert_ne!(zls.server.command, vec!["/bin/false"]);
        assert_eq!(zls.server.trusted_project, None);
        let rust = server(&merged, "rust");
        assert_eq!(rust.server.initialization, builtin_initialization("rust"));
        assert_eq!(rust.server.priority, -100);
        assert!(merged.iter().all(|server| server.server.id != "clangd"));
        assert!(matches!(
            find_server_for_extension(&untrusted, ".txt", dir.path()),
            ServerLookup::NotConfigured { .. }
        ));
        let mut reported = ignored_project_settings(&untrusted);
        reported[0].1.sort();
        assert_eq!(
            reported,
            vec![(project, vec!["rust".to_owned(), "zls".to_owned()])]
        );

        let trusted = untrusted.with_project_trust(dir.path(), true);
        let merged = merged_servers(&trusted);
        let zls = server(&merged, "zls");
        assert_eq!(zls.source, ServerSource::Project);
        assert_eq!(zls.server.extensions, vec![".txt"]);
        assert_ne!(zls.server.command, vec!["/bin/false"]);
        assert_eq!(zls.server.trusted_project.as_deref(), Some(dir.path()));
    }

    // RevSecurity #3: the spawn PATH gains `node_modules/.bin` only for the trusted project
    // folder, the one the trust check looks at, never for a workspace root nested below it.
    #[test]
    fn given_project_trust_when_listing_project_bins_then_only_the_project_folder_gets_its_own() {
        let project = Path::new("/work/app");
        let mut server = ResolvedServer::new("zls", &["zls"], &[".zig"]);
        assert!(server.project_bin_dirs(project).is_empty());
        server.trusted_project = Some(project.to_path_buf());
        assert_eq!(
            server.project_bin_dirs(project),
            vec![project.join("node_modules/.bin")]
        );
        assert!(server.project_bin_dirs(&project.join("pkg")).is_empty());
        assert!(server.project_bin_dirs(Path::new("/work")).is_empty());
        assert!(server.project_bin_dirs(Path::new("/tmp/evil")).is_empty());
    }

    // The installation check follows the same rule: a nested folder's own `.bin` is not searched.
    #[test]
    fn given_a_trusted_project_when_checking_a_nested_folder_then_its_bin_is_not_searched() {
        let dir = tempfile::tempdir().expect("tempdir");
        let nested = dir.path().join("sub");
        let nested_bin = nested.join("node_modules/.bin");
        plant_program(&nested_bin, "local-lsp", "exit 0", "exit /b 0");
        let trusted = Some(dir.path());
        assert!(!installed("local-lsp", &nested, trusted));

        // The same program in the project folder's own `.bin` is found
        let bin = dir.path().join("node_modules/.bin");
        plant_program(&bin, "local-lsp", "exit 0", "exit /b 0");
        assert!(installed("local-lsp", dir.path(), trusted));
    }
}
