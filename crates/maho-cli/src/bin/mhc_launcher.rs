//! Stable `mhc` launcher. It lives at the install root, reads `current.json` and hands over to the
//! payload at `versions/<current>/mhc`. Normal updates never replace it.
//!
//! macOS: TCC charges a process's permission requests to its responsible process, which a child
//! inherits from its parent. Left alone, that is whatever started `mhc`: the terminal app, or a
//! bundle-less helper such as the one a remote session runs under, whose grants tccd cannot match.
//! So the launcher first makes itself responsible: it restarts its own executable with the disclaim spawn attribute (`responsibility_spawnattrs_setdisclaim`, see
//! `responsibility` module), waits for that copy and returns its exit code. The copy, now responsible
//! for itself, does not exec the payload: it stays the running process as the payload's parent,
//! waits for it and returns its exit code. The payload is a plain child and inherits the
//! launcher as its responsible process, so tccd charges the stable launcher at the install root,
//! which normal updates never replace, rather than `versions/<v>/mhc`, whose path changes every
//! release. A grant given to `mhc` therefore survives updates.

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
    command.env_remove(responsibility::DISCLAIMED);
    command
        .status()
        .map_err(|error| format!("cannot run {}: {error}", target.display()))
        .map(|status| status.code().unwrap_or(1))
}

/// Makes the launcher the responsible process of the payload it starts (see the module docs).
///
/// The disclaim call is private libSystem API (LLDB and Chromium use it for the same reason), so it
/// is resolved with `dlsym`: when it is missing the launcher carries on undisclaimed.
#[cfg(all(unix, target_os = "macos"))]
mod responsibility {
    use std::ffi::{CStr, CString, OsStr, OsString};
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::process::ExitStatusExt;
    use std::path::Path;
    use std::process::ExitStatus;

    /// Set in the environment of the launcher copy started disclaimed, so that it does not restart
    /// itself again; the copy removes it from the payload's environment.
    pub(super) const DISCLAIMED: &str = "MHC_LAUNCHER_DISCLAIMED";

    /// `responsibility_spawnattrs_setdisclaim`: makes the spawned process its own responsible
    /// process. Returns 0 on success.
    type SetDisclaim =
        unsafe extern "C" fn(*mut libc::posix_spawnattr_t, libc::c_int) -> libc::c_int;

    fn lookup(name: &CStr) -> Option<*mut libc::c_void> {
        // SAFETY: `dlsym` only reads the NUL-terminated symbol name.
        #[allow(unsafe_code)]
        let symbol = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
        (!symbol.is_null()).then_some(symbol)
    }

    fn set_disclaim() -> Option<SetDisclaim> {
        let symbol = lookup(c"responsibility_spawnattrs_setdisclaim")?;
        // SAFETY: libSystem exports this symbol with the `SetDisclaim` signature.
        #[allow(unsafe_code)]
        Some(unsafe { std::mem::transmute::<*mut libc::c_void, SetDisclaim>(symbol) })
    }

    /// Restarts the launcher as its own responsible process and returns that copy's exit code, or
    /// `None` when this process should start the payload itself: it is the restarted copy, or
    /// libSystem lacks the disclaim call.
    ///
    /// There is no check for a launcher that is already responsible for itself:
    /// `responsibility_get_pid_responsible_for_pid` answers with the caller's own pid both then and
    /// when no responsible process was ever set, while tccd still charges an ancestor (measured
    /// under a remote-session daemon), so the launcher always restarts once.
    pub(super) fn restart_disclaimed() -> Option<Result<i32, String>> {
        if std::env::var_os(DISCLAIMED).is_some() {
            return None;
        }
        let executable = match std::env::current_exe() {
            Ok(executable) => executable,
            Err(error) => return Some(Err(format!("cannot locate launcher: {error}"))),
        };
        let argv: Vec<OsString> = std::env::args_os().collect();
        let result = run_disclaimed(&executable, &argv)?;
        Some(result.map_err(|error| {
            format!(
                "cannot restart {} as its own responsible process: {error}",
                executable.display()
            )
        }))
    }

    /// Runs `executable` with `argv` (argv[0] included), this process's environment plus
    /// [`DISCLAIMED`], working directory, stdio and signal mask, as its own responsible process,
    /// waits for it and returns its exit code; a process killed by a signal is reported as 1.
    /// `None` when libSystem lacks the disclaim call.
    pub(super) fn run_disclaimed(executable: &Path, argv: &[OsString]) -> Option<io::Result<i32>> {
        let set_disclaim = set_disclaim()?;
        Some(spawn(executable, argv, set_disclaim).and_then(wait))
    }

    /// A `posix_spawnattr_t` that is destroyed when dropped.
    struct SpawnAttr(libc::posix_spawnattr_t);

