//! Git hooks of a memory repository: the `--memory-hook` entry that older hook files call, the
//! current hook files `/memfs repair` writes, and the check for hooks that point at a binary that
//! no longer exists.
//!
//! Behaviour spec: `docs/cleanroom/specs/memory-surface.md` §13. The engine bypasses hooks for its
//! own commits, so these only run on a manual `git commit` inside a store.
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::engine::{GitOutput, run_git_in_hook};
use crate::mirror::{LOG_FILE, URL_KEY};

/// The hook files the engine manages.
pub const HOOK_NAMES: [&str; 3] = ["pre-commit", "commit-msg", "post-commit"];
/// Marker line in every hook file this build writes.
pub const MARKER: &str = "# mhc memory hook; `/memfs repair` rewrites this file.";

const USAGE: &str =
    "usage: mhc [--memory-supervisor] --memory-hook pre-commit | commit-msg <message-file>";
const GIT_TIMEOUT: Duration = Duration::from_secs(30);

/// The launcher hooks should call: the install root's launcher when `executable` runs from a
/// versioned install (`<root>/versions/<v>/<exe>` beside `<root>/current.json`), else `executable`.
pub fn stable_launcher(executable: &Path) -> PathBuf {
    if let (Some(version_dir), Some(name)) = (executable.parent(), executable.file_name())
        && let Some(versions) = version_dir.parent()
        && versions.file_name().is_some_and(|dir| dir == "versions")
        && let Some(root) = versions.parent()
        && root.join("current.json").is_file()
        && root.join(name).is_file()
    {
        return root.join(name);
    }
    executable.to_path_buf()
}

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

/// The content of one managed hook.
pub fn hook_text(name: &str, launcher: &Path) -> Option<String> {
    let body = match name {
        "pre-commit" => format!(
            "launcher={}\nif [ -x \"$launcher\" ]; then\n  exec \"$launcher\" --memory-hook pre-commit\nfi\nexit 0\n",
            shell_quote(launcher)
        ),
        "commit-msg" => "exit 0\n".to_owned(),
        "post-commit" => format!(
            "url=$(git config --get {URL_KEY}) || exit 0\n\
             [ -n \"$url\" ] || exit 0\n\
             log=\"$(git rev-parse --git-dir)/{LOG_FILE}\"\n\
             (\n\
             \x20 {{\n\
             \x20   printf -- '--- %s %s %s\\n' \"$(date -u +%Y-%m-%dT%H:%M:%SZ)\" \"$(git rev-parse --short HEAD)\" \"$(git rev-parse --abbrev-ref HEAD)\"\n\
             \x20   git push \"$url\" main:main 2>&1\n\
             \x20   printf 'exit=%s\\n' \"$?\"\n\
             \x20 }} >>\"$log\"\n\
             ) >/dev/null 2>&1 &\n\
             exit 0\n"
        ),
        _ => return None,
    };
    Some(format!("#!/bin/sh\n{MARKER}\n{body}"))
}

/// Rewrite the managed hooks of `repo` to call `launcher`; returns how many files were written.
pub fn write_hooks(repo: &Path, launcher: &Path) -> Result<usize, String> {
    let hooks = repo.join(".git").join("hooks");
    std::fs::create_dir_all(&hooks).map_err(|error| format!("{}: {error}", hooks.display()))?;
    let mut written = 0;
    for name in HOOK_NAMES {
        let Some(text) = hook_text(name, launcher) else {
            continue;
        };
        let path = hooks.join(name);
        std::fs::write(&path, text).map_err(|error| format!("{}: {error}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .map_err(|error| format!("{}: {error}", path.display()))?;
        }
        written += 1;
    }
    Ok(written)
}

/// Rewrite the managed hooks of `repo` for the running binary, as `/memfs repair` does; returns how
/// many files were written.
pub fn repair(repo: &Path) -> Result<usize, String> {
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    write_hooks(repo, &stable_launcher(&executable))
}

fn looks_like_executable_path(token: &str) -> bool {
    let bytes = token.as_bytes();
    let absolute = token.starts_with('/')
        || (bytes.len() > 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'\\' | b'/'));
    absolute
        && Path::new(token)
            .file_stem()
            .is_some_and(|stem| stem.to_string_lossy().contains("mhc"))
}

fn referenced_executables(text: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let lines = text.lines().filter(|line| {
        line.contains("--memory-hook") || line.trim_start().starts_with("launcher=")
    });
    for line in lines {
        for token in line.split(|ch: char| ch.is_whitespace() || ch == '=') {
            let token = token.trim_matches(|ch| ch == '"' || ch == '\'');
            if looks_like_executable_path(token) && !found.iter().any(|known| known == token) {
                found.push(token.to_owned());
            }
        }
    }
    found
}

