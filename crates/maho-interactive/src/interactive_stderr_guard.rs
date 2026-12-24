use maho_core::{
    config::get_debug_log_path,
    output_guard::{restore_stderr, take_over_stderr},
    sensitive_output::redact_sensitive_output,
};
use std::{
    io::{self, Write},
    path::Path,
    sync::Arc,
};

pub fn append_hidden_interactive_stderr(
    path: &Path,
    text: &str,
    timestamp: &str,
) -> io::Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    let redacted = redact_sensitive_output(text);
    write!(
        file,
        "[{timestamp}] hidden stderr while TUI active\n{redacted}{}",
        if redacted.ends_with('\n') { "" } else { "\n" }
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn timestamp() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// What libraries and children write to fd 1 and fd 2 themselves, which no Rust writer sees. Unix
/// only, like senpi's `stderr-fd-redirect.ts` (#2284) and `stdout-fd-redirect.ts` (#2815).
#[cfg(unix)]
mod native_output {
    use super::{append_hidden_interactive_stderr, timestamp};
    use maho_tui::{
        fd_redirect::{
            StderrFdRedirect, StderrSlot, StdoutFdRedirect, StdoutSlot, redirect_stderr_fd,
            redirect_stdout_fd,
        },
        process_stdio::stdout_is_terminal,
    };
    use std::{
        fs::OpenOptions,
        io::{self, Write},
        os::unix::fs::FileExt,
        path::Path,
        sync::{
            Mutex, MutexGuard, PoisonError,
            mpsc::{RecvTimeoutError, Sender, channel},
        },
        time::Duration,
    };

    /// Hidden output above this size is dropped, so a child printing forever cannot fill the disk.
    const HIDDEN_OUTPUT_LOG_MAX_BYTES: u64 = 32 * 1024 * 1024;
    /// The most recent hidden output kept when the cap is hit.
    const HIDDEN_OUTPUT_LOG_KEPT_TAIL_BYTES: u64 = 256 * 1024;
    const HIDDEN_OUTPUT_CAP_CHECK: Duration = Duration::from_secs(5);

    struct Capture {
        stdout: Option<StdoutFdRedirect<StdoutSlot>>,
        stderr: Option<StderrFdRedirect<StderrSlot>>,
        /// Dropping it ends the size checks.
        _cap: Option<Sender<()>>,
    }

    static CAPTURE: Mutex<Option<Capture>> = Mutex::new(None);

    /// Released from drop guards, possibly while unwinding, so a poisoned lock is taken as it is.
    fn capture() -> MutexGuard<'static, Option<Capture>> {
        CAPTURE.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Points fd 2, and fd 1 when it is the screen, at the debug log. A descriptor stays where it is
    /// when the log cannot be written.
    pub(super) fn take_over(log: &Path) {
        let mut capture = capture();
        if capture.is_some() {
            return;
        }
        let announced =
            |text: &str| append_hidden_interactive_stderr(log, text, &timestamp()).is_ok();
        let stderr =
            announced("native stderr (fd 2) captured below until the TUI releases the terminal")
                .then(|| redirect_stderr_fd(log))
                .flatten();
        // A piped stdout is some caller's protocol and stays as it is.
        let stdout = (stdout_is_terminal()
            && announced(
                "native stdout (fd 1) writes outside the TUI captured below until it releases the terminal",
            ))
        .then(|| redirect_stdout_fd(log))
        .flatten();
        if stdout.is_none() && stderr.is_none() {
            return;
        }
        let capped = log.to_owned();
        *capture = Some(Capture {
            stdout,
            stderr,
            _cap: repeat_until_dropped(HIDDEN_OUTPUT_CAP_CHECK, move || {
                // Best effort: a failed check is tried again at the next one.
                let _ = cap_hidden_output_log(&capped, HIDDEN_OUTPUT_LOG_MAX_BYTES);
            }),
        });
    }

    /// Puts both descriptors back; does nothing when they are.
    pub(super) fn restore() {
        let Some(mut released) = capture().take() else {
            return;
        };
        if let Some(stdout) = &mut released.stdout {
            stdout.restore();
        }
        if let Some(stderr) = &mut released.stderr {
            stderr.restore();
        }
    }

    /// Runs `work` every `period` on a thread of its own until the returned sender is dropped.
    pub(super) fn repeat_until_dropped(
        period: Duration,
        mut work: impl FnMut() + Send + 'static,
    ) -> Option<Sender<()>> {
        let (running, stopped) = channel();
        std::thread::Builder::new()
            .name("hidden-output-cap".to_owned())
            .spawn(move || {
                while stopped.recv_timeout(period) == Err(RecvTimeoutError::Timeout) {
                    work();
                }
            })
            .ok()?;
        Some(running)
    }

    /// senpi `capHiddenOutputLog`: past `max_bytes` the log is cut back to its most recent tail behind
    /// one marker line. The descriptors on it append, so they go on at the new end. Returns whether it cut.
    pub(super) fn cap_hidden_output_log(log: &Path, max_bytes: u64) -> io::Result<bool> {
        let mut file = match OpenOptions::new().read(true).append(true).open(log) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            opened => opened?,
        };
        let size = file.metadata()?.len();
        if size <= max_bytes {
            return Ok(false);
        }
        let keep = HIDDEN_OUTPUT_LOG_KEPT_TAIL_BYTES.min(max_bytes);
        let mut tail = vec![0; usize::try_from(keep).map_err(io::Error::other)?];
        match file.read_exact_at(&mut tail, size - keep) {
            // Another session cut the same log meanwhile.
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
            read => read?,
        }
        let mut kept = format!(
            "[{}] debug log cut at {size} bytes (cap {max_bytes}); the last {keep} bytes follow\n",
            timestamp()
        )
        .into_bytes();
        kept.append(&mut tail);
        file.set_len(0)?;
        file.write_all(&kept)?;
        Ok(true)
    }
}