    impl SpawnAttr {
        fn new() -> io::Result<Self> {
            let mut raw: libc::posix_spawnattr_t = std::ptr::null_mut();
            // SAFETY: `raw` is a valid out-pointer; on success the call stores the attribute
            // object in it, and `Drop` destroys that object.
            #[allow(unsafe_code)]
            let status = unsafe { libc::posix_spawnattr_init(&mut raw) };
            errno_result(status)?;
            Ok(Self(raw))
        }
    }

    impl Drop for SpawnAttr {
        fn drop(&mut self) {
            // SAFETY: `self.0` came from a successful `posix_spawnattr_init` and is destroyed only
            // here, after `posix_spawn` has returned.
            #[allow(unsafe_code)]
            let _ = unsafe { libc::posix_spawnattr_destroy(&mut self.0) };
        }
    }

    fn spawn(
        executable: &Path,
        argv: &[OsString],
        set_disclaim: SetDisclaim,
    ) -> io::Result<libc::pid_t> {
        let path = c_string(executable.as_os_str())?;
        let argv = argv
            .iter()
            .map(|argument| c_string(argument))
            .collect::<io::Result<Vec<_>>>()?;
        let envp = std::env::vars_os()
            .filter(|(name, _)| name != DISCLAIMED)
            .chain(std::iter::once((DISCLAIMED.into(), "1".into())))
            .map(|(mut entry, value)| {
                entry.push("=");
                entry.push(value);
                c_string(&entry)
            })
            .collect::<io::Result<Vec<_>>>()?;
        let argv_ptrs = null_terminated(&argv);
        let envp_ptrs = null_terminated(&envp);

        let mut attr = SpawnAttr::new()?;
        // SAFETY: `attr.0` is an initialized attribute object that the call only sets a flag in.
        #[allow(unsafe_code)]
        let disclaimed = unsafe { set_disclaim(&mut attr.0, 1) };
        errno_result(disclaimed)?;
        let mut pid: libc::pid_t = 0;
        // SAFETY: `path`, `argv` and `envp` own the strings the pointers reference and outlive the
        // call; both pointer arrays end in NULL; `attr` is an initialized attribute object; `pid`
        // is a valid out-pointer; a null file-actions pointer means no file actions.
        #[allow(unsafe_code)]
        let status = unsafe {
            libc::posix_spawn(
                &mut pid,
                path.as_ptr(),
                std::ptr::null(),
                &attr.0,
                argv_ptrs.as_ptr(),
                envp_ptrs.as_ptr(),
            )
        };
        errno_result(status)?;
        Ok(pid)
    }

    /// Waits for `pid` to terminate, retrying when a signal interrupts the wait.
    fn wait(pid: libc::pid_t) -> io::Result<i32> {
        let mut status: libc::c_int = 0;
        loop {
            // SAFETY: `status` is a live c_int that the kernel fills in; `pid` is this process's
            // child.
            #[allow(unsafe_code)]
            let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
            if waited != -1 {
                return Ok(ExitStatus::from_raw(status).code().unwrap_or(1));
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    fn c_string(value: &OsStr) -> io::Result<CString> {
        CString::new(value.as_bytes()).map_err(io::Error::from)
    }

    /// Turns the errno-style status the spawn calls return into a result.
    fn errno_result(status: libc::c_int) -> io::Result<()> {
        if status == 0 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(status))
        }
    }

    /// The NULL-terminated pointer array `posix_spawn` takes for argv and envp.
    fn null_terminated(strings: &[CString]) -> Vec<*mut libc::c_char> {
        strings
            .iter()
            .map(|string| string.as_ptr().cast_mut())
            .chain(std::iter::once(std::ptr::null_mut()))
            .collect()
    }
}

#[cfg(all(test, unix))]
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

    /// A stand-in for the restarted launcher copy. It writes its pid, its responsible pid, its argv
    /// and environment, and the responsible pid of a plain child it starts (the stand-in for the
    /// payload) to the file named by argv[1] as NUL-terminated `name=value` fields.
    #[cfg(all(unix, target_os = "macos"))]
    const PROBE_C: &str = r#"
#include <limits.h>
#include <mach-o/dyld.h>
#include <spawn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

extern char **environ;
extern int responsibility_get_pid_responsible_for_pid(int);

static void field(FILE *out, const char *name, const char *value) {
    fprintf(out, "%s=%s%c", name, value, 0);
}

static void pid_field(FILE *out, const char *name, int pid) {
    char text[16];
    snprintf(text, sizeof text, "%d", pid);
    field(out, name, text);
}

int main(int argc, char **argv) {
    int payload = argc > 2 && strcmp(argv[1], "--payload") == 0;
    const char *report = argc > 1 ? argv[payload ? 2 : 1] : NULL;
    FILE *out = report ? fopen(report, payload ? "a" : "w") : NULL;
    if (!out) return 70;
    int self = getpid();
    int responsible = responsibility_get_pid_responsible_for_pid(self);
    if (payload) {
        pid_field(out, "payload_responsible", responsible);
        return fclose(out) == 0 ? 0 : 71;
    }
    pid_field(out, "self", self);
    pid_field(out, "responsible", responsible);
    for (int i = 0; i < argc; i++) field(out, "argv", argv[i]);
    for (char **entry = environ; *entry; entry++) field(out, "env", *entry);
    if (fclose(out) != 0) return 71;

    char exe[PATH_MAX];
    uint32_t size = sizeof exe;
    char *args[] = {exe, "--payload", (char *)report, NULL};
    pid_t pid;
    int status;
    if (_NSGetExecutablePath(exe, &size) != 0) return 72;
    if (posix_spawn(&pid, exe, NULL, NULL, args, environ) != 0) return 73;
    if (waitpid(pid, &status, 0) != pid) return 74;
    return WIFEXITED(status) && WEXITSTATUS(status) == 0 ? 0 : 75;
}
"#;

