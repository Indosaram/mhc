//! Lexical path helpers mirroring `node:path` semantics used by the package.

use std::path::{Component, Path, PathBuf};

/// Lexically resolve `path` against `base`, collapsing `.` and `..` without
/// touching the filesystem (the port of `path.resolve`).
pub fn resolve_from(base: &Path, path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    };
    normalize(&joined)
}

/// Collapse `.`/`..` components. `..` at the root is dropped, never escaping it.
pub fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else if let Some(rest) = s.strip_prefix("//?/UNC/") {
        PathBuf::from(format!("//{rest}"))
    } else if let Some(rest) = s.strip_prefix("//?/") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                // `pop` succeeds on a trailing `..`, which would cancel leading parents in pairs
                // and let "/.." escape the root the doc comment promises to hold.
                match out.components().next_back() {
                    Some(Component::RootDir | Component::Prefix(_)) => {}
                    Some(Component::ParentDir) => out.push(".."),
                    Some(_) => {
                        out.pop();
                    }
                    None => out.push(".."),
                }
            }
            Component::Normal(segment) => out.push(segment),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

/// Convert an absolute or relative path to the forward-slash form git reports.
pub fn to_git_path(path: &Path) -> String {
    let stripped = strip_verbatim_prefix(path);
    let mut out = String::new();
    for component in stripped.components() {
        match component {
            Component::Prefix(prefix) => {
                out.push_str(&prefix.as_os_str().to_string_lossy());
            }
            Component::RootDir => out.push('/'),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.is_empty() && !out.ends_with('/') {
                    out.push('/');
                }
                out.push_str("..");
            }
            Component::Normal(segment) => {
                if !out.is_empty() && !out.ends_with('/') {
                    out.push('/');
                }
                out.push_str(&segment.to_string_lossy());
            }
        }
    }
    out
}

/// The final path segment, or the empty string for the filesystem root.
pub fn base_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}