/// Managed hooks of `repo` that call an executable which does not exist, as `name (path)`.
pub fn broken_hooks(repo: &Path) -> Vec<String> {
    let hooks = repo.join(".git").join("hooks");
    let mut broken = Vec::new();
    for name in HOOK_NAMES {
        let Ok(text) = std::fs::read_to_string(hooks.join(name)) else {
            continue;
        };
        for executable in referenced_executables(&text) {
            if !Path::new(&executable).exists() {
                broken.push(format!("{name} ({executable})"));
            }
        }
    }
    broken
}

fn git(cwd: &Path, args: &[&str]) -> Result<GitOutput, String> {
    run_git_in_hook(cwd, &cwd.join(".git").join("hooks"), args, GIT_TIMEOUT)
}

fn unsafe_name(path: &str) -> bool {
    path.chars()
        .any(|ch| ch == '"' || ch == '\'' || ch == '\\' || ch.is_control())
}

/// Why each staged file may not be committed, one `path: reason` per failure.
pub fn staged_problems(repo: &Path) -> Result<Vec<String>, String> {
    let output = git(
        repo,
        &[
            "diff",
            "--cached",
            "--raw",
            "-z",
            "--no-renames",
            "--diff-filter=AMT",
        ],
    )?;
    if !output.success {
        return Err(format!("git diff: {}", output.reason()));
    }
    let mut problems = Vec::new();
    for version in crate::secret_scan_records::parse_raw_diff(&output.text()) {
        let path = version.path;
        if unsafe_name(&path) {
            problems.push(format!(
                "{}: the file name has quotes, backslashes or control characters",
                path.escape_debug()
            ));
            continue;
        }
        if !matches!(version.dst_mode.as_str(), "100644" | "100755") {
            problems.push(format!("{path}: not a regular file"));
            continue;
        }
        let is_skill = path.starts_with("skills/") && path.ends_with("/SKILL.md");
        if !is_skill && (path.starts_with("skills/") || !path.ends_with(".md")) {
            continue;
        }
        let staged = git(repo, &["show", &format!(":{path}")])?;
        if !staged.success {
            problems.push(format!("{path}: unreadable in the index"));
            continue;
        }
        if let Some(reason) = crate::engine_tools::content_violation(&path, &staged.text()) {
            problems.push(format!("{path}: {reason}"));
        }
    }
    Ok(problems)
}

/// What `--memory-hook` did: the exit code and the lines for stderr.
#[derive(Debug, PartialEq, Eq)]
pub struct HookRun {
    pub code: i32,
    pub stderr: Vec<String>,
}

impl HookRun {
    fn ok() -> Self {
        Self {
            code: 0,
            stderr: Vec::new(),
        }
    }

    fn usage(problem: &str) -> Self {
        Self {
            code: 2,
            stderr: vec![problem.to_owned(), USAGE.to_owned()],
        }
    }
}

/// Whether `argv` (without the program name) is a `--memory-hook` invocation.
pub fn is_hook_invocation(argv: &[String]) -> bool {
    match argv.first().map(String::as_str) {
        Some("--memory-hook") => true,
        Some("--memory-supervisor") => argv.get(1).map(String::as_str) == Some("--memory-hook"),
        _ => false,
    }
}

/// Run `[--memory-supervisor] --memory-hook <stage> [<message-file>]` in `cwd`.
pub fn run_hook(argv: &[String], cwd: &Path) -> HookRun {
    let rest = match argv.first().map(String::as_str) {
        Some("--memory-supervisor") => argv.get(1..).unwrap_or_default(),
        _ => argv,
    };
    let rest = match rest.split_first() {
        Some((flag, rest)) if flag == "--memory-hook" => rest,
        _ => return HookRun::usage("not a memory hook invocation"),
    };
    match rest.first().map(String::as_str) {
        Some("commit-msg") => {
            if rest.get(1).is_none_or(|file| file.is_empty()) {
                HookRun::usage("commit-msg needs the message file")
            } else {
                HookRun::ok()
            }
        }
        Some("pre-commit") => pre_commit(cwd),
        Some(other) => HookRun::usage(&format!("unknown hook stage {other}")),
        None => HookRun::usage("missing hook stage"),
    }
}

