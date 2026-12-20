//! Stable `mhc` launcher. It lives at the install root, reads `current.json` and hands over to the
//! payload at `versions/<current>/mhc`. Normal updates never replace it.
//!
//! macOS TCC identity: the launcher never execs the payload. An exec would re-enter the kernel
//! with the payload's code identity, and every agent the user runs as `mhc` would be re-attributed
//! to the versioned payload under `versions/<v>/mhc`. The payload is re-signed every release, so
//! its designated requirement cannot stay satisfied across reinstalls and each update silently
//! kills the Screen Recording/Accessibility grant the user gave `mhc`. Instead the launcher stays
//! the running process and spawns the payload as a child: the whole subtree keeps the stable
//! launcher's identity, so one TCC grant survives every payload update.
//!
//! The ferryx-remote-helper chain is the same failure from the other side: launchd makes a
//! bundle-less helper the responsible process, tccd resolves its bundle to null, and the
//! permission dialog can never match the row the user granted. The disclaim spawn below keeps
//! the payload off that path by making it responsible to the launcher's stable identity.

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

#[cfg(all(unix, target_os = "macos"))]
fn launch(mut command: Command, target: &Path) -> Result<i32, String> {
    use std::os::unix::process::CommandExt;

    disclaim_children_for_tcc(&mut command);
    if let Some(argv0) = std::env::args_os().next() {
        command.arg0(argv0);
    }
    command
        .status()
        .map_err(|error| format!("cannot run {}: {error}", target.display()))
        .map(|status| status.code().unwrap_or(1))
}

/// Keeps the payload (and every agent it spawns) under the launcher's TCC responsibility.
///
/// The default responsibility chain walks up to the nearest bundle; a bare launcher has none,
/// so tccd would attribute the payload's requests to the launcher *path* and resolve its bundle
/// to null. Disclaiming at this spawn makes the child responsible for itself, and because the
/// child image here is still the launcher's own, responsibility then settles on the launcher's
/// stable code identity instead of the re-signed-per-release payload. LLDB and Chromium use the
/// same spawnattr for the same reason. A best-effort call: kernels without the private symbol
/// keep the legacy attribution rather than fail the launch.
///
/// The spawn attributes must live until the exec completes, so they are heap-allocated, leaked
/// into the child's pre-exec hook, and destroyed there. The leak is bounded: one box per spawn,
/// freed after fork in the child, or dropped here when setting the flag fails.
#[cfg(all(unix, target_os = "macos"))]
fn disclaim_children_for_tcc(command: &mut Command) {
    use std::os::unix::process::CommandExt;

    type PosixSpawnAttr = libc::posix_spawnattr_t;

    #[allow(unsafe_code)]
    unsafe extern "C" {
        fn posix_spawnattr_init(attr: *mut PosixSpawnAttr) -> libc::c_int;
        fn posix_spawnattr_destroy(attr: *mut PosixSpawnAttr) -> libc::c_int;
        fn responsibility_spawnattrs_setdisclaim(
            attr: *mut PosixSpawnAttr,
            disclaim: libc::c_int,
        ) -> libc::c_int;
    }

    // SAFETY: `attr` is a live box whose pointer outlives the spawn; every FFI call is one
    // POSIX/private scalar call with no retained resources. When `setdisclaim` fails the box is
    // destroyed here, so nothing leaks.
    #[allow(unsafe_code)]
    unsafe {
        let attr = Box::into_raw(Box::new(std::mem::MaybeUninit::<PosixSpawnAttr>::uninit()));
        if posix_spawnattr_init(attr.cast()) != 0 {
            drop(Box::from_raw(attr));
            return;
        }
        let mut attr = Box::from_raw(attr.cast::<PosixSpawnAttr>());
        if responsibility_spawnattrs_setdisclaim(&mut *attr, 1) != 0 {
            let _ = posix_spawnattr_destroy(&mut *attr);
            return;
        }
        // `pre_exec` needs a `Send + Sync` closure, which a raw pointer is not; the address crosses
        // as an integer and is turned back into the box only in the child.
        let addr = Box::into_raw(attr) as usize;
        // SAFETY: pre_exec runs in the child after fork, before exec; it only destroys the attr
        // the parent allocated above and always returns Ok so the spawn proceeds. The box is
        // reclaimed and destroyed exactly once, in the child, after the spawn consumed it.
        #[allow(unsafe_code)]
        command.pre_exec(move || {
            let mut attr = Box::from_raw(addr as *mut PosixSpawnAttr);
            let _ = posix_spawnattr_destroy(&mut *attr);
            Ok(())
        });
    }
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

    #[cfg(all(unix, target_os = "macos"))]
    #[test]
    fn disclaimed_child_stays_responsible_to_itself_like_the_stable_launcher() {
        // A disclaimed spawn answers responsibility_get_pid_responsible_for_pid with itself,
        // matching what the stable launcher's own image reports; without the disclaim the answer
        // would be the (bundle-less) parent chain. The probe prints `self=<pid>
        // responsible=<pid>`; the launcher's identity is stable exactly when they match.
        let probe = build_probe();
        let mut command = Command::new(&probe);
        disclaim_children_for_tcc(&mut command);
        let output = command.output().unwrap();
        assert!(output.status.success());
        let stdout = String::from_utf8(output.stdout).unwrap();
        let self_pid = stdout
            .split_whitespace()
            .find_map(|part| part.strip_prefix("self="))
            .unwrap();
        let responsible = stdout
            .split_whitespace()
            .find_map(|part| part.strip_prefix("responsible="))
            .unwrap();
        assert_eq!(self_pid, responsible, "{stdout}");

        fn build_probe() -> std::path::PathBuf {
            let dir =
                std::env::temp_dir().join(format!("mhc-launcher-test-src-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let c = dir.join("probe.c");
            std::fs::write(
                &c,
                "#include <stdio.h>\n#include <unistd.h>\nextern int responsibility_get_pid_responsible_for_pid(int);\nint main(void){ printf(\"self=%d responsible=%d\\n\", getpid(), responsibility_get_pid_responsible_for_pid(getpid())); return 0; }\n",
            )
            .unwrap();
            let probe = dir.join("probe");
            let status = Command::new("cc")
                .arg(&c)
                .arg("-o")
                .arg(&probe)
                .status()
                .unwrap();
            assert!(status.success());
            probe
        }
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
