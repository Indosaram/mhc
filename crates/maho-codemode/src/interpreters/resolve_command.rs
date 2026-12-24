use crate::kernels::shared::subprocess_process::ProcessError;
use maho_support::{ProgramSearch, find_program};
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The session start warns with this, and a cell that cannot start its kernel answers it.
pub const BUN_MISSING: &str = "eval needs Bun, but no Bun that starts was found on PATH. Install it from https://bun.sh, then start mhc again from a new terminal.";

/// `error` from starting `bun` with `env` in `cwd`, or [`BUN_MISSING`] when there is none to start.
pub(crate) fn bun_start_error(
    error: ProcessError,
    env: &HashMap<String, String>,
    cwd: &Path,
) -> ProcessError {
    match error {
        ProcessError::Io(_) if resolve_runtime_path("bun", env, cwd, cfg!(windows)).is_none() => {
            ProcessError::Startup(BUN_MISSING.into())
        }
        other => other,
    }
}

pub fn resolve_command_path(
    command: &str,
    env: &HashMap<String, String>,
    cwd: &Path,
    windows: bool,
) -> Option<PathBuf> {
    find_program(
        command,
        &ProgramSearch {
            env: &|name| env.get(name).map(OsString::from),
            cwd,
            windows,
        },
    )
}

/// [`resolve_command_path`] for a JavaScript runtime. `npm i -g bun` puts only a `bun.cmd` on the
/// Windows PATH; the `bun.exe` it starts is returned instead, so that no `cmd.exe` stands between
/// this process and the runtime.
pub fn resolve_runtime_path(
    command: &str,
    env: &HashMap<String, String>,
    cwd: &Path,
    windows: bool,
) -> Option<PathBuf> {
    let found = resolve_command_path(command, env, cwd, windows)?;
    let is_bun_shim = windows
        && found
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("bun.cmd"));
    if is_bun_shim {
        let mut runtime = found.with_file_name("node_modules");
        runtime.extend(["bun", "bin", "bun.exe"]);
        if runtime.is_file() {
            return Some(runtime);
        }
    }
    Some(found)
}

/// What to spawn for a JavaScript runtime that gets `env` and starts in `cwd`: the resolved file on
/// Windows, the name on Unix (`execvp` looks it up) and when nothing is found.
pub fn runtime_program(
    command: &str,
    env: &HashMap<String, String>,
    cwd: &Path,
    windows: bool,
) -> OsString {
    if !windows {
        return command.into();
    }
    resolve_runtime_path(command, env, cwd, windows)
        .map_or_else(|| command.into(), PathBuf::into_os_string)
}