pub fn take_over_interactive_stderr() {
    take_over_stderr(
        Some(Arc::new(|text| {
            if let Err(error) = append_hidden_interactive_stderr(
                Path::new(&get_debug_log_path()),
                text,
                &timestamp(),
            ) {
                // The existing output guard catches a failed diagnostic sink and emits its redacted fallback.
                std::panic::resume_unwind(Box::new(error));
            }
        })),
        Some(Arc::new(redact_sensitive_output)),
    );
    #[cfg(unix)]
    native_output::take_over(Path::new(&get_debug_log_path()));
}

pub fn restore_interactive_stderr() {
    #[cfg(unix)]
    native_output::restore();
    restore_stderr();
}

#[cfg(test)]
mod direct_stderr_tests {
    /// senpi routes every interactive diagnostic through `process.stderr`/`console`, which the
    /// guard intercepts. In Rust a bare `eprintln!` writes fd 2 behind the guard, so interactive
    /// sources must go through `maho_write_stderr`.
    #[test]
    fn interactive_sources_never_write_stderr_directly() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut pending = vec![root];
        let mut offenders = Vec::new();
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(&dir).expect("read src dir") {
                let path = entry.expect("dir entry").path();
                if path.is_dir() {
                    pending.push(path);
                    continue;
                }
                if path.extension().is_none_or(|ext| ext != "rs") {
                    continue;
                }
                let source = std::fs::read_to_string(&path).expect("read source");
                let production = source.split("#[cfg(test)]").next().unwrap_or_default();
                for (index, line) in production.lines().enumerate() {
                    let code = line.trim_start();
                    if code.starts_with("//") {
                        continue;
                    }
                    if ["eprintln!(", "eprint!(", "dbg!(", "io::stderr()"]
                        .iter()
                        .any(|needle| code.contains(needle))
                    {
                        offenders.push(format!("{}:{}", path.display(), index + 1));
                    }
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "direct stderr writes bypass the interactive guard: {offenders:?}"
        );
    }
}

#[cfg(all(test, unix))]
mod native_output_tests {
    use super::{native_output::*, *};
    use std::{
        process::{Command, Output, Stdio},
        sync::mpsc::{RecvTimeoutError, channel},
        time::Duration,
    };

    const CHILD: &str = "MHC_NATIVE_OUTPUT_TEST_CHILD";

    fn is_child() -> bool {
        std::env::var_os(CHILD).is_some()
    }

