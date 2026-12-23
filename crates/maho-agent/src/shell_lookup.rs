//! Where the shells are: the one bash and PowerShell lookup of every shell runner in the workspace.
//!
//! DIVERGENCE(packages/coding-agent/src/utils/shell.ts, packages/agent/src/harness/env/nodejs.ts):
//! upstream asks `where` on Windows, which searches the current directory first, lists the WSL
//! launchers and answers in the console code page. This port reads the known install locations and
//! `PATH` itself, never takes a program from the current directory and never picks WSL on its own.

use maho_support::program::{ProgramSearch, find_program, windows_path_entries};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Environment variable that names the bash to use, before any lookup.
pub const GIT_BASH_PATH_ENV: &str = "SENPI_GIT_BASH_PATH";

/// Variables an MSYS2 login shell (`bash -l`) needs to stay in the directory it is started in and to
/// keep the Windows `PATH`. Git for Windows does both without them. A value already set wins.
pub const MSYS_LOGIN_SHELL_ENV: [(&str, &str); 2] =
    [("CHERE_INVOKING", "1"), ("MSYS2_PATH_TYPE", "inherit")];

/// What the Windows lookup reads from the machine. Paths are text, so tests run on every host.
pub struct WindowsSearch<'a> {
    pub env: &'a dyn Fn(&str) -> Option<OsString>,
    /// The current directory, whose files are never used.
    pub cwd: &'a str,
    /// Whether a path is an existing file.
    pub exists: &'a dyn Fn(&str) -> bool,
}

/// Which step of [`find_windows_bash`] found the shell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BashSource {
    ProgramFiles,
    ProgramFilesX86,
    /// Git for Windows installed for one user.
    PerUser,
    Scoop,
    /// `PATH`: a `bash.exe`, or the one that belongs to a `git.exe`.
    Path,
}

/// Outcome of [`find_windows_bash`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BashSearch {
    pub found: Option<(String, BashSource)>,
    /// The install locations looked at and the `bash.exe` files met on `PATH`, in order.
    pub checked: Vec<String>,
    /// A WSL launcher was met and skipped.
    pub skipped_wsl: bool,
}

impl BashSearch {
    /// The shell found, or the message for the user. `shell_path_option` says how the caller's user
    /// names a shell explicitly.
    pub fn shell(&self, shell_path_option: &str) -> Result<&str, String> {
        if let Some((bash, _)) = &self.found {
            return Ok(bash);
        }
        let searched: Vec<String> = self
            .checked
            .iter()
            .map(|path| format!("  {path}"))
            .collect();
        let mut message = format!(
            "No bash shell found. Options:\n  1. Install Git for Windows: https://git-scm.com/download/win\n  2. Add your bash to PATH (Cygwin, MSYS2, etc.)\n  3. {shell_path_option}\n\nSearched Git Bash in:\n{}",
            searched.join("\n")
        );
        if self.skipped_wsl {
            message.push_str(
                "\n\nWSL bash was found but is not used automatically. Set \"shellPath\" to use it.",
            );
        }
        Err(message)
    }
}

/// The shell named by [`GIT_BASH_PATH_ENV`], used as given; `Err` when it names a missing file.
pub fn configured_bash(
    env: &dyn Fn(&str) -> Option<OsString>,
    exists: &dyn Fn(&str) -> bool,
) -> Option<Result<String, String>> {
    let path = env(GIT_BASH_PATH_ENV).filter(|path| !path.is_empty())?;
    let path = path.to_string_lossy().into_owned();
    Some(if exists(&path) {
        Ok(path)
    } else {
        Err(format!(
            "{GIT_BASH_PATH_ENV} points to a missing shell: {path}"
        ))
    })
}

