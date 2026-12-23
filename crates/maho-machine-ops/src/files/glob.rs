//! Port of `packages/machine-ops/src/files/glob.ts`.

use crate::errors::{MachineOpError, OpErrorCode};
use crate::files::identity_walk::identity_walk;
use crate::policy::gate::normalize_resolve;
use crate::types::{AbortSignal, GlobEntry, GlobResult};
use regex::{Regex, RegexBuilder};
use std::future::Future;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::AsyncReadExt;

/// Resolves the `fd` binary; `None` means `fd` is unavailable.
pub type FdResolver =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Option<PathBuf>> + Send>> + Send + Sync>;

const DEFAULT_LIMIT: usize = 1000;
/// Matches the walk may find ahead of the identity check.
const WALK_AHEAD: usize = 256;

async fn path_exists(file_path: &Path) -> bool {
    tokio::fs::try_exists(file_path).await.unwrap_or(false)
}

async fn is_missing(dir: &Path) -> bool {
    match tokio::fs::metadata(dir).await {
        Ok(_) => false,
        Err(err) => {
            matches!(err.kind(), std::io::ErrorKind::NotFound)
                || crate::files::bounded_realpath::is_missing_path_error(&err)
        }
    }
}

fn is_executable(meta: &std::fs::Metadata) -> bool {
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Look `fd` (or Debian's `fdfind`) up on `PATH`.
async fn find_fd_on_path() -> Option<PathBuf> {
    let names: &[&str] = if cfg!(windows) {
        &["fd.exe"]
    } else {
        &["fd", "fdfind"]
    };
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        for name in names {
            let candidate = dir.join(name);
            if let Ok(meta) = tokio::fs::metadata(&candidate).await
                && is_executable(&meta)
            {
                return Some(candidate);
            }
        }
    }
    None
}

/// Whether `search_path` is inside a git repository. fd and the walk ask for one before they apply `.gitignore` files,
/// except outside any repository, where those files apply on their own.
async fn inside_git_repo(search_path: &Path) -> bool {
    for dir in search_path.ancestors() {
        if path_exists(&dir.join(".git")).await {
            return true;
        }
    }
    false
}

/// A pattern with a separator, to be matched against whole paths: a relative one matches at any depth.
fn full_path_glob(pattern: &str) -> String {
    if pattern.starts_with('/') || pattern.starts_with("**/") || pattern == "**" {
        pattern.to_owned()
    } else {
        format!("**/{pattern}")
    }
}

/// The arguments that have fd match `pattern`, which holds a separator, against whole Windows paths. As a regular
/// expression, because fd's globs differ by release there: up to 10.5.0 they are matched against the `\` path as it is,
/// so that `/` never matches and `*` runs over directories, and from 10.5.1 on against the path rewritten with `/`.
fn windows_path_args(pattern: &str) -> Result<Vec<String>, MachineOpError> {
    let case = if pattern.chars().any(char::is_uppercase) {
        "--case-sensitive"
    } else {
        "--ignore-case"
    };
    Ok(vec![
        "--regex".to_owned(),
        case.to_owned(),
        "--full-path".to_owned(),
        "--".to_owned(),
        glob_regex(&full_path_glob(pattern), r"/\\")?
            .as_str()
            .to_owned(),
    ])
}

/// One line of fd's output as the path it names. A Unix name is any bytes, so a line need not be UTF-8.
#[cfg(unix)]
fn path_from_line(line: &[u8]) -> std::io::Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(line)))
}

#[cfg(not(unix))]
fn path_from_line(line: &[u8]) -> std::io::Result<PathBuf> {
    std::str::from_utf8(line)
        .map(PathBuf::from)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
}

fn unreadable_output(err: &std::io::Error) -> MachineOpError {
    MachineOpError::new(
        OpErrorCode::IoError,
        format!("Failed to read fd output: {err}"),
    )
}

