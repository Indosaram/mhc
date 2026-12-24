//! Port of senpi `utils/open-browser.ts`: opens a URL or file with the platform's default handler.
//!
//! No shell is involved. On Windows `cmd /c start` would parse `&`, `|` and `^` in the target.
//! Unlike senpi, a launcher that cannot be started is reported, so the caller can say why nothing
//! opened. One that starts and fails later is not seen: always show the link as well.

use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::path::Path;
use std::process::{Command, Stdio};

/// A program and the arguments that go before the target.
type Launcher = (&'static str, &'static [&'static str]);

/// No launcher could be started; one reason for each that was tried.
#[derive(Debug)]
pub struct OpenError(Vec<(&'static str, io::Error)>);

impl fmt::Display for OpenError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, (program, error)) in self.0.iter().enumerate() {
            if index > 0 {
                formatter.write_str(", ")?;
            }
            if error.kind() == io::ErrorKind::NotFound {
                write!(formatter, "{program} was not found")?;
            } else {
                write!(formatter, "{program} did not start ({error})")?;
            }
        }
        Ok(())
    }
}

impl std::error::Error for OpenError {}

/// Opens `target` with the first launcher of this system that starts, detached from this process.
pub fn open_browser(target: &str) -> Result<(), OpenError> {
    let launchers = launchers(std::env::consts::OS, is_wsl());
    open_with(target.as_ref(), launchers, spawn_detached)
}

/// [`open_browser`] for a file of this system, given by its absolute path.
pub fn open_file(path: &Path) -> Result<(), OpenError> {
    let launchers = file_launchers(std::env::consts::OS, is_wsl());
    open_with(path.as_os_str(), launchers, spawn_detached)
}

fn is_wsl() -> bool {
    maho_tui::wsl_session::is_wsl_session(
        &maho_support::utf8_env(),
        std::env::consts::OS,
        Path::new("/proc/version"),
    )
}

/// [`launchers`] without the Windows program of WSL: it starts, but cannot find a Linux path.
/// `wslview` translates the path itself.
fn file_launchers(os: &str, wsl: bool) -> impl Iterator<Item = &'static Launcher> {
    launchers(os, wsl)
        .iter()
        .filter(|(program, _)| *program != "rundll32.exe")
}

/// The launchers of `os` (`std::env::consts::OS`) in the order they are tried. WSL prefers the
/// Windows browser; a Linux one is the fallback when Windows programs cannot be started.
fn launchers(os: &str, wsl: bool) -> &'static [Launcher] {
    match os {
        "macos" => &[("/usr/bin/open", &[])],
        "windows" => &[("rundll32", &["url.dll,FileProtocolHandler"])],
        _ if wsl => &[
            ("wslview", &[]),
            ("rundll32.exe", &["url.dll,FileProtocolHandler"]),
            ("xdg-open", &[]),
            ("gio", &["open"]),
        ],
        _ => &[("xdg-open", &[]), ("gio", &["open"])],
    }
}

fn open_with(
    target: &OsStr,
    launchers: impl IntoIterator<Item = &'static Launcher>,
    mut spawn: impl FnMut(&str, &[&OsStr]) -> io::Result<()>,
) -> Result<(), OpenError> {
    let mut failures = Vec::new();
    for (program, leading) in launchers {
        let mut args: Vec<&OsStr> = leading.iter().map(OsStr::new).collect();
        args.push(target);
        match spawn(program, &args) {
            Ok(()) => return Ok(()),
            Err(error) => failures.push((*program, error)),
        }
    }
    Err(OpenError(failures))
}

fn spawn_detached(program: &str, args: &[&OsStr]) -> io::Result<()> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x00000008 | 0x00000200);
    }
    let mut child = command.spawn()?;
    // Dropping Child does not reap it; a detached waiter must not hold the CLI open.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    const URL: &str = "https://example.com/login?a=1&b=2";

    /// Opens [`URL`] where only `installed` can be started; returns the result and every attempt.
    fn attempt(
        os: &str,
        wsl: bool,
        installed: Option<&str>,
    ) -> (Result<(), OpenError>, Vec<String>) {
        let mut attempts = Vec::new();
        let result = open_with(URL.as_ref(), launchers(os, wsl), |program, args| {
            let args = args.join(OsStr::new(" "));
            attempts.push(format!("{program} {}", args.display()));
            if installed == Some(program) {
                Ok(())
            } else {
                Err(io::ErrorKind::NotFound.into())
            }
        });
        (result, attempts)
    }

    #[test]
    fn missing_linux_launchers_are_named() {
        let (result, attempts) = attempt("linux", false, None);
        assert_eq!(
            attempts,
            [format!("xdg-open {URL}"), format!("gio open {URL}")]
        );
        assert_eq!(
            result.expect_err("nothing can open the link").to_string(),
            "xdg-open was not found, gio was not found"
        );
    }

    #[test]
    fn the_first_launcher_that_starts_is_the_only_one_used() {
        for (os, wsl, installed, expected) in [
            ("linux", false, "xdg-open", vec!["xdg-open"]),
            ("linux", true, "wslview", vec!["wslview"]),
            (
                "linux",
                true,
                "rundll32.exe",
                vec!["wslview", "rundll32.exe url.dll,FileProtocolHandler"],
            ),
            ("macos", false, "/usr/bin/open", vec!["/usr/bin/open"]),
            (
                "windows",
                false,
                "rundll32",
                vec!["rundll32 url.dll,FileProtocolHandler"],
            ),
        ] {
            let (result, attempts) = attempt(os, wsl, Some(installed));
            assert!(result.is_ok(), "{installed}");
            let expected: Vec<String> = expected
                .iter()
                .map(|command| format!("{command} {URL}"))
                .collect();
            assert_eq!(attempts, expected);
        }
    }

    #[test]
    fn a_file_path_is_one_argument_whatever_it_contains() {
        let path = r"C:\a & b\x.html";
        let mut started = Vec::new();
        open_with(
            path.as_ref(),
            file_launchers("windows", false),
            |program, args| {
                started.push((program.to_owned(), args.join(OsStr::new("|"))));
                Ok(())
            },
        )
        .expect("rundll32 starts");
        assert_eq!(
            started,
            [(
                "rundll32".to_owned(),
                OsString::from(format!("url.dll,FileProtocolHandler|{path}"))
            )]
        );
    }

    #[test]
    fn a_linux_file_is_not_given_to_a_windows_program_on_wsl() {
        let programs: Vec<&str> = file_launchers("linux", true)
            .map(|(program, _)| *program)
            .collect();
        assert_eq!(programs, ["wslview", "xdg-open", "gio"]);
    }

    #[test]
    fn wsl_without_windows_programs_falls_back_to_the_linux_browser() {
        let mut attempts = Vec::new();
        open_with(URL.as_ref(), launchers("linux", true), |program, _| {
            attempts.push(program.to_owned());
            match program {
                "xdg-open" => Ok(()),
                // Interop is off: the program exists and cannot be executed.
                "rundll32.exe" => Err(io::ErrorKind::PermissionDenied.into()),
                _ => Err(io::ErrorKind::NotFound.into()),
            }
        })
        .expect("xdg-open starts");
        assert_eq!(attempts, ["wslview", "rundll32.exe", "xdg-open"]);
    }

    #[test]
    fn a_launcher_that_does_not_start_is_an_error() {
        let directory = tempfile::tempdir().expect("directory");
        let missing = directory.path().join("missing");
        let error = spawn_detached(missing.to_str().expect("UTF-8 path"), &[OsStr::new(URL)])
            .expect_err("the program does not exist");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }
}
