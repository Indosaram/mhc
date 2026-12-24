//! Port of the core of `permission-system/path-identity.ts`, `identity-decision.ts` and `rule-identity-cache.ts`
//! (senpi#4391): a path rule also decides by the file a call opens, whatever spelling the call used.
//!
//! DIVERGENCE: the canonical forms are read in the calling thread and kept for one decision. Upstream's resolver
//! worker, its timeouts, breaker and mount rewrite, and its RPC status are not ported. An allow rule that begins with
//! a wildcard reads a path below the working directory relative to it, so the directory's own name grants nothing.

use crate::{
    external_dir::lexical_resolve,
    external_pattern::is_missing,
    types::{Action, Rule},
    wildcard,
};
use maho_core::session_file_identity::path_identity;
use std::{
    cell::RefCell,
    collections::HashMap,
    io,
    path::{Component, Path, PathBuf},
};
use unicode_normalization::UnicodeNormalization;

/// The absolute paths a call opens, each with the request pattern it was written as.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutedPaths {
    /// The folder relative rules are anchored at.
    pub cwd: PathBuf,
    pub opened: Vec<(String, PathBuf)>,
}

/// The one spelling every name of a file resolves to. Separators are `/`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CanonicalPath {
    path: String,
    /// Two spellings that differ in case name one file on this volume.
    folds_case: bool,
}

/// What Windows opens for one written name: trailing dots and spaces are dropped, and `:stream` is a part of the file.
pub fn windows_file_name(name: &str) -> &str {
    let file = name
        .split(':')
        .next()
        .unwrap_or(name)
        .trim_end_matches(['.', ' ']);
    if file.is_empty() { name } else { file }
}

/// `path` with every name written the way the system opens it.
pub(crate) fn opened_names(path: PathBuf) -> PathBuf {
    if !cfg!(windows) {
        return path;
    }
    path.components()
        .map(|component| match component {
            Component::Normal(name) => {
                PathBuf::from(windows_file_name(&name.to_string_lossy()).to_owned())
            }
            other => PathBuf::from(other.as_os_str()),
        })
        .collect()
}

/// Lowercase per character, only where that is exactly one character (U+0130 stays).
pub(crate) fn fold_case(text: &str) -> String {
    text.chars()
        .map(|ch| {
            let mut lower = ch.to_lowercase();
            match (lower.next(), lower.next()) {
                (Some(lower), None) => lower,
                _ => ch,
            }
        })
        .collect()
}

/// macOS stores and compares names in one Unicode form whatever form was typed.
fn normal_form(text: &str) -> String {
    if cfg!(target_os = "macos") {
        text.nfc().collect()
    } else {
        text.to_owned()
    }
}

fn comparable(path: &Path) -> String {
    let mut text = normal_form(&path.to_string_lossy());
    if cfg!(windows) {
        text = text.replace('\\', "/");
        // `canonicalize` answers `\\?\C:\x` or `\\?\UNC\server\share\x`.
        if let Some(share) = text.strip_prefix("//?/UNC/") {
            text = format!("//{share}");
        } else if let Some(local) = text.strip_prefix("//?/") {
            text = local.to_owned();
        }
    }
    text.truncate(text.trim_end_matches('/').len());
    text
}

/// Whether the volume of `existing` ignores case, asked with one swapped letter of its own path.
fn volume_folds_case(existing: &Path) -> bool {
    let default = cfg!(any(windows, target_os = "macos"));
    let Ok((volume, _)) = path_identity(existing, false) else {
        return default;
    };
    for probe in existing.ancestors() {
        let (Ok(identity), Some(name)) = (path_identity(probe, false), probe.file_name()) else {
            return default;
        };
        if identity.0 != volume {
            return default;
        }
        let name = name.to_string_lossy();
        if let Some(index) = name.find(|ch: char| ch.is_ascii_alphabetic()) {
            let mut swapped = name.into_owned();
            let letter = &mut swapped[index..=index];
            if letter.chars().all(|ch| ch.is_ascii_lowercase()) {
                letter.make_ascii_uppercase();
            } else {
                letter.make_ascii_lowercase();
            }
            return path_identity(&probe.with_file_name(swapped), false)
                .is_ok_and(|variant| variant == identity);
        }
    }
    default
}

