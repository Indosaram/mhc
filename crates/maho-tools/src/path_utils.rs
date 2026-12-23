use crate::definition::ToolError;
use crate::file_tool_host::normalize_unicode_spaces;
use crate::fs_error_code::tool_error_from_machine;
use maho_machine_ops::filesystem_answer;
use std::borrow::Cow;
use std::path::{Component, Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

/// The path a tool argument names, still relative to `cwd` when it was written that way. Tools and permission checks
/// both call this, so what is checked is what is opened.
///
/// DIVERGENCE: upstream always turns a Unicode space into an ASCII one. A name that exists with its own Unicode space
/// (a macOS screenshot, an ideographic space) wins here; only such an argument costs an lstat.
pub fn expand_path(path: &str, cwd: &Path) -> PathBuf {
    let converted = normalize_unicode_spaces(path);
    if converted != path {
        let literal = expand_path_with(path, home_variable);
        if std::fs::symlink_metadata(lexical_join(cwd, &literal)).is_ok() {
            return literal;
        }
    }
    expand_path_with(&converted, home_variable)
}

/// The home directory `~` stands for in a path argument.
pub fn home_variable() -> Option<std::ffi::OsString> {
    std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
}

pub fn expand_path_with(path: &str, home: impl FnOnce() -> Option<std::ffi::OsString>) -> PathBuf {
    let expanded = expand_percent_variables(path.strip_prefix('@').unwrap_or(path));
    // Parity with senpi's `normalizePath`: a `/mnt/c/...`, `/cygdrive/c/...` or `/c/...` path pasted
    // from WSL/Git Bash names a Windows drive on Windows, and a `file://` URL is a local path.
    if expanded.starts_with("file://")
        && let Some(local) = file_url_to_path(&expanded)
    {
        return local;
    }
    expand_shell_path(&expanded, home)
}

/// The path a Unix shell spelling names: `~` is `home`, and on Windows `/c/x` and `/tmp/x` are native paths. Every
/// other character is kept, for a caller whose paths carry no `@`, URL or Unicode space notation.
pub fn expand_shell_path(path: &str, home: impl FnOnce() -> Option<std::ffi::OsString>) -> PathBuf {
    let normalized = native_shell_path(path);
    let is_tilde = normalized == "~"
        || normalized.starts_with("~/")
        || (cfg!(windows) && normalized.starts_with("~\\"));
    if is_tilde && let Some(home) = home() {
        let rest = normalized
            .strip_prefix("~/")
            .or_else(|| normalized.strip_prefix("~\\"))
            .unwrap_or("");
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(normalized.as_ref())
}

/// The native spelling of a path or path pattern written for a Unix shell: on Windows `/c/x` is `C:\x` and `/tmp/x`
/// is `%TEMP%\x`; elsewhere the text is already native.
pub fn native_shell_path(path: &str) -> Cow<'_, str> {
    if cfg!(windows) {
        Cow::Owned(normalize_windows_shell_path(path, &std::env::temp_dir()))
    } else {
        Cow::Borrowed(path)
    }
}

/// `normalizeWindowsShellPath`: `/mnt/c/x`, `/cygdrive/d/x` and `/c/x` name `C:\x` / `D:\x`.
/// DIVERGENCE: `/tmp` names the user's temporary directory, where Git Bash mounts it.
fn normalize_windows_shell_path(path: &str, temp_dir: &Path) -> String {
    if !path.starts_with('/') || path.starts_with("//") || path.contains('\\') {
        return path.to_owned();
    }
    if let Some(temporary) = windows_temp_path(path, temp_dir) {
        return temporary;
    }
    let rest = path.strip_prefix('/').unwrap_or(path);
    let rest = rest
        .strip_prefix("mnt/")
        .or_else(|| rest.strip_prefix("cygdrive/"))
        .unwrap_or(rest);
    let Some(drive) = rest.chars().next().filter(|c| c.is_ascii_alphabetic()) else {
        return path.to_owned();
    };
    let suffix = &rest[drive.len_utf8()..];
    if !suffix.is_empty() && !suffix.starts_with('/') {
        return path.to_owned();
    }
    let suffix = suffix
        .strip_prefix('/')
        .unwrap_or(suffix)
        .replace('/', "\\");
    if suffix.is_empty() {
        format!("{}:\\", drive.to_ascii_uppercase())
    } else {
        format!("{}:\\{}", drive.to_ascii_uppercase(), suffix)
    }
}

/// `/tmp` and `/tmp/...` below `temp_dir`; any other path is `None`.
fn windows_temp_path(path: &str, temp_dir: &Path) -> Option<String> {
    let suffix = path.strip_prefix("/tmp")?;
    let temp_dir = temp_dir.to_string_lossy();
    if suffix.is_empty() {
        return Some(temp_dir.into_owned());
    }
    let suffix = suffix.strip_prefix('/')?.replace('/', "\\");
    // `GetTempPath` ends with a separator.
    let temp_dir = temp_dir.trim_end_matches(['/', '\\']);
    Some(format!("{temp_dir}\\{suffix}"))
}

/// The Windows path of a decoded local file URL path: `/C:/x` keeps its drive, `/tmp/x` is the temporary directory and
/// any other rooted path stays on the current drive.
fn windows_file_url_path(decoded: &str, temp_dir: &Path) -> String {
    let without_slash = decoded.strip_prefix('/').unwrap_or(decoded);
    let mut start = without_slash.chars();
    let is_drive = start
        .next()
        .is_some_and(|drive| drive.is_ascii_alphabetic())
        && start.next() == Some(':');
    if is_drive {
        return without_slash.to_owned();
    }
    windows_temp_path(decoded, temp_dir).unwrap_or_else(|| decoded.replace('/', "\\"))
}

/// `fileURLToPath` for a local file URL: `file:///C:/x`, `file:///tmp/a%20b`, `file://localhost/x`.
/// A remote host or a malformed escape is not a local path, so the caller keeps the original text.
fn file_url_to_path(url: &str) -> Option<PathBuf> {
    let rest = url.strip_prefix("file://")?;
    let path = match rest.find('/') {
        Some(0) => rest,
        Some(at) => {
            let host = &rest[..at];
            if !host.eq_ignore_ascii_case("localhost") {
                return None;
            }
            &rest[at..]
        }
        None => return None,
    };
    let bytes = path.as_bytes();
    let well_formed = bytes.iter().enumerate().all(|(index, byte)| {
        *byte != b'%'
            || (bytes.get(index + 1).is_some_and(u8::is_ascii_hexdigit)
                && bytes.get(index + 2).is_some_and(u8::is_ascii_hexdigit))
    });
    if !well_formed {
        return None;
    }
    let decoded = percent_encoding::percent_decode_str(path)
        .decode_utf8()
        .ok()?;
    // A decoded NUL cannot be part of a filesystem path; the OS would silently truncate there.
    if decoded.contains('\0') {
        return None;
    }
    Some(if cfg!(windows) {
        PathBuf::from(windows_file_url_path(&decoded, &std::env::temp_dir()))
    } else {
        PathBuf::from(decoded.as_ref())
    })
}

/// Expand `%NAME%` the way `cmd.exe` does when a path is pasted from Windows Explorer, `set`, or a
/// registry value. Only Windows inherits this spelling, and an unknown name is left untouched so a
/// literal `%` in a file name still resolves.
fn expand_percent_variables(path: &str) -> Cow<'_, str> {
    if !cfg!(windows) {
        return Cow::Borrowed(path);
    }
    expand_percent_variables_with(path, |name| {
        std::env::var_os(name).map(|value| value.to_string_lossy().into_owned())
    })
}