async fn run_fd_glob(
    fd_path: &Path,
    pattern: &str,
    search_path: &Path,
    limit: usize,
    signal: &AbortSignal,
) -> Result<GlobResult, MachineOpError> {
    let mut args: Vec<String> = vec!["--color=never".to_owned(), "--hidden".to_owned()];
    let walk = identity_walk(search_path).await?;
    // Preserve ENOENT for a missing search root rather than reporting a missing fd executable.
    tokio::fs::metadata(&walk.start)
        .await
        .map_err(|err| MachineOpError::from_io(&err, Some("stat"), Some(walk.start.as_path())))?;
    for glob in &walk.globs {
        args.push("--exclude".to_owned());
        args.push(glob.clone());
    }

    if !inside_git_repo(search_path).await {
        args.push("--no-require-git".to_owned());
    }
    args.push("--max-results".to_owned());
    args.push(limit.to_string());

    if !pattern.contains('/') {
        args.extend(["--glob".to_owned(), "--".to_owned(), pattern.to_owned()]);
    } else if cfg!(windows) {
        args.extend(windows_path_args(pattern)?);
    } else {
        args.extend([
            "--glob".to_owned(),
            "--full-path".to_owned(),
            "--".to_owned(),
            full_path_glob(pattern),
        ]);
    }
    args.push(search_path.to_string_lossy().into_owned());

    if signal.is_aborted() {
        return Err(MachineOpError::new(
            OpErrorCode::Aborted,
            "Operation aborted",
        ));
    }

    let mut cmd = tokio::process::Command::new(fd_path);
    cmd.args(&args)
        .current_dir(&walk.start)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn().map_err(|err| {
        MachineOpError::new(OpErrorCode::IoError, format!("Failed to run fd: {err}"))
    })?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let stdout_task = tokio::spawn(async move {
        let mut output = Vec::new();
        if let Some(mut out) = stdout {
            out.read_to_end(&mut output).await?;
        }
        Ok::<_, std::io::Error>(output)
    });

    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(mut err_stream) = stderr {
            let _ = err_stream.read_to_end(&mut buf).await;
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    let status = tokio::select! {
        res = child.wait() => {
            res.map_err(|err| MachineOpError::new(OpErrorCode::IoError, format!("Failed to run fd: {err}")))?
        }
        () = signal.cancelled() => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err(MachineOpError::new(OpErrorCode::Aborted, "Operation aborted"));
        }
    };

    if signal.is_aborted() {
        return Err(MachineOpError::new(
            OpErrorCode::Aborted,
            "Operation aborted",
        ));
    }

    let output = stdout_task
        .await
        .unwrap_or_else(|join_error| Err(std::io::Error::other(join_error)))
        .map_err(|err| unreadable_output(&err))?;
    let stderr_text = stderr_task.await.unwrap_or_default();

    if !status.success() && output.trim_ascii().is_empty() {
        let message = if !stderr_text.trim().is_empty() {
            stderr_text.trim().to_owned()
        } else {
            format!("fd exited with code {}", status.code().unwrap_or(-1))
        };
        let code = if is_missing(search_path).await {
            OpErrorCode::NotFound
        } else {
            OpErrorCode::IoError
        };
        return Err(MachineOpError::new(code, message));
    }

    let mut entries: Vec<GlobEntry> = Vec::new();
    let mut listed = 0;
    for raw in output.split(|byte| *byte == b'\n') {
        let line = raw.strip_suffix(b"\r").unwrap_or(raw);
        if line.is_empty() {
            continue;
        }
        listed += 1;
        let path = path_from_line(line).map_err(|err| unreadable_output(&err))?;
        // SAFETY-DIVERGENCE(packages/machine-ops/src/files/local-files.ts): upstream fails the whole glob on an identity
        // file or a hard link to one; here the entry is left out (docs/divergences.md, IDENTITY-SHARED-HOME).
        if walk.hides(&normalize_resolve(search_path, &path)).await? {
            continue;
        }
        entries.push(GlobEntry { path });
    }
    // fd stopped at `--max-results` lines, the ones left out above included.
    let truncated = listed >= limit;
    Ok(GlobResult { entries, truncated })
}

/// Glob syntax (`**`, `*`, `?`, `{a,b}`, `[...]`) to a whole-string regular expression over `/`-separated paths.
pub fn glob_to_regex(glob: &str) -> Result<Regex, MachineOpError> {
    glob_regex(glob, "/")
}

