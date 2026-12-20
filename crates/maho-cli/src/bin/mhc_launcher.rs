//! Stable `mhc` launcher. It lives at the install root, reads `current.json` and hands over to the
//! payload at `versions/<current>/mhc`. Normal updates never replace it.
//!
//! macOS: the launcher does not exec the payload. It stays the running process as the payload's
//! parent, waits for it and returns its exit code. The payload is a plain child: it is not
//! disclaimed (`responsibility_spawnattrs_setdisclaim`), so the launcher does not change who macOS
//! holds responsible for it, and TCC attributes the payload as it would any other process the
//! launcher started, normally to the terminal app `mhc` was run from. A launcher that disclaims
//! itself once, so that it becomes the responsible process for the payload it spawns, is a
//! possible follow-up; it needs a test against real TCC before it is built.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;

const REINSTALL: &str = "reinstall mhc using the release installer";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Pointer {
    schema_version: u32,
    current: String,
}

fn valid_version(version: &str) -> bool {
    !version.is_empty()
        && version.len() <= 128
        && !version.starts_with('.')
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-'))
}

fn install_root() -> Result<PathBuf, String> {
    let executable = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map_err(|error| format!("cannot locate launcher: {error}"))?;
    executable
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "launcher has no parent directory".to_owned())
}

fn payload(root: &Path) -> Result<PathBuf, String> {
    let pointer_path = root.join("current.json");
    let bytes = std::fs::read(&pointer_path).map_err(|error| {
        format!(
            "cannot read {}: {error}; {REINSTALL}",
            pointer_path.display()
        )
    })?;
    let pointer: Pointer = serde_json::from_slice(&bytes)
        .map_err(|error| format!("invalid {}: {error}; {REINSTALL}", pointer_path.display()))?;
    if pointer.schema_version != 1 || !valid_version(&pointer.current) {
        return Err(format!(
            "unsupported {}; {REINSTALL}",
            pointer_path.display()
        ));
    }
    let target = root
        .join("versions")
        .join(&pointer.current)
        .join(format!("mhc{}", std::env::consts::EXE_SUFFIX));
    if !target.is_file() {
        return Err(format!(
            "mhc {} is missing at {}; {REINSTALL}",
            pointer.current,
            target.display()
        ));
    }
    Ok(target)
}

/// Other Unix systems have no TCC, so the launcher hands its process over to the payload: a
/// running session's image stays the payload it started with across later updates.
#[cfg(all(unix, not(target_os = "macos")))]
fn launch(mut command: Command, target: &Path) -> Result<i32, String> {
    use std::os::unix::process::CommandExt;
    if let Some(argv0) = std::env::args_os().next() {
        command.arg0(argv0);
    }
    Err(format!(
        "cannot execute {}: {}",
        target.display(),
        command.exec()
    ))
}

/// macOS keeps the launcher running as the payload's parent (see the module docs) and returns the
/// payload's exit code; a payload killed by a signal has none and is reported as 1.
#[cfg(all(unix, target_os = "macos"))]
fn launch(mut command: Command, target: &Path) -> Result<i32, String> {
    use std::os::unix::process::CommandExt;

    if let Some(argv0) = std::env::args_os().next() {
        command.arg0(argv0);
    }
    command
        .status()
        .map_err(|error| format!("cannot run {}: {error}", target.display()))
        .map(|status| status.code().unwrap_or(1))
}

#[cfg(test)]
mod launch_tests {
    use super::*;

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn exec_launch_reports_exec_failures() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("missing-payload");
        let command = Command::new(&target);
        let error = launch(command, &target).unwrap_err();
        assert!(
            error.starts_with("cannot execute "),
            "exec failure should surface as an execute error: {error}"
        );
    }

    #[cfg(all(unix, target_os = "macos"))]
    #[test]
    fn spawn_launch_reports_spawn_failures_instead_of_claiming_exec_failed() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("missing-payload");
        let command = Command::new(&target);
        let error = launch(command, &target).unwrap_err();
        assert!(
            error.starts_with("cannot run "),
            "spawn failure should surface as a run error: {error}"
        );
    }

    #[cfg(all(unix, target_os = "macos"))]
    #[test]
    fn spawn_launch_runs_the_payload_as_a_child_and_returns_its_exit_code() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("payload.sh");
        std::fs::write(&target, "#!/bin/sh\nexit 41\n").unwrap();
        let mut perms = std::fs::metadata(&target).unwrap().permissions();
        #[allow(unused_imports)]
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(0o755);
        std::fs::set_permissions(&target, perms).unwrap();
        let code = launch(Command::new(&target), &target).unwrap();
        assert_eq!(code, 41);
    }
}

#[cfg(windows)]
fn launch(mut command: Command, target: &Path) -> Result<i32, String> {
    // The child owns the console: keep Ctrl+C / Ctrl+Break from terminating the launcher first.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let _runtime = runtime.enter();
    // without a console there is no Ctrl+C to forward.
    let _ctrl_c = tokio::signal::windows::ctrl_c().ok();
    let _ctrl_break = tokio::signal::windows::ctrl_break().ok();
    let status = command
        .status()
        .map_err(|error| format!("cannot run {}: {error}", target.display()))?;
    Ok(status.code().unwrap_or(1))
}

fn run() -> Result<i32, String> {
    let root = install_root()?;
    let target = payload(&root)?;
    let mut command = Command::new(&target);
    command
        .args(std::env::args_os().skip(1))
        .env("MHC_INSTALL_ROOT", &root);
    launch(command, &target)
}

fn main() {
    match run() {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            eprintln!("mhc: {error}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_rejects_a_missing_target() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("current.json"),
            serde_json::to_vec(
                &serde_json::json!({"schemaVersion": 1, "current": "9.9.9", "previous": null}),
            )
            .unwrap(),
        )
        .unwrap();
        let error = payload(root.path()).unwrap_err();
        assert!(error.contains("9.9.9"), "{error}");
    }

    #[test]
    fn payload_resolves_each_new_launch_from_current_pointer()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        for version in ["1.0.0", "1.1.0"] {
            let directory = root.path().join("versions").join(version);
            std::fs::create_dir_all(&directory)?;
            std::fs::write(
                directory.join(format!("mhc{}", std::env::consts::EXE_SUFFIX)),
                version,
            )?;
        }
        let publish = |version: &str| -> Result<(), Box<dyn std::error::Error>> {
            std::fs::write(
                root.path().join("current.json"),
                serde_json::to_vec(
                    &serde_json::json!({"schemaVersion": 1, "current": version, "previous": null}),
                )?,
            )?;
            Ok(())
        };
        publish("1.0.0")?;
        let first = payload(root.path())?;
        let second = payload(root.path())?;
        publish("1.1.0")?;
        let third = payload(root.path())?;
        assert_eq!(first, second);
        assert_ne!(first, third);
        assert_eq!(std::fs::read(first)?, b"1.0.0");
        assert_eq!(std::fs::read(third)?, b"1.1.0");
        Ok(())
    }

    #[test]
    fn refuses_invalid_missing_or_unsupported_pointer() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        assert!(payload(root.path()).is_err());
        for body in [
            "not json",
            r#"{"schemaVersion":2,"current":"1.0.0"}"#,
            r#"{"schemaVersion":1,"current":"../outside"}"#,
            r#"{"schemaVersion":1,"current":"1.0.0"}"#,
        ] {
            std::fs::write(root.path().join("current.json"), body)?;
            assert!(payload(root.path()).is_err(), "{body}");
        }
        Ok(())
    }
}