fn expand_percent_variables_with(
    path: &str,
    lookup: impl Fn(&str) -> Option<String>,
) -> Cow<'_, str> {
    if !path.contains('%') {
        return Cow::Borrowed(path);
    }
    let mut expanded = String::with_capacity(path.len());
    let mut rest = path;
    while let Some(start) = rest.find('%') {
        expanded.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%') {
            Some(end) if end > 0 => {
                let name = &after[..end];
                match lookup(name).filter(|value| !value.is_empty()) {
                    Some(value) => {
                        expanded.push_str(&value);
                        rest = &after[end + 1..];
                    }
                    None => {
                        // Unknown or empty variable: keep the literal `%NAME%` verbatim.
                        expanded.push_str(&rest[start..start + end + 2]);
                        rest = &after[end + 1..];
                    }
                }
            }
            _ => {
                expanded.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    expanded.push_str(rest);
    Cow::Owned(expanded)
}
pub fn resolve_to_cwd(path: &str, cwd: &Path) -> PathBuf {
    lexical_join(cwd, &expand_path(path, cwd))
}
fn lexical_join(cwd: &Path, path: &Path) -> PathBuf {
    let joined = cwd.join(path);
    let mut result = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                result.pop();
            }
            component => result.push(component.as_os_str()),
        }
    }
    result
}
/// Whether `path` exists. A filesystem that does not answer is not an absence, so its error propagates and the
/// caller stops probing instead of waiting again (senpi#6736).
pub async fn path_exists(path: &Path) -> Result<bool, ToolError> {
    match filesystem_answer(tokio::fs::metadata(path), "stat", path, None).await {
        Ok(_) => Ok(true),
        Err(error) if error.is_filesystem_not_answering() => Err(tool_error_from_machine(error)),
        Err(_) => Ok(false),
    }
}
pub async fn resolve_read_path_async(path: &str, cwd: &Path) -> Result<PathBuf, ToolError> {
    let mut path = path.to_owned();
    let resolved = loop {
        let resolved = resolve_to_cwd(&path, cwd);
        if path_exists(&resolved).await? {
            return Ok(resolved);
        }
        match unquoted_path(&path) {
            Some(unquoted) => path = unquoted,
            None => break resolved,
        }
    };
    let text = resolved.to_string_lossy();
    let mut ampm = text.to_string();
    for marker in ["AM", "PM", "am", "pm", "Am", "Pm", "aM", "pM"] {
        ampm = ampm.replace(&format!(" {marker}."), &format!("\u{202f}{marker}."));
    }
    let nfd = text.nfd().collect::<String>();
    for candidate in [
        ampm,
        nfd.clone(),
        text.replace('\'', "\u{2019}"),
        nfd.replace('\'', "\u{2019}"),
    ] {
        let candidate = PathBuf::from(candidate);
        if candidate != resolved && path_exists(&candidate).await? {
            return Ok(candidate);
        }
    }
    Ok(resolved)
}
fn unquoted_path(path: &str) -> Option<String> {
    let path = path.trim();
    let path = path.strip_prefix('@').unwrap_or(path);
    let quote = path.chars().next()?;
    if !matches!(quote, '\'' | '"') || !path.ends_with(quote) || path.len() <= quote.len_utf8() {
        return None;
    }
    Some(path[quote.len_utf8()..path.len() - quote.len_utf8()].to_owned())
}

