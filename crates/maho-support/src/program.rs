//! Program lookup with the platform's rules, against an explicit environment and directory.
//!
//! `std::process::Command` finds only `.exe` files by bare name on Windows, so npm-style
//! `.cmd` programs need their full path. Given that path, `Command` starts `cmd.exe` and quotes
//! the arguments itself: pass them with `Command::args` and add no quoting.

use crate::normalize_lexically;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// The extensions Windows can start as a process, in the default `PATHEXT` order.
const SPAWNABLE_EXTENSIONS: [&str; 4] = [".com", ".exe", ".bat", ".cmd"];

/// Where and how to look for a program.
pub struct ProgramSearch<'a> {
    /// The environment the program will get, not necessarily this process's own.
    pub env: &'a dyn Fn(&str) -> Option<OsString>,
    /// The directory the program will start in.
    pub cwd: &'a Path,
    /// Whether Windows rules apply; `cfg!(windows)` outside tests.
    pub windows: bool,
}

/// The file `name` stands for: looked up on `PATH`, or against `cwd` when it contains a separator.
///
/// On Windows only files with an extension that can be started are returned, so neither the
/// extensionless script npm writes next to `npx.cmd` nor a `.ps1`. `cwd` itself is not searched
/// for plain names. `.` and `..` in a name with a separator are resolved without following links.
pub fn find_program(name: &str, search: &ProgramSearch<'_>) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    let extensions = if search.windows {
        path_extensions(search)
    } else {
        Vec::new()
    };
    let resolve = |base: PathBuf| {
        if search.windows {
            find_with_extension(base, &extensions)
        } else {
            Some(base).filter(|path| is_executable_file(path))
        }
    };
    if has_directory(name, search.windows) {
        return resolve(normalize_lexically(&search.cwd.join(name)));
    }
    search_directories(search)
        .into_iter()
        .filter(|dir| !dir.as_os_str().is_empty())
        .find_map(|dir| resolve(search.cwd.join(dir).join(name)))
}

/// The path to spawn: the resolved file on Windows, `name` unchanged on Unix or when not found.
pub fn spawn_program(name: &str, search: &ProgramSearch<'_>) -> OsString {
    if !search.windows {
        return name.into();
    }
    find_program(name, search).map_or_else(|| name.into(), PathBuf::into_os_string)
}

fn has_directory(name: &str, windows: bool) -> bool {
    name.contains('/')
        || (windows && (name.contains('\\') || name.as_bytes().get(1) == Some(&b':')))
}

fn search_directories(search: &ProgramSearch<'_>) -> Vec<PathBuf> {
    if search.windows {
        windows_path_entries(search.env)
    } else {
        (search.env)("PATH")
            .map(|path| std::env::split_paths(&path).collect())
            .unwrap_or_default()
    }
}

/// The `PATH` entries under Windows rules, on every host: any casing of the name, quotes dropped,
/// empty and relative entries kept.
pub fn windows_path_entries(env: &dyn Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
    lookup_ignoring_case("PATH", env)
        .map(|path| split_windows_path(&path.to_string_lossy()))
        .unwrap_or_default()
}

/// Splits on `;` outside quotes and drops the quotes, on every host.
fn split_windows_path(path: &str) -> Vec<PathBuf> {
    let mut quoted = false;
    path.split(|ch: char| {
        quoted ^= ch == '"';
        ch == ';' && !quoted
    })
    .map(|entry| PathBuf::from(entry.replace('"', "")))
    .collect()
}

/// The startable extensions of `PATHEXT` in its order, lowercase; all of them when it names none.
fn path_extensions(search: &ProgramSearch<'_>) -> Vec<String> {
    let configured: Vec<String> = lookup_ignoring_case("PATHEXT", search.env)
        .map(|value| {
            value
                .to_string_lossy()
                .split(';')
                .map(|extension| extension.trim().to_ascii_lowercase())
                .filter(|extension| SPAWNABLE_EXTENSIONS.contains(&extension.as_str()))
                .collect()
        })
        .unwrap_or_default();
    if configured.is_empty() {
        SPAWNABLE_EXTENSIONS.map(String::from).to_vec()
    } else {
        configured
    }
}

/// The first non-empty value under any casing of `name` (given in upper case, which wins).
///
/// The environment is a lookup function that may be backed by a case-sensitive map and cannot be
/// listed, so every casing is asked for; `PATHEXT` has 128.
fn lookup_ignoring_case(name: &str, env: &dyn Fn(&str) -> Option<OsString>) -> Option<OsString> {
    (0..1u32 << name.len()).find_map(|lowercase| {
        let spelling: String = name
            .chars()
            .enumerate()
            .map(|(index, ch)| {
                if (lowercase >> index) & 1 == 1 {
                    ch.to_ascii_lowercase()
                } else {
                    ch
                }
            })
            .collect();
        env(&spelling).filter(|value| !value.is_empty())
    })
}

fn find_with_extension(base: PathBuf, extensions: &[String]) -> Option<PathBuf> {
    if has_spawnable_extension(&base) && base.is_file() {
        return Some(base);
    }
    extensions.iter().find_map(|extension| {
        let mut candidate = base.clone().into_os_string();
        candidate.push(extension);
        Some(PathBuf::from(candidate)).filter(|path| path.is_file())
    })
}

fn has_spawnable_extension(path: &Path) -> bool {
    path.extension().and_then(OsStr::to_str).is_some_and(|own| {
        SPAWNABLE_EXTENSIONS
            .iter()
            .any(|extension| extension[1..].eq_ignore_ascii_case(own))
    })
}

/// Whether `path` is a regular file, on Unix with an execute bit.
pub fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}
