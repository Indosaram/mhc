//! The OS sandbox around memory lane children (`memory.reflection.sandbox`).
//!
//! Behaviour spec: `docs/cleanroom/specs/memory-surface.md` §12.1. A reflection or facts child may
//! use the network, start processes and read the whole filesystem, but it may only write to the
//! paths its run needs. Linux wraps the child in `bwrap`, macOS in `sandbox-exec`; anywhere else
//! the sandbox is unavailable. `auto` then runs the child unsandboxed with a warning, `required`
//! refuses to start it.
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use maho_support::canonicalize_lenient;

/// The reason recorded when `required` cannot sandbox a child.
pub const UNAVAILABLE_REASON: &str = "sandbox_unavailable";

/// `memory.reflection.sandbox`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SandboxMode {
    Off,
    Auto,
    Required,
}

impl SandboxMode {
    /// The configured mode; an unknown or missing value is `auto`.
    pub fn from_config(config: &crate::engine::EngineConfig) -> Self {
        match config.text("/reflection/sandbox").as_deref() {
            Some("off") => Self::Off,
            Some("required") => Self::Required,
            _ => Self::Auto,
        }
    }
}

/// What the host offers a sandbox: the platform, the programs on `PATH` and whether they work.
pub trait SandboxHost: Send + Sync {
    /// `std::env::consts::OS` on the real host.
    fn os(&self) -> &str;
    /// The full path of `program` when it is on `PATH`.
    fn which(&self, program: &str) -> Option<PathBuf>;
    /// Whether `argv` (a sandbox command line ending in a harmless program) runs to a successful
    /// exit here. An installed sandbox program can still be unusable, for example when the kernel
    /// refuses it a new namespace.
    fn runs(&self, argv: &[String]) -> bool;
    /// The home directory the child resolves its own state from.
    fn home(&self) -> PathBuf;
    /// One variable of the environment the child inherits.
    fn var(&self, key: &str) -> Option<String>;
}

/// The machine this process runs on.
pub struct SystemSandboxHost;

impl SandboxHost for SystemSandboxHost {
    fn os(&self) -> &str {
        std::env::consts::OS
    }

    fn which(&self, program: &str) -> Option<PathBuf> {
        maho_support::find_program(
            program,
            &maho_support::ProgramSearch {
                env: &|name: &str| std::env::var_os(name),
                cwd: &std::env::current_dir().unwrap_or_default(),
                windows: cfg!(windows),
            },
        )
    }

    fn runs(&self, argv: &[String]) -> bool {
        let Some((program, args)) = argv.split_first() else {
            return false;
        };
        std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn home(&self) -> PathBuf {
        crate::identity_layout::home_directory()
    }

    fn var(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }
}

/// What one child may write besides its private temp directory.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Grants {
    /// The run's own paths. They must already exist and stay writable even when they sit inside
    /// a protected directory.
    pub run: Vec<PathBuf>,
    /// Paths that stay read-only although they sit inside the child's own state directories: the
    /// memory root (the child changes the store only through its run paths) and the agent's code
    /// and configuration that a child must not plant anything into.
    pub protected: Vec<PathBuf>,
}

/// How a child is to be started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SandboxPlan {
    /// Start the child as it is.
    Plain,
    /// Start the child under this argv prefix, with `TMPDIR` pointed at `temp`.
    Wrapped { prefix: Vec<String>, temp: PathBuf },
    /// Start it unsandboxed; the warning goes into the run record and receipt.
    Unsandboxed { warning: String },
    /// Do not start it.
    Refused { reason: String },
}

fn unavailable(mode: SandboxMode, why: String) -> SandboxPlan {
    match mode {
        SandboxMode::Required => SandboxPlan::Refused {
            reason: format!("{UNAVAILABLE_REASON}: {why}"),
        },
        _ => SandboxPlan::Unsandboxed {
            warning: format!("ran without a sandbox: {why}"),
        },
    }
}