    /// Runs this module's test `name` as a process whose descriptors and log are its own.
    fn run_child(name: &str) -> Output {
        let home = tempfile::tempdir().expect("home");
        let (_, module) = module_path!().split_once("::").expect("module path");
        let output = Command::new(std::env::current_exe().expect("test binary"))
            .arg(format!("{module}::{name}"))
            .args(["--exact", "--nocapture"])
            .env(CHILD, "1")
            .env("HOME", home.path())
            .env("MAHO_CODING_AGENT_DIR", home.path().join("agent"))
            .stdin(Stdio::null())
            .output()
            .expect("run child");
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    /// A child with inherited descriptors writes `<word>-out` to fd 1 and `<word>-err` to fd 2.
    fn say(word: &str) {
        let status = Command::new("/bin/sh")
            .args(["-c", "echo \"$1-out\"; echo \"$1-err\" >&2", "sh", word])
            .status()
            .expect("run sh");
        assert!(status.success());
    }

    fn log() -> String {
        std::fs::read_to_string(get_debug_log_path()).expect("debug log")
    }

    #[test]
    fn native_stderr_goes_to_the_log_until_the_terminal_is_released() {
        if is_child() {
            say("before");
            take_over_interactive_stderr();
            take_over_interactive_stderr();
            say("hidden");
            io::stderr().write_all(b"hidden-direct\n").expect("write");
            restore_interactive_stderr();
            say("released");
            restore_interactive_stderr();
            say("after");
            let log = log();
            assert!(log.contains("hidden-err") && log.contains("hidden-direct"));
            for visible in ["before-err", "released-err", "after-err", "hidden-out"] {
                assert!(!log.contains(visible), "{visible}: {log}");
            }
            return;
        }
        let output = run_child("native_stderr_goes_to_the_log_until_the_terminal_is_released");
        let stderr = String::from_utf8_lossy(&output.stderr);
        for visible in ["before-err", "released-err", "after-err"] {
            assert!(stderr.contains(visible), "{visible}: {stderr}");
        }
        assert!(!stderr.contains("hidden"), "{stderr}");
        // This stdout is a pipe: some caller's protocol, not the screen.
        assert!(String::from_utf8_lossy(&output.stdout).contains("hidden-out"));
    }

    #[test]
    fn a_panic_while_stderr_is_captured_is_still_reported() {
        if is_child() {
            struct Release;
            impl Drop for Release {
                fn drop(&mut self) {
                    restore_interactive_stderr();
                }
            }
            let payload = std::panic::catch_unwind(|| {
                let _release = Release;
                take_over_interactive_stderr();
                panic!("the render loop broke")
            })
            .expect_err("panic");
            let report = maho_core::output_guard::report_uncaught_panic(payload.as_ref())
                .expect("the hidden panic is reported");
            writeln!(io::stderr(), "{report}").expect("report");
            assert!(log().contains("the render loop broke"));
            return;
        }
        let output = run_child("a_panic_while_stderr_is_captured_is_still_reported");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("exiting due to uncaughtException: the render loop broke"),
            "{stderr}"
        );
    }

    #[test]
    fn a_log_past_the_cap_is_cut_back_to_its_most_recent_tail() {
        const MAX: u64 = 512 * 1024;
        let directory = tempfile::tempdir().expect("directory");
        let path = directory.path().join("debug.log");
        assert!(!cap_hidden_output_log(&path, MAX).expect("no log"));
        std::fs::write(&path, "old ".repeat(300_000) + "recent-tail-marker\n").expect("log");
        let mut held = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("descriptor on the log");

        assert!(cap_hidden_output_log(&path, MAX).expect("cut"));
        held.write_all(b"written after the cut\n").expect("write");

        let log = std::fs::read_to_string(&path).expect("log");
        assert!((log.len() as u64) < MAX);
        assert!(
            log.lines()
                .next()
                .is_some_and(|line| line.contains("debug log cut at"))
        );
        assert!(log.ends_with("recent-tail-marker\nwritten after the cut\n"));
        assert!(!cap_hidden_output_log(&path, MAX).expect("small log"));
    }

    #[test]
    fn the_size_checks_repeat_until_the_capture_ends() {
        let limit = Duration::from_secs(30);
        let (checked, checks) = channel();
        let running = repeat_until_dropped(Duration::from_millis(1), move || {
            checked.send(()).expect("test is waiting");
        })
        .expect("thread");
        checks.recv_timeout(limit).expect("first check");
        checks.recv_timeout(limit).expect("second check");
        drop(running);
        // The thread drops its end of the channel when it stops.
        let end = std::iter::repeat_with(|| checks.recv_timeout(limit)).find_map(Result::err);
        assert_eq!(end, Some(RecvTimeoutError::Disconnected));
    }
}