/// Find a bash on Windows: Git for Windows for all users, then for this user, then the Git that
/// `PATH` names, then scoop's, then any other `bash.exe` on `PATH` that is not a WSL launcher.
pub fn find_windows_bash(search: &WindowsSearch<'_>) -> BashSearch {
    let var = |name: &str| {
        (search.env)(name)
            .filter(|value| !value.is_empty())
            .map(|value| value.to_string_lossy().into_owned())
    };
    // A program started with a reduced environment can lack the ProgramFiles variables.
    let mut locations = vec![
        (
            var("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".to_owned()) + r"\Git",
            BashSource::ProgramFiles,
        ),
        (
            var("ProgramFiles(x86)").unwrap_or_else(|| r"C:\Program Files (x86)".to_owned())
                + r"\Git",
            BashSource::ProgramFilesX86,
        ),
    ];
    if let Some(local) = var("LOCALAPPDATA") {
        locations.push((local + r"\Programs\Git", BashSource::PerUser));
    }
    let directories = searched_directories(search);
    locations.extend(
        directories
            .iter()
            .filter(|dir| (search.exists)(&format!(r"{dir}\git.exe")))
            .filter_map(|dir| git_root(dir))
            .map(|root| (root.to_owned(), BashSource::Path)),
    );
    if let Some(home) = var("USERPROFILE") {
        locations.push((home + r"\scoop\apps\git\current", BashSource::Scoop));
    }

    let mut result = BashSearch::default();
    for (root, source) in locations {
        let bash = format!(r"{root}\bin\bash.exe");
        if result.checked.contains(&bash) {
            continue;
        }
        result.checked.push(bash.clone());
        if (search.exists)(&bash) {
            result.found = Some((bash, source));
            return result;
        }
    }
    for dir in &directories {
        let bash = format!(r"{dir}\bash.exe");
        if result.checked.contains(&bash) || !(search.exists)(&bash) {
            continue;
        }
        result.checked.push(bash.clone());
        if is_wsl_launcher(&bash) {
            result.skipped_wsl = true;
            continue;
        }
        result.found = Some((bash, BashSource::Path));
        return result;
    }
    result
}

/// The first `file_name` (with its extension) on `PATH`, never one from the current directory.
pub fn find_on_windows_path(file_name: &str, search: &WindowsSearch<'_>) -> Option<String> {
    searched_directories(search)
        .into_iter()
        .map(|dir| format!(r"{dir}\{file_name}"))
        .find(|path| (search.exists)(path))
}

/// Git's own shell for the `bin\bash.exe` launcher of a Git installation, when it has one.
///
/// The launcher may exit before the shell, losing the live tree root needed to end descendants
/// that hold stdout and stderr open.
pub fn shell_behind_git_launcher(bash: &str, exists: &dyn Fn(&str) -> bool) -> String {
    bash.strip_suffix(r"\bin\bash.exe")
        .map(|root| format!(r"{root}\usr\bin\bash.exe"))
        .filter(|shell| exists(shell))
        .unwrap_or_else(|| bash.to_owned())
}

/// [`find_windows_bash`] on this machine.
pub fn find_system_windows_bash() -> BashSearch {
    with_system_search(find_windows_bash)
}

/// [`find_on_windows_path`] on this machine.
pub fn find_on_system_windows_path(file_name: &str) -> Option<String> {
    with_system_search(|search| find_on_windows_path(file_name, search))
}

/// `/bin/bash`, else the bash on `PATH`.
pub fn find_system_unix_bash() -> Option<String> {
    if Path::new("/bin/bash").exists() {
        return Some("/bin/bash".to_owned());
    }
    let bash = find_program(
        "bash",
        &ProgramSearch {
            env: &|name| std::env::var_os(name),
            cwd: &current_directory(),
            windows: false,
        },
    )?;
    Some(bash.to_string_lossy().into_owned())
}