/// [`glob_to_regex`] over paths separated by any of `separators`, written as inside a character class.
fn glob_regex(glob: &str, separators: &str) -> Result<Regex, MachineOpError> {
    let chars: Vec<char> = glob.chars().collect();
    let mut source = String::new();
    let mut brace_depth: usize = 0;
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        match ch {
            '*' => {
                if chars.get(index + 1) == Some(&'*') {
                    let slash_follows = chars.get(index + 2) == Some(&'/');
                    if slash_follows {
                        source.push_str(&format!("(?:.*[{separators}])?"));
                        index += 3;
                    } else {
                        source.push_str(".*");
                        index += 2;
                    }
                } else {
                    source.push_str(&format!("[^{separators}]*"));
                    index += 1;
                }
            }
            '?' => {
                source.push_str(&format!("[^{separators}]"));
                index += 1;
            }
            '/' => {
                source.push_str(&format!("[{separators}]"));
                index += 1;
            }
            '{' => {
                brace_depth += 1;
                source.push_str("(?:");
                index += 1;
            }
            '}' if brace_depth > 0 => {
                brace_depth -= 1;
                source.push(')');
                index += 1;
            }
            ',' if brace_depth > 0 => {
                source.push('|');
                index += 1;
            }
            '[' => {
                if let Some(rel_close) = chars[index + 1..].iter().position(|c| *c == ']') {
                    let close = index + 1 + rel_close;
                    let inner: String = chars[index + 1..close].iter().collect();
                    let transformed = if let Some(rest) = inner.strip_prefix('!') {
                        format!("^{rest}")
                    } else {
                        inner
                    }
                    .replace('\\', "\\\\");
                    source.push('[');
                    source.push_str(&transformed);
                    source.push(']');
                    index = close + 1;
                } else {
                    source.push_str("\\[");
                    index += 1;
                }
            }
            '.' | '+' | '^' | '$' | '(' | ')' | '|' | '\\' => {
                source.push('\\');
                source.push(ch);
                index += 1;
            }
            other => {
                source.push(other);
                index += 1;
            }
        }
    }
    Regex::new(&format!("^{source}$")).map_err(|err| {
        MachineOpError::new(
            OpErrorCode::InvalidPattern,
            format!("invalid glob pattern '{glob}': {err}"),
        )
    })
}

/// The test an entry's path must pass to match `pattern`, by the rules fd applies to it: the name alone for a pattern
/// without a separator, else the whole path, and ignoring case unless the pattern holds an upper-case letter. A
/// pattern starting with `./` matches from `search_path` down only.
fn entry_matcher(
    pattern: &str,
    search_path: &Path,
) -> Result<impl Fn(&Path) -> bool + Send + use<>, MachineOpError> {
    let anchored = pattern.strip_prefix("./");
    let by_name = !pattern.contains('/');
    let glob = match anchored {
        Some(rest) => rest.to_owned(),
        None if by_name => pattern.to_owned(),
        None => full_path_glob(pattern),
    };
    let regex = RegexBuilder::new(glob_to_regex(&glob)?.as_str())
        .case_insensitive(!pattern.chars().any(char::is_uppercase))
        .build()
        .map_err(|err| {
            MachineOpError::new(
                OpErrorCode::InvalidPattern,
                format!("invalid glob pattern '{pattern}': {err}"),
            )
        })?;
    let base = anchored.map(|_| search_path.to_path_buf());
    Ok(move |path: &Path| {
        let candidate = if by_name {
            path.file_name().map_or(path, Path::new)
        } else {
            base.as_ref()
                .and_then(|base| path.strip_prefix(base).ok())
                .unwrap_or(path)
        };
        regex.is_match(
            &candidate
                .to_string_lossy()
                .replace(std::path::MAIN_SEPARATOR, "/"),
        )
    })
}

/// The search without fd: the same ignore files, hidden files and `.git` rule as [`run_fd_glob`] asks fd for, through
/// the walker native grep uses. A directory ends in a separator, as fd prints it.
pub async fn walk_glob(
    pattern: &str,
    search_path: &Path,
    limit: usize,
    signal: &AbortSignal,
) -> Result<GlobResult, MachineOpError> {
    let matches = entry_matcher(pattern, search_path)?;
    let walk = identity_walk(search_path).await?;
    tokio::fs::metadata(search_path)
        .await
        .map_err(|err| MachineOpError::from_io(&err, Some("stat"), Some(search_path)))?;
    let require_git = inside_git_repo(search_path).await;
    let (found, mut matched) = tokio::sync::mpsc::channel(WALK_AHEAD);
    let (root, protected) = (search_path.to_path_buf(), walk.dirs.clone());
    // Dropping `matched`, at the limit or on abort, ends the walk at its next entry.
    let walker = tokio::task::spawn_blocking(move || {
        maho_grep::walk_entries(&root, &protected, require_git, |path, is_dir| {
            if found.is_closed() {
                return ControlFlow::Break(());
            }
            if !matches(path) {
                return ControlFlow::Continue(());
            }
            let path = if is_dir {
                path.join("")
            } else {
                path.to_path_buf()
            };
            match found.blocking_send(path) {
                Ok(()) => ControlFlow::Continue(()),
                Err(_) => ControlFlow::Break(()),
            }
        })
    });

    let mut entries = Vec::new();
    while entries.len() < limit {
        let next = tokio::select! {
            biased;
            () = signal.cancelled() => {
                return Err(MachineOpError::new(
                    OpErrorCode::Aborted,
                    "Operation aborted",
                ));
            }
            next = matched.recv() => next,
        };
        let Some(path) = next else {
            walker
                .await
                .unwrap_or_else(|join_error| Err(std::io::Error::other(join_error)))
                .map_err(|err| MachineOpError::from_io(&err, Some("scandir"), Some(search_path)))?;
            break;
        };
        if !walk.hides(&path).await? {
            entries.push(GlobEntry { path });
        }
    }

    let truncated = entries.len() >= limit;
    Ok(GlobResult { entries, truncated })
}

