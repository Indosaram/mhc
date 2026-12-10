//! The OS sandbox around memory lane children (`memory.reflection.sandbox`).
//!
//! Behaviour spec: `docs/cleanroom/specs/memory-surface.md` §12.1. A reflection or facts child may
//! use the network, start processes and read the whole filesystem, but it may only write to the
//! paths its run needs. Linux wraps the child in `bwrap`, macOS in `sandbox-exec`; anywhere else
//! the sandbox is unavailable. `auto` then runs the child unsandboxed with a warning, `required`
//! refuses to start it.
use std::path::{Path, PathBuf};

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
}

/// The machine this process runs on.
pub struct SystemSandboxHost;

impl SandboxHost for SystemSandboxHost {
    fn os(&self) -> &str {
        std::env::consts::OS
    }

    fn which(&self, program: &str) -> Option<PathBuf> {
        let path = std::env::var_os("PATH")?;
        std::env::split_paths(&path)
            .map(|dir| dir.join(program))
            .find(|candidate| candidate.is_file())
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

impl SandboxPlan {
    /// Whether the child runs inside a sandbox.
    pub fn sandboxed(&self) -> bool {
        matches!(self, Self::Wrapped { .. })
    }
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

fn macos_profile(writable: &[PathBuf]) -> String {
    let mut profile = String::from(
        "(version 1)\n(allow default)\n(deny file-write*)\n\
         (allow file-write* (literal \"/dev/null\") (literal \"/dev/tty\") (literal \"/dev/dtracehelper\"))\n",
    );
    for path in writable {
        let quoted = path
            .to_string_lossy()
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        profile.push_str(&format!("(allow file-write* (subpath \"{quoted}\"))\n"));
    }
    profile
}

/// Decide how to start a child that may write only to `writable` (plus a private temp directory
/// created under `temp_parent`). Every writable path must already exist.
pub fn plan(
    mode: SandboxMode,
    host: &dyn SandboxHost,
    writable: &[PathBuf],
    temp_parent: &Path,
) -> SandboxPlan {
    if mode == SandboxMode::Off {
        return SandboxPlan::Plain;
    }
    if let Some(missing) = writable.iter().find(|path| !path.exists()) {
        return unavailable(
            mode,
            format!("{} cannot be granted to the child", missing.display()),
        );
    }
    let temp = temp_parent.join("tmp");
    if let Err(error) = std::fs::create_dir_all(&temp) {
        return unavailable(mode, format!("{}: {error}", temp.display()));
    }
    let mut granted: Vec<PathBuf> = writable.to_vec();
    granted.push(temp.clone());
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
            for path in &granted {
                let path = path.to_string_lossy().into_owned();
                prefix.extend(["--bind".to_owned(), path.clone(), path]);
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
                    macos_profile(&granted),
                ],
                temp,
            }
        }
        other => unavailable(mode, format!("no sandbox is available on {other}")),
    }
}