fn with_system_search<T>(find: impl FnOnce(&WindowsSearch<'_>) -> T) -> T {
    find(&WindowsSearch {
        env: &|name| std::env::var_os(name),
        cwd: &current_directory().to_string_lossy(),
        exists: &|path| Path::new(path).is_file(),
    })
}

/// Empty when the directory is gone: then it holds no program either.
fn current_directory() -> PathBuf {
    std::env::current_dir().unwrap_or_default()
}

/// The absolute `PATH` directories without a trailing separator. Empty and relative entries mean the
/// current directory or one below it, so a repository could supply the program through them; an
/// absolute entry below it is the user's own choice.
fn searched_directories(search: &WindowsSearch<'_>) -> Vec<String> {
    let cwd = comparable_directory(search.cwd);
    windows_path_entries(search.env)
        .into_iter()
        .map(|dir| dir.to_string_lossy().into_owned())
        .filter(|dir| is_absolute_windows_path(dir) && comparable_directory(dir) != cwd)
        .map(|dir| dir.trim_end_matches(['\\', '/']).to_owned())
        .collect()
}

fn is_absolute_windows_path(path: &str) -> bool {
    let is_separator = |byte: &u8| matches!(byte, b'\\' | b'/');
    match path.as_bytes() {
        [drive, b':', separator, ..] => drive.is_ascii_alphabetic() && is_separator(separator),
        [first, second, ..] => is_separator(first) && is_separator(second),
        _ => false,
    }
}

fn comparable_directory(path: &str) -> String {
    let path = path.replace('/', "\\").to_lowercase();
    let mut path = path.as_str();
    while let Some(shorter) = path.strip_suffix(r"\.").or_else(|| path.strip_suffix('\\')) {
        path = shorter;
    }
    path.to_owned()
}

/// The installation a `git.exe` directory belongs to: Git puts `cmd` or `bin` on `PATH`.
fn git_root(dir: &str) -> Option<&str> {
    let (root, name) = dir.rsplit_once(['\\', '/'])?;
    (name.eq_ignore_ascii_case("cmd") || name.eq_ignore_ascii_case("bin")).then_some(root)
}

/// The `bash.exe` files Windows ships to start WSL.
pub fn is_wsl_launcher(path: &str) -> bool {
    let normalized = path.replace('/', "\\").to_ascii_lowercase();
    normalized.contains(r"\windows\system32\")
        || normalized.contains(r"\windows\sysnative\")
        || normalized.contains(r"\microsoft\windowsapps\")
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPO: &str = r"C:\work\repo";
    const SYSTEM32_BASH: &str = r"C:\Windows\System32\bash.exe";

    /// A Windows machine with these variables and files, started in [`REPO`].
    fn on_machine<T>(
        vars: &[(&str, &str)],
        files: &[&str],
        find: impl FnOnce(&WindowsSearch<'_>) -> T,
    ) -> T {
        find(&WindowsSearch {
            env: &|name| {
                vars.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| OsString::from(value))
            },
            cwd: REPO,
            exists: &|path| files.contains(&path),
        })
    }

    fn found(vars: &[(&str, &str)], files: &[&str]) -> Option<(String, BashSource)> {
        on_machine(vars, files, find_windows_bash).found
    }

    #[test]
    fn per_user_git_is_chosen_over_wsl() {
        let git = r"C:\Users\me\AppData\Local\Programs\Git\bin\bash.exe";
        assert_eq!(
            found(
                &[
                    ("ProgramFiles", r"C:\Program Files"),
                    ("LOCALAPPDATA", r"C:\Users\me\AppData\Local"),
                    ("PATH", r"C:\Windows\System32"),
                ],
                &[SYSTEM32_BASH, git],
            ),
            Some((git.to_owned(), BashSource::PerUser))
        );
    }

    #[test]
    fn install_locations_are_tried_in_order() {
        let vars = [
            ("ProgramFiles", r"D:\Programs"),
            ("ProgramFiles(x86)", r"D:\Programs32"),
            ("LOCALAPPDATA", r"C:\Users\me\AppData\Local"),
        ];
        let all = [
            (r"D:\Programs\Git\bin\bash.exe", BashSource::ProgramFiles),
            (
                r"D:\Programs32\Git\bin\bash.exe",
                BashSource::ProgramFilesX86,
            ),
            (
                r"C:\Users\me\AppData\Local\Programs\Git\bin\bash.exe",
                BashSource::PerUser,
            ),
        ];
        for (index, (path, source)) in all.iter().enumerate() {
            let files: Vec<&str> = all[index..].iter().map(|(path, _)| *path).collect();
            assert_eq!(found(&vars, &files), Some(((*path).to_owned(), *source)));
        }
    }

    #[test]
    fn default_program_files_are_searched_without_the_variables() {
        let git = r"C:\Program Files\Git\bin\bash.exe";
        assert_eq!(
            found(&[], &[git]),
            Some((git.to_owned(), BashSource::ProgramFiles))
        );
    }

    #[test]
    fn wsl_only_machine_gets_an_error_that_says_what_to_do() {
        for launcher in [
            SYSTEM32_BASH,
            r"C:\Windows\Sysnative\bash.exe",
            r"C:\Users\me\AppData\Local\Microsoft\WindowsApps\bash.exe",
        ] {
            let dir = launcher.strip_suffix(r"\bash.exe").expect("launcher");
            let search = on_machine(&[("PATH", dir)], &[launcher], find_windows_bash);
            assert_eq!(search.found, None, "{launcher}");
            assert!(search.skipped_wsl, "{launcher}");
            let message = search
                .shell("Set shellPath in settings.json")
                .expect_err("no usable bash");
            for part in [
                "Install Git for Windows",
                "3. Set shellPath in settings.json",
                r"C:\Program Files\Git\bin\bash.exe",
                "Set \"shellPath\" to use it.",
            ] {
                assert!(message.contains(part), "{part}: {message}");
            }
        }
    }

    #[test]
    fn wsl_is_not_mentioned_when_there_is_none() {
        let search = on_machine(&[], &[], find_windows_bash);
        let message = search.shell("Set it").expect_err("no bash");
        assert!(!message.contains("WSL"), "{message}");
    }

    #[test]
    fn programs_in_the_current_directory_are_ignored() {
        let files = [
            r"C:\work\repo\bash.exe",
            r"C:\work\repo\.\bash.exe",
            r"C:\work\repo\pwsh.exe",
            r".\bash.exe",
            r".\pwsh.exe",
            r"bash.exe",
            r"tools\bash.exe",
            r"\bash.exe",
        ];
        for path in [
            "",
            ";",
            ".",
            "tools",
            r"\",
            "C:",
            r"C:\work\repo",
            "c:/Work/Repo/",
            r"C:\work\repo\.",
        ] {
            assert_eq!(found(&[("PATH", path)], &files), None, "{path:?}");
            assert_eq!(
                on_machine(&[("PATH", path)], &files, |search| {
                    find_on_windows_path("pwsh.exe", search)
                }),
                None,
                "{path:?}"
            );
        }
    }

    #[test]
    fn path_scan_goes_past_the_current_directory_and_wsl() {
        let msys = r"D:\msys64\usr\bin\bash.exe";
        assert_eq!(
            found(
                &[(
                    "Path",
                    r#".;C:\work\repo;C:\Windows\System32;"D:\msys64\usr\bin\""#
                )],
                &[r"C:\work\repo\bash.exe", SYSTEM32_BASH, msys],
            ),
            Some((msys.to_owned(), BashSource::Path))
        );
    }

    #[test]
    fn non_ascii_install_paths_are_found() {
        let per_user = r"C:\사용자\홍길동\AppData\Local\Programs\Git\bin\bash.exe";
        assert_eq!(
            found(
                &[("LOCALAPPDATA", r"C:\사용자\홍길동\AppData\Local")],
                &[per_user]
            ),
            Some((per_user.to_owned(), BashSource::PerUser))
        );
        let on_path = r"C:\도구\bash.exe";
        assert_eq!(
            found(&[("PATH", r"C:\도구")], &[on_path]),
            Some((on_path.to_owned(), BashSource::Path))
        );
    }

    #[test]
    fn git_on_path_leads_to_its_bash() {
        for dir in ["cmd", "bin"] {
            let git = format!(r"D:\Git\{dir}\git.exe");
            let path = format!(r"C:\Windows\System32;D:\Git\{dir}\");
            assert_eq!(
                found(
                    &[("PATH", path.as_str())],
                    &[SYSTEM32_BASH, git.as_str(), r"D:\Git\bin\bash.exe"],
                ),
                Some((r"D:\Git\bin\bash.exe".to_owned(), BashSource::Path)),
                "{dir}"
            );
        }
    }

    #[test]
    fn scoop_git_is_found_behind_its_shims() {
        let bash = r"C:\Users\me\scoop\apps\git\current\bin\bash.exe";
        assert_eq!(
            found(
                &[
                    ("USERPROFILE", r"C:\Users\me"),
                    ("PATH", r"C:\Users\me\scoop\shims"),
                ],
                &[r"C:\Users\me\scoop\shims\git.exe", bash],
            ),
            Some((bash.to_owned(), BashSource::Scoop))
        );
    }

    #[test]
    fn configured_bash_is_used_as_given() {
        let configured = |value: &'static str| {
            configured_bash(
                &|name| (name == GIT_BASH_PATH_ENV).then(|| OsString::from(value)),
                &|path| path == SYSTEM32_BASH,
            )
        };
        assert_eq!(
            configured(SYSTEM32_BASH),
            Some(Ok(SYSTEM32_BASH.to_owned()))
        );
        assert_eq!(configured(""), None);
        assert_eq!(
            configured(r"D:\gone\bash.exe"),
            Some(Err(
                r"SENPI_GIT_BASH_PATH points to a missing shell: D:\gone\bash.exe".to_owned()
            ))
        );
    }

    #[test]
    fn git_launcher_is_replaced_only_by_an_existing_shell() {
        let launcher = r"C:\Program Files\Git\bin\bash.exe";
        let shell = r"C:\Program Files\Git\usr\bin\bash.exe";
        assert_eq!(
            shell_behind_git_launcher(launcher, &|path| path == shell),
            shell
        );
        assert_eq!(shell_behind_git_launcher(launcher, &|_| false), launcher);
        let msys = r"D:\msys64\usr\bin\bash.exe";
        assert_eq!(shell_behind_git_launcher(msys, &|path| path == msys), msys);
    }
}