pub async fn local_glob(
    pattern: &str,
    search_path: &Path,
    limit: Option<usize>,
    signal: &AbortSignal,
    resolve_fd: Option<&FdResolver>,
) -> Result<GlobResult, MachineOpError> {
    let effective_limit = limit.unwrap_or(DEFAULT_LIMIT);
    if effective_limit == 0 {
        return Err(MachineOpError::new(
            OpErrorCode::InvalidArgument,
            "limit must be a positive integer",
        ));
    }
    let fd_path = if let Some(resolve_fd) = resolve_fd {
        let fd_path = resolve_fd().await;
        if signal.is_aborted() {
            return Err(MachineOpError::new(
                OpErrorCode::Aborted,
                "Operation aborted",
            ));
        }
        fd_path
    } else {
        find_fd_on_path().await
    };
    // DIVERGENCE(packages/machine-ops/src/files/glob.ts): upstream reports an error when the resolver has no fd to give
    // (docs/divergences.md, FIND-NO-FD).
    match fd_path {
        Some(fd_path) => run_fd_glob(&fd_path, pattern, search_path, effective_limit, signal).await,
        None => walk_glob(pattern, search_path, effective_limit, signal).await,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::files::identity_access::with_device_identity_directory;
    use std::os::unix::fs::PermissionsExt;

    /// An `fd` that records the arguments it was started with, one per line, in the `args` file beside it and prints
    /// the lines of the `matches` file beside it.
    const STUB_FD: &str = r#"#!/bin/sh
dir=${0%/*}
printf '%s\n' "$@" > "$dir/args"
cat "$dir/matches"
"#;

    fn values_of<'a>(args: &[&'a str], flag: &str) -> Vec<&'a str> {
        args.windows(2)
            .filter(|pair| pair[0] == flag)
            .map(|pair| pair[1])
            .collect()
    }

    /// A stub `fd` in `bin` that answers with `output`.
    async fn stub_fd(bin: &Path, output: &[u8]) -> PathBuf {
        tokio::fs::write(bin.join("matches"), output)
            .await
            .expect("write matches");
        let fd = bin.join("fd");
        tokio::fs::write(&fd, STUB_FD).await.expect("write stub fd");
        tokio::fs::set_permissions(&fd, std::fs::Permissions::from_mode(0o755))
            .await
            .expect("make the stub executable");
        fd
    }

    fn found_paths(found: &GlobResult) -> Vec<PathBuf> {
        found
            .entries
            .iter()
            .map(|entry| entry.path.clone())
            .collect()
    }

    /// senpi#7528: `run_fd_glob` has fd prune the identity directories, so its `--max-results` counts only what is
    /// returned, and drops an entry that reaches one only through a link or that fd lists anyway. A stub `fd` with a
    /// fixed answer shows both without an installed `fd` and without depending on the order of its output.
    #[tokio::test]
    async fn fd_glob_leaves_identity_directories_out_of_its_results() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = tokio::fs::canonicalize(temp.path())
            .await
            .expect("canonicalize");
        let search = root.join("search");
        let service = search.join("svc");
        let bin = root.join("bin");
        tokio::fs::create_dir_all(&service)
            .await
            .expect("mkdir svc");
        tokio::fs::create_dir(&bin).await.expect("mkdir bin");
        for path in [
            service.join("device-identity.json"),
            service.join("notes0.txt"),
            service.join("notes1.txt"),
            search.join("plain.txt"),
            search.join("tail.txt"),
        ] {
            tokio::fs::write(path, "x").await.expect("write fixture");
        }
        tokio::fs::symlink(service.join("notes0.txt"), search.join("link.txt"))
            .await
            .expect("symlink");
        std::fs::hard_link(
            service.join("device-identity.json"),
            search.join("alias.txt"),
        )
        .expect("hard link");

        // fd answers with a plain file, a link into svc/, a hard link to the identity, an entry of svc/ itself (as if it
        // ignored its exclude) and another plain file.
        let listed = [
            search.join("plain.txt"),
            search.join("link.txt"),
            search.join("alias.txt"),
            service.join("notes1.txt"),
            search.join("tail.txt"),
        ]
        .map(|path| format!("{}\n", path.display()))
        .concat();
        let fd = stub_fd(&bin, listed.as_bytes()).await;

        let found = with_device_identity_directory(
            Some(service),
            run_fd_glob(&fd, "*.txt", &search, 5, &AbortSignal::default()),
        )
        .await
        .expect("fd glob");

        let recorded = tokio::fs::read_to_string(bin.join("args"))
            .await
            .expect("the stub recorded its arguments");
        let args: Vec<&str> = recorded.lines().collect();
        assert_eq!(values_of(&args, "--exclude"), ["/svc"], "{args:?}");
        assert_eq!(values_of(&args, "--max-results"), ["5"], "{args:?}");
        assert_eq!(
            found_paths(&found),
            vec![search.join("plain.txt"), search.join("tail.txt")]
        );
        // fd stopped at its cap, so there may be more matches than the entries that are left.
        assert!(found.truncated);
    }

    /// Linux only: the default macOS filesystem has no such names and fails their lookup.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn fd_glob_keeps_a_name_that_is_not_utf8_and_every_result_after_it() {
        use std::os::unix::ffi::OsStrExt;
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        let fd = stub_fd(root, b"a\nb\xe9\nz\n").await;

        let found = run_fd_glob(&fd, "*", root, 10, &AbortSignal::default())
            .await
            .expect("fd glob");

        assert_eq!(
            found_paths(&found),
            [
                PathBuf::from("a"),
                PathBuf::from(std::ffi::OsStr::from_bytes(b"b\xe9")),
                PathBuf::from("z"),
            ]
        );
        assert!(!found.truncated);
    }

    /// A tree with an ignore file, a repository directory, a hidden file and nested sources.
    async fn source_tree(root: &Path) {
        for dir in [".git", "target", "pkg/src/inner"] {
            tokio::fs::create_dir_all(root.join(dir))
                .await
                .expect("mkdir");
        }
        for (name, text) in [
            (".gitignore", "target/\n"),
            (".git/config.rs", ""),
            (".hidden.rs", ""),
            ("README.MD", ""),
            ("pkg/src/a.rs", ""),
            ("pkg/src/inner/b.rs", ""),
            ("target/built.rs", ""),
        ] {
            tokio::fs::write(root.join(name), text)
                .await
                .expect("write fixture");
        }
    }

    #[tokio::test]
    async fn glob_without_an_fd_to_run_walks_the_tree_by_the_same_ignore_rules() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        source_tree(root).await;
        let no_fd: FdResolver = Arc::new(|| Box::pin(async { None }));
        let find = async |pattern: &str, limit: usize| {
            local_glob(
                pattern,
                root,
                Some(limit),
                &AbortSignal::default(),
                Some(&no_fd),
            )
            .await
            .expect("the walk answers without fd")
        };

        let sources = find("*.rs", 10).await;
        assert_eq!(
            found_paths(&sources),
            [
                root.join(".hidden.rs"),
                root.join("pkg/src/a.rs"),
                root.join("pkg/src/inner/b.rs"),
            ]
        );
        assert!(!sources.truncated);

        // The limit still holds, and is reported.
        let capped = find("*.rs", 2).await;
        assert_eq!(capped.entries.len(), 2);
        assert!(capped.truncated);

        // As with fd: a relative path matches at any depth, "./" anchors it, lower case matches any case, and a
        // directory ends in a separator.
        assert_eq!(
            found_paths(&find("src/*.rs", 10).await),
            [root.join("pkg/src/a.rs")]
        );
        assert!(find("./src/*.rs", 10).await.entries.is_empty());
        assert_eq!(
            found_paths(&find("readme*", 10).await),
            [root.join("README.MD")]
        );
        assert!(find("Readme*", 10).await.entries.is_empty());
        let dirs = find("inner", 10).await;
        assert!(
            dirs.entries[0].path.to_string_lossy().ends_with("inner/"),
            "{dirs:?}"
        );
    }

    #[tokio::test]
    async fn glob_without_an_fd_to_run_stops_when_aborted() {
        let temp = tempfile::tempdir().expect("tempdir");
        source_tree(temp.path()).await;
        let signal = AbortSignal::default();
        signal.abort();

        let error = walk_glob("*.rs", temp.path(), 10, &signal)
            .await
            .expect_err("an aborted walk is not a result");

        assert_eq!(error.code, OpErrorCode::Aborted);
    }
}