    #[cfg(all(unix, target_os = "macos"))]
    #[test]
    fn the_restarted_launcher_is_responsible_for_itself_and_for_the_payload_it_starts() {
        // Without the disclaim the probe inherits the test runner's responsible process: then it is
        // not its own, and neither is the payload's. When the runner has none (every process names
        // itself), the first assertion holds anyway and the payload's answer tells the two apart.
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("probe.c");
        std::fs::write(&source, PROBE_C).unwrap();
        let probe = dir.path().join("probe");
        let compiled = Command::new("cc")
            .arg(&source)
            .arg("-o")
            .arg(&probe)
            .status()
            .unwrap();
        assert!(compiled.success());
        let report = dir.path().join("report");
        let argv = [
            std::ffi::OsString::from("mhc"),
            report.clone().into_os_string(),
            std::ffi::OsString::from("second arg"),
        ];
        let code = responsibility::run_disclaimed(&probe, &argv)
            .expect("libSystem has responsibility_spawnattrs_setdisclaim");
        assert_eq!(code.unwrap(), 0);
        let fields: Vec<String> = std::fs::read(&report)
            .unwrap()
            .split(|byte| *byte == 0)
            .filter(|field| !field.is_empty())
            .map(|field| String::from_utf8_lossy(field).into_owned())
            .collect();
        let field = |name: &str| -> Vec<&str> {
            fields
                .iter()
                .filter_map(|line| line.strip_prefix(name)?.strip_prefix('='))
                .collect()
        };
        let own = field("self");
        assert_eq!(own.len(), 1, "{fields:?}");
        assert_eq!(
            field("responsible"),
            own,
            "the copy is not its own responsible process"
        );
        assert_eq!(
            field("payload_responsible"),
            own,
            "the payload does not inherit the copy as its responsible process"
        );
        let report = report.to_string_lossy();
        assert_eq!(field("argv"), ["mhc", report.as_ref(), "second arg"]);
        let environment = field("env");
        assert!(
            environment.contains(&"MHC_LAUNCHER_DISCLAIMED=1"),
            "{environment:?}"
        );
        for (name, value) in
            std::env::vars_os().filter(|(name, _)| name != "MHC_LAUNCHER_DISCLAIMED")
        {
            let entry = format!("{}={}", name.to_string_lossy(), value.to_string_lossy());
            assert!(
                environment.contains(&entry.as_str()),
                "inherited {entry} is missing from {environment:?}"
            );
        }
    }

    #[cfg(all(unix, target_os = "macos"))]
    #[test]
    fn the_restarted_launcher_reports_the_copys_exit_code() {
        let argv = ["sh", "-c", "exit 41"].map(std::ffi::OsString::from);
        let code = responsibility::run_disclaimed(Path::new("/bin/sh"), &argv)
            .expect("libSystem has responsibility_spawnattrs_setdisclaim");
        assert_eq!(code.unwrap(), 41);
        let missing = responsibility::run_disclaimed(Path::new("/nonexistent/mhc"), &argv)
            .expect("libSystem has responsibility_spawnattrs_setdisclaim");
        assert!(missing.is_err());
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
    // The payload gets inheritable duplicates of the standard handles. Left inheritable, the launcher's
    // own would reach it as well, unknown to it, and through it every process it starts.
    if let Err(error) = maho_process_env::std_handles::make_std_handles_private() {
        use std::io::Write;
        let _ = writeln!(
            std::io::stderr(),
            "Warning: could not keep stdio private from child processes: {error}"
        );
    }
    let status = command
        .status()
        .map_err(|error| format!("cannot run {}: {error}", target.display()))?;
    Ok(status.code().unwrap_or(1))
}

fn run() -> Result<i32, String> {
    #[cfg(all(unix, target_os = "macos"))]
    if let Some(restarted) = responsibility::restart_disclaimed() {
        return restarted;
    }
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