fn sbpl_quote(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

/// Every symbolic link that is followed on the way to `path`, each at its own real location.
/// `path` must be absolute.
fn links_on(path: &Path) -> Vec<PathBuf> {
    /// As many as Linux follows; a longer chain does not resolve anyway.
    const MOST: usize = 40;
    let reversed = |path: &Path| -> Vec<OsString> {
        path.components()
            .rev()
            .map(|component| component.as_os_str().to_owned())
            .collect()
    };
    let mut links = Vec::new();
    let mut current = PathBuf::new();
    let mut rest = reversed(path);
    while let Some(part) = rest.pop() {
        if part == Component::CurDir.as_os_str() {
            continue;
        }
        if part == Component::ParentDir.as_os_str() {
            current.pop();
            continue;
        }
        current.push(part);
        if links.len() < MOST
            && let Ok(target) = std::fs::read_link(&current)
        {
            links.push(current.clone());
            // A relative target starts at the link's directory; an absolute one replaces it.
            current.pop();
            rest.extend(reversed(&target));
        }
    }
    links
}

/// `sandbox-exec` compares the real path of a file, so every path must already be canonical.
///
/// SBPL applies the last rule that matches, so the order is: the child's state writable, the
/// protected paths and the links that lead to them read-only again, the run paths writable again.
fn macos_profile(
    state: &[PathBuf],
    protected: &[PathBuf],
    links: &[PathBuf],
    run: &[PathBuf],
) -> String {
    let mut profile = String::from(
        "(version 1)\n(allow default)\n(deny file-write*)\n\
         (allow file-write* (literal \"/dev/null\") (literal \"/dev/tty\") (literal \"/dev/dtracehelper\"))\n",
    );
    for path in state {
        profile.push_str(&format!(
            "(allow file-write* (subpath \"{}\"))\n",
            sbpl_quote(path)
        ));
    }
    for path in protected {
        profile.push_str(&format!(
            "(deny file-write* (subpath \"{}\"))\n",
            sbpl_quote(path)
        ));
    }
    for link in links {
        profile.push_str(&format!(
            "(deny file-write* (literal \"{}\"))\n",
            sbpl_quote(link)
        ));
    }
    for path in run {
        profile.push_str(&format!(
            "(allow file-write* (subpath \"{}\"))\n",
            sbpl_quote(path)
        ));
    }
    profile
}

/// Where a child `mhc` session keeps its own state: the shared `~/.omo` home (migration lock,
/// per-feature state), the agent dir (auth store and its lock, settings, sessions, the usage
/// ledger, the delegated-run inbox) and the user cache dir of `mhc`. A child that cannot write
/// these cannot refresh a login or even start cleanly, so every sandbox grants them.
pub fn child_state_dirs(host: &dyn SandboxHost) -> Vec<PathBuf> {
    let home = host.home();
    let omo = home.join(".omo");
    let mut dirs = vec![omo.clone()];
    let agent = child_agent_dir(host, &home).unwrap_or_else(|| omo.join("agent"));
    // An `agent` that is a link to a directory elsewhere is not covered by `~/.omo`.
    if !maho_support::is_within(&agent, &omo) {
        dirs.push(agent);
    }
    let non_empty = |key: &str| host.var(key).filter(|value| !value.trim().is_empty());
    let cache = if host.os() == "macos" {
        home.join("Library").join("Caches")
    } else {
        non_empty("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| home.join(".cache"))
    };
    dirs.push(cache.join("mhc"));
    dirs
}

/// The agent dir override the child honours (`<brand>_CODING_AGENT_DIR`), resolved the way the
/// child resolves it: `~` against the home directory, a relative path against the working
/// directory this process shares with the child.
fn child_agent_dir(host: &dyn SandboxHost, home: &Path) -> Option<PathBuf> {
    let value = ["MAHO", "SENPI", "PI", "OMO"]
        .iter()
        .find_map(|prefix| host.var(&format!("{prefix}_CODING_AGENT_DIR")))
        .filter(|value| !value.is_empty())?;
    let path = if value == "~" {
        home.to_path_buf()
    } else if let Some(rest) = value.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(&value)
    };
    if path.is_absolute() {
        return Some(path);
    }
    std::env::current_dir().ok().map(|cwd| cwd.join(path))
}

/// The agent code and configuration inside the child's state directories that stay read-only:
/// extensions, skills and helper binaries the next session would run, and the user configuration.
/// Only paths that exist can be bound; a missing one is created as an empty directory for the
/// directories, and skipped for the configuration files (an empty `omo.jsonc` would shadow an
/// `omo.json`).
pub fn protected_agent_paths(host: &dyn SandboxHost) -> Vec<PathBuf> {
    let home = host.home();
    let omo = home.join(".omo");
    let agent = child_agent_dir(host, &home).unwrap_or_else(|| omo.join("agent"));
    let mut paths: Vec<PathBuf> = ["extensions", "skills", "bin"]
        .iter()
        .map(|name| agent.join(name))
        .collect();
    paths.extend(
        ["omo.jsonc", "omo.json"]
            .iter()
            .map(|name| omo.join(name))
            .filter(|path| path.is_file()),
    );
    paths
}

/// Decide how to start a child that may write only to its own state directories
/// ([`child_state_dirs`]), the run paths of `grants` and a private temp directory created
/// under `temp_parent`. Every run path must already exist; the state and protected directories
/// are created when missing.
pub fn plan(
    mode: SandboxMode,
    host: &dyn SandboxHost,
    grants: &Grants,
    temp_parent: &Path,
) -> SandboxPlan {
    if mode == SandboxMode::Off {
        return SandboxPlan::Plain;
    }
    if let Some(missing) = grants.run.iter().find(|path| !path.exists()) {
        return unavailable(
            mode,
            format!("{} cannot be granted to the child", missing.display()),
        );
    }
    let temp = temp_parent.join("tmp");
    if let Err(error) = std::fs::create_dir_all(&temp) {
        return unavailable(mode, format!("{}: {error}", temp.display()));
    }
    let state = child_state_dirs(host);
    for dir in state
        .iter()
        .chain(grants.protected.iter().filter(|path| !path.exists()))
    {
        if let Err(error) = std::fs::create_dir_all(dir) {
            return unavailable(mode, format!("{}: {error}", dir.display()));
        }
    }
    // Both sandboxes need real paths: `sandbox-exec` matches nothing else, and `bwrap` cannot
    // mount on a link.
    let real = |paths: &[PathBuf]| -> Vec<PathBuf> {
        paths
            .iter()
            .map(|path| canonicalize_lenient(path))
            .collect()
    };
    let state = real(&state);
    let protected = real(&grants.protected);
    let mut run = real(&grants.run);
    run.push(canonicalize_lenient(&temp));
    // A protected path is only as safe as the links that lead to it: a child that may write the
    // directory of such a link could put its own directory in the link's place.
    let mut links: Vec<PathBuf> = grants
        .protected
        .iter()
        .flat_map(|path| links_on(path))
        .filter(|link| state.iter().any(|dir| link.starts_with(dir)))
        .collect();
    links.sort();
    links.dedup();
    match host.os() {
        "linux" => {
            let Some(bwrap) = host.which("bwrap") else {
                return unavailable(mode, "bwrap is not on PATH".to_owned());
            };
            let mut prefix = vec![
                bwrap.to_string_lossy().into_owned(),
                "--ro-bind".to_owned(),
                "/".to_owned(),
                "/".to_owned(),
                "--dev".to_owned(),
                "/dev".to_owned(),
                "--proc".to_owned(),
                "/proc".to_owned(),
            ];
            let mut probe = prefix.clone();
            probe.extend(["--".to_owned(), "true".to_owned()]);
            if !host.runs(&probe) {
                return unavailable(mode, "bwrap cannot create a sandbox here".to_owned());
            }
            // `bwrap` cannot make a link read-only. `auto` accepts that; what the link leads to
            // stays read-only.
            if mode == SandboxMode::Required
                && let Some(link) = links.first()
            {
                return unavailable(
                    mode,
                    format!(
                        "bwrap cannot protect the symbolic link {} from the child",
                        link.display()
                    ),
                );
            }
            // Later mounts cover earlier ones: state writable, protected read-only again, the run
            // paths writable again.
            let mut bind = |flag: &str, path: &Path| {
                let path = path.to_string_lossy().into_owned();
                prefix.extend([flag.to_owned(), path.clone(), path]);
            };
            for path in &state {
                bind("--bind", path);
            }
            for path in &protected {
                bind("--ro-bind", path);
            }
            for path in &run {
                bind("--bind", path);
            }
            prefix.push("--die-with-parent".to_owned());
            prefix.push("--".to_owned());
            SandboxPlan::Wrapped { prefix, temp }
        }
        "macos" => {
            let Some(exec) = host.which("sandbox-exec") else {
                return unavailable(mode, "sandbox-exec is not on PATH".to_owned());
            };
            let probe = [
                exec.to_string_lossy().into_owned(),
                "-p".to_owned(),
                "(version 1)(allow default)".to_owned(),
                "/usr/bin/true".to_owned(),
            ];
            if !host.runs(&probe) {
                return unavailable(mode, "sandbox-exec cannot start a sandbox here".to_owned());
            }
            SandboxPlan::Wrapped {
                prefix: vec![
                    exec.to_string_lossy().into_owned(),
                    "-p".to_owned(),
                    macos_profile(&state, &protected, &links, &run),
                ],
                temp,
            }
        }
        other => unavailable(mode, format!("no sandbox is available on {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Host {
        os: &'static str,
        programs: Vec<&'static str>,
        works: bool,
        home: PathBuf,
        vars: Vec<(&'static str, String)>,
    }

    impl Host {
        fn new(os: &'static str, programs: Vec<&'static str>, works: bool, home: &Path) -> Self {
            Self {
                os,
                programs,
                works,
                home: home.to_path_buf(),
                vars: Vec::new(),
            }
        }
    }

    impl SandboxHost for Host {
        fn os(&self) -> &str {
            self.os
        }

        fn which(&self, program: &str) -> Option<PathBuf> {
            self.programs
                .contains(&program)
                .then(|| PathBuf::from(format!("/usr/bin/{program}")))
        }

        fn runs(&self, _argv: &[String]) -> bool {
            self.works
        }

        fn home(&self) -> PathBuf {
            self.home.clone()
        }

        fn var(&self, key: &str) -> Option<String> {
            self.vars
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| value.clone())
        }
    }

    fn run_only(paths: &[PathBuf]) -> Grants {
        Grants {
            run: paths.to_vec(),
            protected: Vec::new(),
        }
    }

    /// The position of `--<flag> path path` in a bwrap prefix, for the real path of `path`.
    fn bind_at(prefix: &[String], flag: &str, path: &Path) -> Option<usize> {
        let path = canonicalize_lenient(path).to_string_lossy().into_owned();
        prefix
            .windows(3)
            .position(|w| w[0] == flag && w[1] == path && w[2] == path)
    }

    #[test]
    fn off_starts_the_child_plainly() {
        let dir = tempfile::tempdir().expect("dir");
        let host = Host::new("linux", vec!["bwrap"], true, dir.path());
        assert_eq!(
            plan(SandboxMode::Off, &host, &Grants::default(), dir.path()),
            SandboxPlan::Plain
        );
    }

    #[test]
    fn required_without_bwrap_refuses_and_auto_warns() {
        let dir = tempfile::tempdir().expect("dir");
        let host = Host::new("linux", Vec::new(), true, dir.path());
        let required = plan(SandboxMode::Required, &host, &Grants::default(), dir.path());
        assert!(
            matches!(&required, SandboxPlan::Refused { reason } if reason.starts_with(UNAVAILABLE_REASON)),
            "{required:?}"
        );
        let auto = plan(SandboxMode::Auto, &host, &Grants::default(), dir.path());
        assert!(
            matches!(&auto, SandboxPlan::Unsandboxed { warning } if warning.contains("bwrap")),
            "{auto:?}"
        );
    }

    #[test]
    fn a_sandbox_program_that_cannot_run_is_unavailable() {
        let dir = tempfile::tempdir().expect("dir");
        let host = Host::new("linux", vec!["bwrap"], false, dir.path());
        let required = plan(SandboxMode::Required, &host, &Grants::default(), dir.path());
        assert!(
            matches!(&required, SandboxPlan::Refused { reason } if reason.contains("cannot create a sandbox")),
            "{required:?}"
        );
        let auto = plan(SandboxMode::Auto, &host, &Grants::default(), dir.path());
        assert!(
            matches!(&auto, SandboxPlan::Unsandboxed { warning } if warning.contains("cannot create a sandbox")),
            "{auto:?}"
        );
    }

    #[test]
    fn bwrap_binds_every_writable_path_and_a_private_temp() {
        let dir = tempfile::tempdir().expect("dir");
        let worktree = dir.path().join("wt");
        std::fs::create_dir_all(&worktree).expect("wt");
        let host = Host::new("linux", vec!["bwrap"], true, dir.path());
        let SandboxPlan::Wrapped { prefix, temp } = plan(
            SandboxMode::Auto,
            &host,
            &run_only(std::slice::from_ref(&worktree)),
            dir.path(),
        ) else {
            panic!("expected a wrapper");
        };
        assert_eq!(prefix[0], "/usr/bin/bwrap");
        assert_eq!(&prefix[1..4], ["--ro-bind", "/", "/"]);
        assert!(bind_at(&prefix, "--bind", &worktree).is_some());
        assert!(bind_at(&prefix, "--bind", &temp).is_some());
        assert!(!prefix.iter().any(|arg| arg == "--unshare-net"));
        assert!(temp.is_dir());
    }

    #[test]
    fn a_missing_run_path_makes_the_sandbox_unavailable() {
        let dir = tempfile::tempdir().expect("dir");
        let host = Host::new("linux", vec!["bwrap"], true, dir.path());
        let missing = dir.path().join("worktree");
        assert!(matches!(
            plan(
                SandboxMode::Required,
                &host,
                &run_only(&[missing]),
                dir.path()
            ),
            SandboxPlan::Refused { .. }
        ));
    }

    /// Given a fresh home with no auth or settings lock files (the facts child's situation),
    /// when the sandbox is required, then it is still set up and grants the agent dir, where the
    /// auth store takes its lock on `auth.json` itself.
    #[test]
    fn a_child_without_lock_files_gets_a_sandbox_that_grants_the_agent_dir() {
        let home = tempfile::tempdir().expect("home");
        let work = home.path().join(".omo/memory/agents/p/runtime/facts/w");
        std::fs::create_dir_all(&work).expect("work");
        let host = Host::new("linux", vec!["bwrap"], true, home.path());
        let SandboxPlan::Wrapped { prefix, .. } = plan(
            SandboxMode::Required,
            &host,
            &run_only(std::slice::from_ref(&work)),
            &work,
        ) else {
            panic!("expected a wrapper");
        };
        assert!(bind_at(&prefix, "--bind", &home.path().join(".omo")).is_some());
        assert!(bind_at(&prefix, "--bind", &home.path().join(".cache/mhc")).is_some());
        assert!(home.path().join(".cache/mhc").is_dir());
    }

    /// Given the real layout of a reflection child (agent dir and memory root under `~/.omo`, the
    /// run worktree inside the memory root), when the plan is built, then the agent home is
    /// writable, the memory root is read-only again and the run paths are writable again, in that
    /// order.
    #[test]
    fn a_reflection_child_layout_keeps_the_store_read_only_but_the_agent_home_writable() {
        let home = tempfile::tempdir().expect("home");
        let omo = home.path().join(".omo");
        let memory = omo.join("memory");
        let worktree = memory.join("agents/p/runtime/worktrees/run-1");
        let run_dir = memory.join("agents/p/runtime/reflection/runs/run-1");
        for dir in [&worktree, &run_dir, &omo.join("agent")] {
            std::fs::create_dir_all(dir).expect("layout");
        }
        let host = Host::new("linux", vec!["bwrap"], true, home.path());
        let grants = Grants {
            run: vec![worktree.clone(), run_dir.clone()],
            protected: vec![memory.clone()],
        };
        let SandboxPlan::Wrapped { prefix, .. } = plan(SandboxMode::Auto, &host, &grants, &run_dir)
        else {
            panic!("expected a wrapper");
        };
        let state = bind_at(&prefix, "--bind", &omo).expect("agent home");
        let store = bind_at(&prefix, "--ro-bind", &memory).expect("memory root");
        let run = bind_at(&prefix, "--bind", &worktree).expect("worktree");
        assert!(state < store && store < run, "{prefix:?}");
    }

    #[test]
    fn an_agent_dir_override_outside_the_omo_home_is_granted_too() {
        let home = tempfile::tempdir().expect("home");
        let elsewhere = tempfile::tempdir().expect("agent");
        let mut host = Host::new("linux", vec!["bwrap"], true, home.path());
        host.vars.push((
            "MAHO_CODING_AGENT_DIR",
            elsewhere.path().to_string_lossy().into_owned(),
        ));
        let SandboxPlan::Wrapped { prefix, .. } =
            plan(SandboxMode::Auto, &host, &Grants::default(), home.path())
        else {
            panic!("expected a wrapper");
        };
        assert!(bind_at(&prefix, "--bind", elsewhere.path()).is_some());
        assert!(
            protected_agent_paths(&host)
                .iter()
                .any(|path| path == &elsewhere.path().join("extensions"))
        );
    }

    #[test]
    fn other_platforms_have_no_sandbox() {
        let dir = tempfile::tempdir().expect("dir");
        let host = Host::new("windows", Vec::new(), true, dir.path());
        assert!(matches!(
            plan(SandboxMode::Auto, &host, &Grants::default(), dir.path()),
            SandboxPlan::Unsandboxed { .. }
        ));
    }

    #[test]
    fn macos_allows_writes_only_under_the_granted_paths() {
        let dir = tempfile::tempdir().expect("dir");
        let memory = dir.path().join(".omo/memory");
        let run = memory.join("run");
        std::fs::create_dir_all(&run).expect("run");
        let host = Host::new("macos", vec!["sandbox-exec"], true, dir.path());
        let grants = Grants {
            run: vec![run.clone()],
            protected: vec![memory.clone()],
        };
        let SandboxPlan::Wrapped { prefix, .. } = plan(SandboxMode::Required, &host, &grants, &run)
        else {
            panic!("expected a wrapper");
        };
        assert_eq!(prefix[1], "-p");
        let profile = &prefix[2];
        assert!(profile.contains("(deny file-write*)"));
        let state = rule_at(profile, "allow", "subpath", &real(&dir.path().join(".omo")));
        let store = rule_at(profile, "deny", "subpath", &real(&memory));
        let granted = rule_at(profile, "allow", "subpath", &real(&run));
        assert!(state < store && store < granted, "{profile}");
    }

    fn real(path: &Path) -> PathBuf {
        path.canonicalize().expect("the path exists")
    }

    /// The position of one `file-write*` rule in a macOS profile.
    fn rule_at(profile: &str, verdict: &str, filter: &str, path: &Path) -> usize {
        let rule = format!(
            "({verdict} file-write* ({filter} \"{}\"))",
            sbpl_quote(path)
        );
        profile
            .find(&rule)
            .unwrap_or_else(|| panic!("no rule {rule} in {profile}"))
    }

    /// A home whose `.omo` is a link to a directory elsewhere, with the `skills` of the agent dir
    /// linked to a third place, as a dotfiles setup makes them.
    #[cfg(unix)]
    struct LinkedHome {
        /// Holds the three directories.
        _base: tempfile::TempDir,
        home: PathBuf,
        /// Where `~/.omo` leads.
        omo: PathBuf,
        /// Where `~/.omo/agent/skills` leads.
        skills: PathBuf,
        worktree: PathBuf,
    }

    #[cfg(unix)]
    impl LinkedHome {
        fn new() -> Self {
            let base = tempfile::tempdir().expect("base");
            let root = real(base.path());
            let (home, omo, skills) = (root.join("home"), root.join("omo"), root.join("skills"));
            for dir in [
                &home,
                &skills,
                &omo.join("agent"),
                &omo.join("memory/repo"),
                &omo.join("memory/worktree"),
            ] {
                std::fs::create_dir_all(dir).expect("layout");
            }
            std::os::unix::fs::symlink(&omo, home.join(".omo")).expect("omo link");
            std::os::unix::fs::symlink(&skills, omo.join("agent/skills")).expect("skills link");
            Self {
                worktree: home.join(".omo/memory/worktree"),
                _base: base,
                home,
                omo,
                skills,
            }
        }

        fn plan(&self, mode: SandboxMode, host: &dyn SandboxHost) -> SandboxPlan {
            let mut protected = vec![self.home.join(".omo/memory")];
            protected.extend(protected_agent_paths(host));
            let grants = Grants {
                run: vec![self.worktree.clone()],
                protected,
            };
            plan(mode, host, &grants, &self.worktree)
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_macos_profile_names_real_paths_when_the_omo_home_is_a_link() {
        let linked = LinkedHome::new();
        let host = Host::new("macos", vec!["sandbox-exec"], true, &linked.home);
        let SandboxPlan::Wrapped { prefix, .. } = linked.plan(SandboxMode::Required, &host) else {
            panic!("expected a wrapper");
        };
        let profile = &prefix[2];
        let state = rule_at(profile, "allow", "subpath", &linked.omo);
        let store = rule_at(profile, "deny", "subpath", &linked.omo.join("memory"));
        let skills = rule_at(profile, "deny", "subpath", &linked.skills);
        // The link itself must not be replaceable by a directory of the child.
        let link = rule_at(profile, "deny", "literal", &linked.omo.join("agent/skills"));
        let run = rule_at(
            profile,
            "allow",
            "subpath",
            &linked.omo.join("memory/worktree"),
        );
        assert!(state < store && store < run, "{profile}");
        assert!(state < skills && state < link && link < run, "{profile}");
        assert!(
            !profile.contains(&sbpl_quote(&linked.home.join(".omo"))),
            "{profile}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn bwrap_binds_real_paths_and_required_refuses_a_link_it_cannot_protect() {
        let linked = LinkedHome::new();
        let host = Host::new("linux", vec!["bwrap"], true, &linked.home);
        let SandboxPlan::Wrapped { prefix, .. } = linked.plan(SandboxMode::Auto, &host) else {
            panic!("expected a wrapper");
        };
        for bound in prefix.windows(3).filter(|w| w[0].ends_with("bind")) {
            let path = Path::new(&bound[1]);
            assert_eq!(real(path), path, "{prefix:?}");
        }
        assert!(bind_at(&prefix, "--bind", &linked.omo).is_some());
        assert!(bind_at(&prefix, "--ro-bind", &linked.skills).is_some());

        let link = linked.omo.join("agent/skills");
        let required = linked.plan(SandboxMode::Required, &host);
        assert!(
            matches!(&required, SandboxPlan::Refused { reason }
                if reason.contains(&link.display().to_string())),
            "{required:?}"
        );
        // With a plain directory there is nothing to refuse, although `~/.omo` is still a link.
        std::fs::remove_file(&link).expect("unlink");
        let required = linked.plan(SandboxMode::Required, &host);
        assert!(
            matches!(required, SandboxPlan::Wrapped { .. }),
            "{required:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_agent_dir_linked_out_of_the_omo_home_is_granted_where_it_really_is() {
        let base = tempfile::tempdir().expect("base");
        let elsewhere = base.path().join("elsewhere");
        let omo = base.path().join("home/.omo");
        std::fs::create_dir_all(&elsewhere).expect("agent");
        std::fs::create_dir_all(&omo).expect("omo");
        std::os::unix::fs::symlink(&elsewhere, omo.join("agent")).expect("link");
        let host = Host::new(
            "macos",
            vec!["sandbox-exec"],
            true,
            &base.path().join("home"),
        );
        let SandboxPlan::Wrapped { prefix, .. } =
            plan(SandboxMode::Auto, &host, &Grants::default(), base.path())
        else {
            panic!("expected a wrapper");
        };
        rule_at(&prefix[2], "allow", "subpath", &real(&elsewhere));
    }

    #[cfg(unix)]
    #[test]
    fn every_link_on_a_path_is_found_and_a_loop_ends() {
        let base = tempfile::tempdir().expect("base");
        let root = real(base.path());
        std::fs::create_dir_all(root.join("target/dir")).expect("target");
        std::os::unix::fs::symlink("target/../target", root.join("relative")).expect("link");
        std::os::unix::fs::symlink(root.join("relative"), root.join("absolute")).expect("link");
        assert_eq!(
            links_on(&root.join("absolute/dir")),
            [root.join("absolute"), root.join("relative")]
        );
        assert!(links_on(&root.join("target/dir")).is_empty());

        std::os::unix::fs::symlink("loop", root.join("loop")).expect("link");
        assert!(!links_on(&root.join("loop/dir")).is_empty());
    }

    /// The real host, except that the child's home is a temp dir.
    #[cfg(target_os = "linux")]
    struct RealHost(PathBuf);

    #[cfg(target_os = "linux")]
    impl SandboxHost for RealHost {
        fn os(&self) -> &str {
            SystemSandboxHost.os()
        }

        fn which(&self, program: &str) -> Option<PathBuf> {
            SystemSandboxHost.which(program)
        }

        fn runs(&self, argv: &[String]) -> bool {
            SystemSandboxHost.runs(argv)
        }

        fn home(&self) -> PathBuf {
            self.0.clone()
        }

        fn var(&self, _key: &str) -> Option<String> {
            None
        }
    }

    /// Whether `bwrap` can actually create a sandbox here; says so when it cannot.
    #[cfg(target_os = "linux")]
    fn bwrap_works() -> bool {
        let Some(bwrap) = SystemSandboxHost.which("bwrap") else {
            eprintln!("skipped-by-environment: bwrap is not on PATH");
            return false;
        };
        let works = std::process::Command::new(&bwrap)
            .args([
                "--ro-bind",
                "/",
                "/",
                "--dev",
                "/dev",
                "--proc",
                "/proc",
                "true",
            ])
            .status()
            .is_ok_and(|status| status.success());
        if !works {
            eprintln!("skipped-by-environment: bwrap cannot create a sandbox here");
        }
        works
    }

    /// Whether a shell under `prefix` can write `target`.
    #[cfg(target_os = "linux")]
    fn child_writes(prefix: &[String], target: &Path) -> bool {
        std::process::Command::new(&prefix[0])
            .args(&prefix[1..])
            .arg("/bin/sh")
            .arg("-c")
            .arg(format!("echo x > '{}'", target.display()))
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    /// Skipped where `bwrap` does not work. Given a linked `~/.omo`, the child starts, writes
    /// through the link and cannot change the store or the linked skills.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_bwrap_child_starts_when_the_omo_home_is_a_link() {
        if !bwrap_works() {
            return;
        }
        let linked = LinkedHome::new();
        let host = RealHost(linked.home.clone());
        let SandboxPlan::Wrapped { prefix, .. } = linked.plan(SandboxMode::Auto, &host) else {
            panic!("expected a wrapper");
        };
        let omo = linked.home.join(".omo");
        assert!(child_writes(&prefix, &omo.join("agent/auth.json.lock")));
        assert!(child_writes(&prefix, &linked.worktree.join("inside.md")));
        assert!(!child_writes(&prefix, &omo.join("memory/repo/escape.md")));
        assert!(!child_writes(&prefix, &omo.join("agent/skills/planted.md")));
        assert!(!linked.skills.join("planted.md").exists());
    }

    /// Runs only where `bwrap` can actually create a sandbox; elsewhere it reports itself as
    /// skipped by the environment. Given the real layout of a reflection child, the child can
    /// take the auth lock and the migration lock and write its worktree, but cannot write the
    /// memory store outside its run paths or anywhere else.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_bwrap_child_cannot_write_outside_its_grants() {
        if !bwrap_works() {
            return;
        }
        let home = tempfile::tempdir().expect("home");
        let outside = tempfile::tempdir().expect("outside");
        let omo = home.path().join(".omo");
        let memory = omo.join("memory");
        let repo = memory.join("agents/p/repo");
        let worktree = memory.join("agents/p/runtime/worktrees/run-1");
        for dir in [&repo, &worktree, &omo.join("agent")] {
            std::fs::create_dir_all(dir).expect("layout");
        }
        let host = RealHost(home.path().to_path_buf());
        let grants = Grants {
            run: vec![worktree.clone()],
            protected: vec![memory.clone()],
        };
        let SandboxPlan::Wrapped { prefix, .. } =
            plan(SandboxMode::Required, &host, &grants, &worktree)
        else {
            panic!("expected a wrapper");
        };
        let run = |target: &Path| child_writes(&prefix, target);
        assert!(run(&worktree.join("inside.txt")));
        assert!(run(&omo.join("agent").join("auth.json.lock")));
        assert!(run(&omo.join(".migration.lock")));
        assert!(!run(&repo.join("escape.md")));
        assert!(!repo.join("escape.md").exists());
        assert!(!run(&outside.path().join("escape.txt")));
        assert!(!outside.path().join("escape.txt").exists());
    }
}