/// The canonical form of the absolute path `opened`: links followed, a missing tail kept as written.
pub fn canonical_path(opened: &Path) -> io::Result<CanonicalPath> {
    // The walk also follows a dangling link; the system then spells the existing part (case, short names).
    let physical =
        maho_tools::path_utils::realpath_without_open_strict(&opened_names(opened.to_path_buf()))?;
    for ancestor in physical.ancestors() {
        match std::fs::canonicalize(ancestor) {
            Ok(real) => {
                let folds_case = volume_folds_case(&real);
                let tail = physical.strip_prefix(ancestor).map_err(io::Error::other)?;
                let path = comparable(&real.join(tail));
                return Ok(CanonicalPath { path, folds_case });
            }
            Err(error) if is_missing(&error) => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::from(io::ErrorKind::NotFound))
}

/// What is left of `value` below `folder`: empty for the folder itself, else starting with `/`.
fn below<'a>(value: &'a str, folder: &str) -> Option<&'a str> {
    value
        .strip_prefix(folder)
        .filter(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// A rule pattern as the canonical form of its literal folder and the glob below it.
#[derive(Clone, Debug)]
struct RuleForm {
    /// `None` when the pattern begins with a wildcard and names no folder.
    folder: Option<String>,
    glob: String,
}

fn rule_form(pattern: &str, cwd: &Path) -> RuleForm {
    let mut pattern = maho_tools::path_utils::native_shell_path(pattern).into_owned();
    if cfg!(windows) {
        pattern = pattern.replace('\\', "/");
    }
    let (literal, glob) = match pattern.find(['*', '?']) {
        None => (pattern.as_str(), String::new()),
        Some(0) if pattern.starts_with('*') => {
            return RuleForm {
                folder: None,
                glob: normal_form(&pattern),
            };
        }
        Some(wildcard) => match pattern[..wildcard].rfind('/') {
            Some(boundary) => (&pattern[..=boundary], normal_form(&pattern[boundary..])),
            None => ("", format!("/{}", normal_form(&pattern))),
        },
    };
    let folder = opened_names(lexical_resolve(cwd, Path::new(literal)));
    RuleForm {
        // A folder that cannot be resolved still governs the spelling it was written in.
        folder: Some(
            canonical_path(&folder).map_or_else(|_| comparable(&folder), |form| form.path),
        ),
        glob,
    }
}

/// Whether `pattern` names some files and not all of them: a folder that is no root, or a part of the names.
pub(crate) fn names_some_files(pattern: &str, cwd: &Path) -> bool {
    if pattern.starts_with(['*', '?']) {
        return pattern.contains(char::is_alphanumeric);
    }
    // The canonical root is empty, or the bare drive on Windows.
    rule_form(pattern, cwd)
        .folder
        .is_some_and(|folder| folder.contains('/'))
}

/// The path rules of one decision, by the files they name.
pub struct RuleIdentities<'a> {
    cwd: &'a Path,
    canonical_cwd: Option<String>,
    forms: RefCell<HashMap<String, RuleForm>>,
}

impl<'a> RuleIdentities<'a> {
    pub fn new(cwd: &'a Path) -> Self {
        Self {
            cwd,
            canonical_cwd: canonical_path(cwd).ok().map(|form| form.path),
            forms: RefCell::default(),
        }
    }

    /// Whether `rule` governs `target`. The volume of the target decides whether case matters.
    pub fn covers(&self, rule: &Rule, target: &CanonicalPath) -> bool {
        if rule.pattern == "*" {
            // The text match decides it.
            return false;
        }
        let form = self
            .forms
            .borrow_mut()
            .entry(rule.pattern.clone())
            .or_insert_with(|| rule_form(&rule.pattern, self.cwd))
            .clone();
        let fold = |text: &str| {
            if target.folds_case {
                fold_case(text)
            } else {
                text.to_owned()
            }
        };
        let (value, glob) = (fold(&target.path), fold(&form.glob));
        let Some(folder) = form.folder else {
            let relative = (rule.action == Action::Allow)
                .then_some(self.canonical_cwd.as_deref())
                .flatten()
                .and_then(|cwd| below(&value, &fold(cwd)))
                .map(|rest| rest.trim_start_matches('/'));
            return wildcard::matches(relative.unwrap_or(&value), &glob);
        };
        below(&value, &fold(&folder)).is_some_and(|rest| {
            if glob.is_empty() {
                rest.is_empty()
            } else {
                wildcard::matches(rest, &glob)
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_windows_name_is_read_without_its_ignored_ending() {
        for (written, opened) in [
            ("auth.json", "auth.json"),
            ("auth.json.", "auth.json"),
            ("auth.json . ", "auth.json"),
            ("auth.json::$DATA", "auth.json"),
            ("auth.json:other", "auth.json"),
            ("a b", "a b"),
            ("...", "..."),
        ] {
            assert_eq!(windows_file_name(written), opened, "{written:?}");
        }
    }

    #[test]
    fn case_folds_one_character_at_a_time() {
        assert_eq!(fold_case("Secret/\u{c9}T\u{c9}"), "secret/\u{e9}t\u{e9}");
        assert_eq!(fold_case("\u{130}"), "\u{130}");
    }
}