fn pre_commit(cwd: &Path) -> HookRun {
    let inside = git(cwd, &["rev-parse", "--show-toplevel"])
        .ok()
        .filter(|output| output.success)
        .map(|output| PathBuf::from(output.text().trim()));
    let Some(repo) = inside else {
        return HookRun::ok();
    };
    match staged_problems(&repo) {
        Ok(problems) if problems.is_empty() => HookRun::ok(),
        Ok(problems) => HookRun {
            code: 1,
            stderr: problems,
        },
        Err(error) => HookRun {
            code: 1,
            stderr: vec![format!("memory hook: {error}")],
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("dir");
        for args in [
            &["init", "-q"][..],
            &["config", "user.name", "t"],
            &["config", "user.email", "t@example.invalid"],
            &["config", "commit.gpgsign", "false"],
            &["config", "core.hooksPath", ".git/hooks"],
        ] {
            assert!(git(dir.path(), args).expect("git").success);
        }
        dir
    }

    fn stage(dir: &Path, path: &str, text: &str) {
        let target = dir.join(path);
        std::fs::create_dir_all(target.parent().expect("parent")).expect("dirs");
        std::fs::write(&target, text).expect("write");
        assert!(git(dir, &["add", "--", path]).expect("git").success);
    }

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    #[test]
    fn a_staged_note_without_a_description_is_refused() {
        let dir = repo();
        stage(dir.path(), "notes/release.md", "---\ntitle: x\n---\nbody\n");
        let run = run_hook(&args(&["--memory-hook", "pre-commit"]), dir.path());
        assert_eq!(run.code, 1);
        assert!(
            run.stderr
                .iter()
                .any(|line| line.starts_with("notes/release.md")),
            "{:?}",
            run.stderr
        );
    }

    #[test]
    fn a_valid_staged_note_passes() {
        let dir = repo();
        stage(
            dir.path(),
            "notes/release.md",
            "---\ndescription: How releases are cut\n---\nFrom main.\n",
        );
        let run = run_hook(&args(&["--memory-hook", "pre-commit"]), dir.path());
        assert_eq!(run, HookRun::ok());
    }

    #[test]
    fn a_staged_note_with_a_key_is_refused() {
        let dir = repo();
        stage(
            dir.path(),
            "notes/release.md",
            "---\ndescription: Release key\n---\nsk-proj-abcdefghijklmnopqrstuvwxyz0123456789ABCD\n",
        );
        let run = run_hook(&args(&["--memory-hook", "pre-commit"]), dir.path());
        assert_eq!(run.code, 1, "{:?}", run.stderr);
    }

    #[test]
    fn commit_msg_passes_and_needs_its_file() {
        let dir = tempfile::tempdir().expect("dir");
        let run = run_hook(
            &args(&[
                "--memory-supervisor",
                "--memory-hook",
                "commit-msg",
                "/tmp/msg",
            ]),
            dir.path(),
        );
        assert_eq!(run.code, 0);
        assert_eq!(
            run_hook(&args(&["--memory-hook", "commit-msg"]), dir.path()).code,
            2
        );
    }

    #[test]
    fn an_unknown_stage_is_a_usage_error() {
        let dir = tempfile::tempdir().expect("dir");
        assert_eq!(
            run_hook(&args(&["--memory-hook", "bogus"]), dir.path()).code,
            2
        );
    }

    #[test]
    fn outside_a_repository_the_hook_does_not_block() {
        let dir = tempfile::tempdir().expect("dir");
        let nested = dir.path().join("not-a-repo");
        std::fs::create_dir_all(&nested).expect("dir");
        let run = run_hook(&args(&["--memory-hook", "pre-commit"]), &nested);
        assert_eq!(run.code, 0);
    }

    #[test]
    fn hook_invocations_are_recognised_with_or_without_the_supervisor_flag() {
        assert!(is_hook_invocation(&args(&["--memory-hook", "pre-commit"])));
        assert!(is_hook_invocation(&args(&[
            "--memory-supervisor",
            "--memory-hook",
            "pre-commit"
        ])));
        assert!(!is_hook_invocation(&args(&["--memory-supervisor"])));
        assert!(!is_hook_invocation(&args(&["memory", "status"])));
    }

    #[test]
    fn a_binary_inside_a_versioned_install_hooks_the_root_launcher() {
        let root = tempfile::tempdir().expect("root");
        let version = root.path().join("versions").join("2026.12.09");
        std::fs::create_dir_all(&version).expect("version dir");
        std::fs::write(version.join("mhc"), "").expect("payload");
        std::fs::write(root.path().join("mhc"), "").expect("launcher");
        std::fs::write(root.path().join("current.json"), "{}").expect("pointer");
        assert_eq!(
            stable_launcher(&version.join("mhc")),
            root.path().join("mhc")
        );
        let loose = root.path().join("other").join("mhc");
        assert_eq!(stable_launcher(&loose), loose);
    }

    #[test]
    fn repairing_writes_three_marked_hooks_for_the_running_binary() {
        let dir = repo();
        assert_eq!(repair(dir.path()).expect("repair"), 3);
        let hooks = dir.path().join(".git/hooks");
        for name in HOOK_NAMES {
            let text = std::fs::read_to_string(hooks.join(name)).expect("hook");
            assert!(text.starts_with("#!/bin/sh\n"), "{name}");
            assert!(text.contains(MARKER), "{name}");
        }
        let post = std::fs::read_to_string(hooks.join("post-commit")).expect("post-commit");
        assert!(post.contains(URL_KEY));
        assert!(post.contains(LOG_FILE));
        assert_eq!(repair(dir.path()).expect("second repair"), 3);
    }

    #[test]
    fn a_hook_pointing_at_a_missing_binary_is_reported_until_rewritten() {
        let dir = repo();
        let hooks = dir.path().join(".git/hooks");
        std::fs::write(
            hooks.join("pre-commit"),
            "#!/bin/sh\nif [ -x /opt/gone/versions/1/mhc ]; then /opt/gone/versions/1/mhc --memory-hook pre-commit || exit 1; fi\n",
        )
        .expect("old hook");
        assert_eq!(
            broken_hooks(dir.path()),
            ["pre-commit (/opt/gone/versions/1/mhc)"]
        );
        let launcher = std::env::current_exe().expect("exe");
        assert_eq!(write_hooks(dir.path(), &launcher).expect("write"), 3);
        let launcher_named_mhc = dir.path().join("mhc");
        std::fs::write(&launcher_named_mhc, "").expect("launcher");
        write_hooks(dir.path(), &launcher_named_mhc).expect("write");
        assert!(broken_hooks(dir.path()).is_empty());
        let text = std::fs::read_to_string(hooks.join("pre-commit")).expect("hook");
        assert!(text.contains(MARKER));
        assert!(text.contains("--memory-hook pre-commit"));
    }

    /// `git commit -a` hands the hook a temporary index; the repository's own index is still clean.
    #[cfg(unix)]
    #[test]
    fn the_pre_commit_hook_checks_the_index_git_hands_it() {
        use std::os::unix::fs::PermissionsExt;
        const AS_HOOK: &str = "MHC_TEST_AS_PRE_COMMIT_HOOK";
        if std::env::var_os(AS_HOOK).is_some() {
            let cwd = std::env::current_dir().expect("cwd");
            let run = run_hook(&args(&["--memory-hook", "pre-commit"]), &cwd);
            eprintln!("{}", run.stderr.join("\n"));
            std::process::exit(run.code);
        }
        let dir = repo();
        let note = "notes/release.md";
        stage(
            dir.path(),
            note,
            "---\ndescription: How releases are cut\n---\nFrom main.\n",
        );
        assert!(
            git(dir.path(), &["commit", "-q", "-m", "first"])
                .expect("git")
                .success
        );
        let hook = dir.path().join(".git/hooks/pre-commit");
        std::fs::create_dir_all(hook.parent().expect("parent")).expect("hooks");
        let test_program = shell_quote(&std::env::current_exe().expect("test program"));
        std::fs::write(
            &hook,
            format!(
                "#!/bin/sh\nexec {test_program} --exact git_hooks::tests::the_pre_commit_hook_checks_the_index_git_hands_it --nocapture\n"
            ),
        )
        .expect("hook");
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        std::fs::write(dir.path().join(note), "no frontmatter\n").expect("edit");

        let commit = std::process::Command::new("git")
            .args(["commit", "-q", "-a", "-m", "second"])
            .current_dir(dir.path())
            .env(AS_HOOK, "1")
            .output()
            .expect("git commit");
        assert!(!commit.status.success(), "{commit:?}");
        assert!(
            String::from_utf8_lossy(&commit.stderr).contains(note),
            "{commit:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rewritten_hooks_refuse_an_invalid_note_and_skip_the_mirror_when_unset() {
        let dir = repo();
        let script = dir.path().join("fake-mhc");
        std::fs::write(
            &script,
            "#!/bin/sh\necho 'notes/bad.md: missing description' >&2\nexit 1\n",
        )
        .expect("fake launcher");
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }
        write_hooks(dir.path(), &script).expect("write");
        stage(dir.path(), "notes/bad.md", "no frontmatter\n");
        let commit = std::process::Command::new("git")
            .args(["commit", "-q", "-m", "manual"])
            .current_dir(dir.path())
            .output()
            .expect("git commit");
        assert!(!commit.status.success(), "the pre-commit hook refuses");

        std::fs::write(&script, "#!/bin/sh\nexit 0\n").expect("passing launcher");
        let commit = std::process::Command::new("git")
            .args(["commit", "-q", "-m", "manual"])
            .current_dir(dir.path())
            .output()
            .expect("git commit");
        assert!(commit.status.success(), "{commit:?}");
        assert!(
            !dir.path().join(".git").join(LOG_FILE).exists(),
            "no mirror configured, so post-commit pushes nothing"
        );
    }
}