/// Component traversal with lstat/readlink only, used after the realpath deadline.
pub fn realpath_without_open_strict(path: &Path) -> std::io::Result<PathBuf> {
    use std::collections::VecDeque;
    let mut pending: VecDeque<_> = path
        .components()
        .map(|c| c.as_os_str().to_owned())
        .collect();
    let mut resolved = PathBuf::new();
    let mut hops = 0;
    while let Some(part) = pending.pop_front() {
        if part == "." {
            continue;
        }
        if part == ".." {
            resolved.pop();
            continue;
        }
        let candidate = resolved.join(&part);
        match std::fs::symlink_metadata(&candidate) {
            Ok(meta) if meta.is_symlink() => {
                hops += 1;
                if hops > 40 {
                    return Err(crate::bounded_realpath::symlink_loop_error());
                }
                let target = std::fs::read_link(&candidate)?;
                if target.is_absolute() {
                    resolved.clear();
                }
                let parts: Vec<_> = target
                    .components()
                    .map(|c| c.as_os_str().to_owned())
                    .collect();
                for component in parts.into_iter().rev() {
                    pending.push_front(component);
                }
            }
            Ok(_) => resolved.push(part),
            Err(error) if crate::bounded_realpath::is_missing_path_error(&error) => {
                resolved.push(part);
                for part in pending {
                    if part == ".." {
                        resolved.pop();
                    } else if part != "." {
                        resolved.push(part);
                    }
                }
                return Ok(resolved);
            }
            Err(error) => return Err(error),
        }
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::{
        file_url_to_path, normalize_windows_shell_path, resolve_read_path_async, resolve_to_cwd,
        windows_file_url_path,
    };
    use std::path::Path;

    #[test]
    fn an_existing_name_keeps_its_unicode_space() -> std::io::Result<()> {
        // Given: names holding their own Unicode space, one beside its ASCII-spaced twin.
        let directory = tempfile::tempdir()?;
        for name in [
            "a\u{3000}b.txt",
            "Shot 1.02\u{202f}PM.png",
            "x\u{a0}y",
            "x y",
        ] {
            std::fs::write(directory.path().join(name), "literal")?;
        }
        std::fs::create_dir(directory.path().join("sub"))?;
        // Then: the name as written wins, also behind `@` and through `..`.
        for (input, expected) in [
            ("a\u{3000}b.txt", "a\u{3000}b.txt"),
            ("@a\u{3000}b.txt", "a\u{3000}b.txt"),
            ("sub/../a\u{3000}b.txt", "a\u{3000}b.txt"),
            ("Shot 1.02\u{202f}PM.png", "Shot 1.02\u{202f}PM.png"),
            ("x\u{a0}y", "x\u{a0}y"),
            ("x y", "x y"),
        ] {
            assert_eq!(
                resolve_to_cwd(input, directory.path()),
                directory.path().join(expected),
                "{input:?}"
            );
        }
        // A name nothing has yet is still written with ASCII spaces.
        assert_eq!(
            resolve_to_cwd("new\u{3000}name.txt", directory.path()),
            directory.path().join("new name.txt")
        );
        Ok(())
    }

    #[test]
    fn windows_tmp_is_the_temporary_directory() {
        // `GetTempPath` ends with a separator; an environment value may not.
        for temp in ["C:\\Temp\\", "C:\\Temp"] {
            let temp = Path::new(temp);
            for (input, expected) in [
                ("/tmp/x", r"C:\Temp\x"),
                ("/tmp/a/b c", r"C:\Temp\a\b c"),
                ("/tmp/*", r"C:\Temp\*"),
                // Only `/tmp` itself and what is below it.
                ("/tmpfile", "/tmpfile"),
                ("/var/tmp/x", "/var/tmp/x"),
                (r"\tmp\x", r"\tmp\x"),
                (r"C:\tmp\x", r"C:\tmp\x"),
            ] {
                assert_eq!(normalize_windows_shell_path(input, temp), expected);
            }
            assert_eq!(Path::new(&normalize_windows_shell_path("/tmp", temp)), temp);
            for (decoded, expected) in [
                ("/tmp/a b", r"C:\Temp\a b"),
                ("/C:/tmp/x", "C:/tmp/x"),
                ("/tmpfile", r"\tmpfile"),
            ] {
                assert_eq!(windows_file_url_path(decoded, temp), expected);
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn tmp_arguments_open_the_temporary_directory() {
        let expected = std::env::temp_dir().join("mhc-x");
        for input in ["/tmp/mhc-x", "@/tmp/mhc-x", "file:///tmp/mhc-x"] {
            assert_eq!(resolve_to_cwd(input, Path::new(r"C:\project")), expected);
        }
    }

    #[tokio::test]
    async fn literal_single_quoted_path_wins_when_both_files_exist() -> std::io::Result<()> {
        // Given
        let directory = tempfile::tempdir()?;
        let literal = directory.path().join("'name'");
        std::fs::write(&literal, "literal")?;
        std::fs::write(directory.path().join("name"), "unquoted")?;
        // When
        let resolved = resolve_read_path_async("'name'", directory.path())
            .await
            .expect("a path that answers resolves");
        // Then
        assert_eq!(resolved, literal);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn literal_double_quoted_path_wins_when_both_files_exist() -> std::io::Result<()> {
        // Given: double quotes are valid filename characters on Unix.
        let directory = tempfile::tempdir()?;
        let literal = directory.path().join("\"name\"");
        std::fs::write(&literal, "literal")?;
        std::fs::write(directory.path().join("name"), "unquoted")?;
        // When
        let resolved = resolve_read_path_async("\"name\"", directory.path())
            .await
            .expect("a path that answers resolves");
        // Then
        assert_eq!(resolved, literal);
        Ok(())
    }

    #[tokio::test]
    async fn unquotes_repeatedly_when_literal_paths_are_missing() -> std::io::Result<()> {
        // Given
        let directory = tempfile::tempdir()?;
        let expected = directory.path().join("file name");
        std::fs::write(&expected, "contents")?;
        for input in [
            "\"file name\"",
            "'file name'",
            " @\"file name\" ",
            "\"'file name'\"",
        ] {
            // When
            let resolved = resolve_read_path_async(input, directory.path())
                .await
                .expect("a path that answers resolves");
            // Then
            assert_eq!(resolved, expected, "input: {input}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn unquotes_before_trying_filename_variants() -> std::io::Result<()> {
        // Given
        let directory = tempfile::tempdir()?;
        let expected = directory.path().join("Capture d\u{2019}ecran.png");
        std::fs::write(&expected, "unquoted variant")?;
        std::fs::write(
            directory.path().join("'Capture d\u{2019}ecran.png'"),
            "quoted variant",
        )?;
        // When
        let resolved = resolve_read_path_async("'Capture d'ecran.png'", directory.path())
            .await
            .expect("a path that answers resolves");
        // Then
        assert_eq!(resolved, expected);
        Ok(())
    }

    #[tokio::test]
    async fn returns_unquoted_path_when_no_candidate_exists() -> std::io::Result<()> {
        // Given
        let directory = tempfile::tempdir()?;
        // When
        let resolved = resolve_read_path_async("\"'missing'\"", directory.path())
            .await
            .expect("a path that answers resolves");
        // Then
        assert_eq!(resolved, directory.path().join("missing"));
        Ok(())
    }

    #[test]
    fn windows_shell_and_file_urls_resolve_to_native_paths() {
        let native = |path: &str| normalize_windows_shell_path(path, Path::new(r"C:\Temp"));
        // Git Bash / Cygwin / WSL drive spellings pasted into a tool argument.
        assert_eq!(native("/c/Users/x"), "C:\\Users\\x");
        assert_eq!(native("/mnt/d/tmp"), "D:\\tmp");
        assert_eq!(native("/cygdrive/e/work"), "E:\\work");
        assert_eq!(native("/c"), "C:\\");
        // Anything that is not a drive spelling is left alone.
        assert_eq!(native("/usr/lib"), "/usr/lib");
        assert_eq!(native("//server/share"), "//server/share");
        assert_eq!(native(r"C:\x"), r"C:\x");
    }

    #[cfg(not(windows))]
    #[test]
    fn file_urls_resolve_to_local_paths() {
        assert_eq!(
            file_url_to_path("file:///tmp/a%20b").as_deref(),
            Some(std::path::Path::new("/tmp/a b"))
        );
        assert_eq!(
            file_url_to_path("file://localhost/tmp/x").as_deref(),
            Some(std::path::Path::new("/tmp/x"))
        );
        // A remote host, a malformed escape and an encoded NUL are not local paths.
        assert_eq!(file_url_to_path("file://remote/path"), None);
        assert_eq!(file_url_to_path("file:///tmp/%zz"), None);
        assert_eq!(file_url_to_path("file:///tmp/a%00b"), None);
    }

    #[cfg(windows)]
    #[test]
    fn file_urls_resolve_to_windows_paths() {
        assert_eq!(
            file_url_to_path("file:///C:/Temp/a%20b").as_deref(),
            Some(std::path::Path::new(r"C:\Temp\a b"))
        );
        // A rooted URL without a drive is rooted on the current drive.
        assert_eq!(
            file_url_to_path("file:///srv/x").as_deref(),
            Some(std::path::Path::new(r"\srv\x"))
        );
        // `/tmp` is the user's temporary directory, as in Git Bash.
        assert_eq!(
            file_url_to_path("file:///tmp/x"),
            Some(std::env::temp_dir().join("x"))
        );
        assert_eq!(file_url_to_path("file://remote/path"), None);
        assert_eq!(file_url_to_path("file:///tmp/%zz"), None);
        assert_eq!(file_url_to_path("file:///tmp/a%00b"), None);
    }

    #[test]
    fn percent_variables_expand_and_unknown_names_stay_literal() {
        let lookup = |name: &str| match name {
            "USERPROFILE" => Some(r"C:\Users\test".to_string()),
            "EMPTY" => Some(String::new()),
            _ => None,
        };
        assert_eq!(
            super::expand_percent_variables_with(r"%USERPROFILE%\src\main.rs", lookup),
            r"C:\Users\test\src\main.rs"
        );
        // An unknown or empty name keeps its spelling, so a literal `%` file name still resolves.
        assert_eq!(
            super::expand_percent_variables_with(r"%NOPE%\100%\x", lookup),
            r"%NOPE%\100%\x"
        );
        assert_eq!(
            super::expand_percent_variables_with(r"%EMPTY%\x", lookup),
            r"%EMPTY%\x"
        );
        // A trailing lone `%` is not a variable reference.
        assert_eq!(super::expand_percent_variables_with("50%", lookup), "50%");
    }

    #[test]
    fn expand_path_windows_userprofile() {
        use std::ffi::OsString;

        let untouched = super::expand_path_with("~/doc", || None);
        assert_eq!(untouched, std::path::PathBuf::from("~/doc"));

        let expanded = super::expand_path_with("~/doc", || Some(OsString::from("/fake/profile")));
        assert_eq!(expanded, std::path::PathBuf::from("/fake/profile/doc"));

        #[cfg(windows)]
        {
            let expanded_backslash =
                super::expand_path_with("~\\doc", || Some(OsString::from(r"C:\Users\test")));
            assert_eq!(
                expanded_backslash,
                std::path::PathBuf::from(r"C:\Users\test\doc")
            );
        }

        let mut order = Vec::new();
        let lookup = |home: Option<&'static str>,
                      profile: Option<&'static str>,
                      log: &mut Vec<&'static str>| {
            home.map(|v| {
                log.push("HOME");
                OsString::from(v)
            })
            .or_else(|| {
                log.push("USERPROFILE");
                profile.map(OsString::from)
            })
        };

        let resolved_profile =
            super::expand_path_with("~/doc", || lookup(None, Some("/profile"), &mut order));
        assert_eq!(order, vec!["USERPROFILE"]);
        assert_eq!(resolved_profile, std::path::PathBuf::from("/profile/doc"));

        order.clear();
        let resolved_home = super::expand_path_with("~/doc", || {
            lookup(Some("/home"), Some("/profile"), &mut order)
        });
        assert_eq!(order, vec!["HOME"]);
        assert_eq!(resolved_home, std::path::PathBuf::from("/home/doc"));
    }
}