/// The agent lock files a facts child refreshes auth through.
pub fn agent_lock_files() -> Vec<PathBuf> {
    let agent = crate::identity_layout::home_directory()
        .join(".omo")
        .join("agent");
    ["settings.json.lock", "auth.json.lock"]
        .iter()
        .map(|name| agent.join(name))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Host {
        os: &'static str,
        programs: Vec<&'static str>,
        works: bool,
    }

    impl SandboxHost for Host {
        fn os(&self) -> &str {
            self.os
        }

        fn which(&self, program: &str) -> Option<PathBuf> {
            self.programs
                .contains(&program)
                .then(|| PathBuf::from("/usr/bin").join(program))
        }

        fn runs(&self, _argv: &[String]) -> bool {
            self.works
        }
    }

    #[test]
    fn off_starts_the_child_plainly() {
        let dir = tempfile::tempdir().expect("dir");
        let host = Host {
            os: "linux",
            programs: vec!["bwrap"],
            works: true,
        };
        assert_eq!(
            plan(SandboxMode::Off, &host, &[], dir.path()),
            SandboxPlan::Plain
        );
    }

    #[test]
    fn required_without_bwrap_refuses_and_auto_warns() {
        let dir = tempfile::tempdir().expect("dir");
        let host = Host {
            os: "linux",
            programs: Vec::new(),
            works: true,
        };
        let required = plan(SandboxMode::Required, &host, &[], dir.path());
        assert!(
            matches!(&required, SandboxPlan::Refused { reason } if reason.starts_with(UNAVAILABLE_REASON)),
            "{required:?}"
        );
        let auto = plan(SandboxMode::Auto, &host, &[], dir.path());
        assert!(
            matches!(&auto, SandboxPlan::Unsandboxed { warning } if warning.contains("bwrap")),
            "{auto:?}"
        );
    }

    #[test]
    fn a_sandbox_program_that_cannot_run_is_unavailable() {
        let dir = tempfile::tempdir().expect("dir");
        let host = Host {
            os: "linux",
            programs: vec!["bwrap"],
            works: false,
        };
        let required = plan(SandboxMode::Required, &host, &[], dir.path());
        assert!(
            matches!(&required, SandboxPlan::Refused { reason } if reason.contains("cannot create a sandbox")),
            "{required:?}"
        );
        let auto = plan(SandboxMode::Auto, &host, &[], dir.path());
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
        let host = Host {
            os: "linux",
            programs: vec!["bwrap"],
            works: true,
        };
        let SandboxPlan::Wrapped { prefix, temp } = plan(
            SandboxMode::Auto,
            &host,
            std::slice::from_ref(&worktree),
            dir.path(),
        ) else {
            panic!("expected a wrapper");
        };
        assert_eq!(prefix[0], "/usr/bin/bwrap");
        assert_eq!(&prefix[1..4], ["--ro-bind", "/", "/"]);
        let worktree = worktree.to_string_lossy().into_owned();
        assert!(
            prefix
                .windows(3)
                .any(|w| w[0] == "--bind" && w[1] == worktree)
        );
        let temp_text = temp.to_string_lossy().into_owned();
        assert!(
            prefix
                .windows(3)
                .any(|w| w[0] == "--bind" && w[1] == temp_text)
        );
        assert!(!prefix.iter().any(|arg| arg == "--unshare-net"));
        assert!(temp.is_dir());
    }

    #[test]
    fn a_missing_lock_path_makes_the_sandbox_unavailable() {
        let dir = tempfile::tempdir().expect("dir");
        let host = Host {
            os: "linux",
            programs: vec!["bwrap"],
            works: true,
        };
        let missing = dir.path().join("auth.json.lock");
        assert!(matches!(
            plan(SandboxMode::Required, &host, &[missing], dir.path()),
            SandboxPlan::Refused { .. }
        ));
    }

    #[test]
    fn other_platforms_have_no_sandbox() {
        let dir = tempfile::tempdir().expect("dir");
        let host = Host {
            os: "windows",
            programs: Vec::new(),
            works: true,
        };
        assert!(matches!(
            plan(SandboxMode::Auto, &host, &[], dir.path()),
            SandboxPlan::Unsandboxed { .. }
        ));
    }

    #[test]
    fn macos_allows_writes_only_under_the_granted_paths() {
        let dir = tempfile::tempdir().expect("dir");
        let host = Host {
            os: "macos",
            programs: vec!["sandbox-exec"],
            works: true,
        };
        let SandboxPlan::Wrapped { prefix, .. } = plan(
            SandboxMode::Required,
            &host,
            &[dir.path().to_path_buf()],
            dir.path(),
        ) else {
            panic!("expected a wrapper");
        };
        assert_eq!(prefix[1], "-p");
        assert!(prefix[2].contains("(deny file-write*)"));
        assert!(prefix[2].contains(&format!("(subpath \"{}\")", dir.path().display())));
    }

    /// Runs only where `bwrap` can actually create a sandbox; elsewhere it reports itself as
    /// skipped by the environment.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_bwrap_child_cannot_write_outside_its_grants() {
        let Some(bwrap) = SystemSandboxHost.which("bwrap") else {
            eprintln!("skipped-by-environment: bwrap is not on PATH");
            return;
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
            return;
        }
        let granted = tempfile::tempdir().expect("granted");
        let outside = tempfile::tempdir().expect("outside");
        let SandboxPlan::Wrapped { prefix, .. } = plan(
            SandboxMode::Required,
            &SystemSandboxHost,
            &[granted.path().to_path_buf()],
            granted.path(),
        ) else {
            panic!("expected a wrapper");
        };
        let run = |target: &Path| {
            std::process::Command::new(&prefix[0])
                .args(&prefix[1..])
                .arg("/bin/sh")
                .arg("-c")
                .arg(format!("echo x > '{}'", target.display()))
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        };
        assert!(run(&granted.path().join("inside.txt")));
        assert!(!run(&outside.path().join("escape.txt")));
        assert!(!outside.path().join("escape.txt").exists());
    }
}
