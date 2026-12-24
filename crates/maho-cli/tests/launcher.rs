//! The installed launcher and its payload end together: signals sent to the pid the user started reach
//! the payload, and the launcher ends the way the payload did. On Linux they are one process, on macOS
//! three; the contract is the same. The payload is a shell script.

use std::io::BufRead;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::Duration;

use nix::sys::signal::{SigHandler, Signal, kill, signal};
use nix::unistd::Pid;

use crate::native_update_support::{
    Fixture, copy_file_cheap, fixture, install_versioned, launcher,
};

const BOUND: Duration = Duration::from_secs(60);
/// Runs until its standard input ends, with the default action for every signal.
const PLAIN: &str = "#!/bin/sh\necho \"ready $$ $PPID\"\nexec cat\n";
/// Cleans up on SIGTERM and returns a code of its own, like mhc.
const HANDLES_TERM: &str = "#!/bin/sh
exec 3<&0
cat <&3 &
trap 'kill $!; wait $!; exit 43' TERM
echo \"ready $$ $PPID\"
wait
";

struct Started {
    launcher: Child,
    payload: Pid,
    payload_parent: Pid,
    lines: Receiver<String>,
    /// Open until the test is over; a payload that is left behind ends with it.
    _stdin: ChildStdin,
    _fixture: Fixture,
}

/// The signal state the launcher starts with, whatever this test run inherited.
#[derive(Clone, Copy)]
struct Start {
    hangup: SigHandler,
    own_session: bool,
}

const NORMAL: Start = Start {
    hangup: SigHandler::SigDfl,
    own_session: false,
};

/// Installs `script` as the payload, starts the launcher and waits until the payload runs.
fn start(script: &str, begin: Start, environment: &[(&str, &str)]) -> Started {
    let fx = fixture();
    let package = fx.dir.path().join("package");
    std::fs::create_dir(&package).expect("package directory");
    let payload = package.join("mhc");
    std::fs::write(&payload, script).expect("payload");
    std::fs::set_permissions(&payload, std::fs::Permissions::from_mode(0o755))
        .expect("payload mode");
    copy_file_cheap(
        std::path::Path::new(env!("CARGO_BIN_EXE_mhc-launcher")),
        &package.join("mhc-launcher"),
    )
    .expect("launcher");
    install_versioned(&fx, "1.0.0", &package, None);

    let mut command = Command::new(launcher(&fx));
    command
        .env_remove("MHC_LAUNCHER_DISCLAIMED")
        .env_remove("MAHO_MACOS_INHERIT_TCC")
        .envs(environment.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // SAFETY: the closure only makes system calls that are allowed between fork and exec, and the
    // actions it sets run no code.
    #[allow(unsafe_code)]
    unsafe {
        command.pre_exec(move || {
            signal(Signal::SIGHUP, begin.hangup)?;
            signal(Signal::SIGINT, SigHandler::SigDfl)?;
            signal(Signal::SIGTERM, SigHandler::SigDfl)?;
            if begin.own_session {
                nix::unistd::setsid()?;
            }
            Ok(())
        });
    }
    let mut child = command.spawn().expect("start the launcher");
    let stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let (sender, lines) = channel();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout).lines() {
            if sender.send(line.expect("read stdout")).is_err() {
                return;
            }
        }
    });
    let ready = lines.recv_timeout(BOUND).expect("the payload starts");
    let mut pids = ready
        .strip_prefix("ready ")
        .expect("the ready line")
        .split(' ')
        .map(|pid| Pid::from_raw(pid.parse().expect("a pid")));
    Started {
        launcher: child,
        payload: pids.next().expect("the payload's pid"),
        payload_parent: pids.next().expect("the parent's pid"),
        lines,
        _stdin: stdin,
        _fixture: fx,
    }
}

impl Started {
    fn pid(&self) -> Pid {
        Pid::from_raw(i32::try_from(self.launcher.id()).expect("a pid"))
    }

    /// Waits until every process that holds the output pipe is gone, the payload included, and returns
    /// how the launcher ended.
    fn end(&mut self) -> ExitStatus {
        assert_eq!(
            self.lines.recv_timeout(BOUND),
            Err(RecvTimeoutError::Disconnected),
            "the payload outlives its launcher"
        );
        self.launcher.wait().expect("wait for the launcher")
    }
}

#[test]
fn a_signal_to_the_launcher_ends_the_payload_and_shows_in_the_exit_status() {
    for sent in [Signal::SIGTERM, Signal::SIGHUP, Signal::SIGINT] {
        let mut started = start(PLAIN, NORMAL, &[]);
        kill(started.pid(), sent).unwrap();
        assert_eq!(started.end().signal(), Some(sent as i32), "{sent}");
    }
}

#[test]
fn an_interrupt_reaches_the_payload_without_a_terminal() {
    let begin = Start {
        own_session: true,
        ..NORMAL
    };
    let mut started = start(PLAIN, begin, &[]);
    kill(started.pid(), Signal::SIGINT).unwrap();
    assert_eq!(started.end().signal(), Some(Signal::SIGINT as i32));
}

#[test]
fn the_launcher_returns_the_code_of_a_payload_that_handles_the_signal() {
    let mut started = start(HANDLES_TERM, NORMAL, &[]);
    kill(started.pid(), Signal::SIGTERM).unwrap();
    assert_eq!(started.end().code(), Some(43));
}

#[test]
fn a_hangup_stays_ignored_under_nohup() {
    let begin = Start {
        hangup: SigHandler::SigIgn,
        ..NORMAL
    };
    let mut started = start(PLAIN, begin, &[]);
    kill(started.pid(), Signal::SIGHUP).unwrap();
    kill(started.payload, Signal::SIGHUP).unwrap();
    kill(started.pid(), Signal::SIGTERM).unwrap();
    assert_eq!(started.end().signal(), Some(Signal::SIGTERM as i32));
}

/// The restarted copy is what makes the launcher responsible instead of the terminal, so without it the
/// payload is a direct child.
#[cfg(target_os = "macos")]
#[test]
fn the_opt_out_starts_the_payload_without_the_restarted_copy() {
    let opt_out = [("MAHO_MACOS_INHERIT_TCC", "1")];
    for (environment, direct) in [(&opt_out[..0], false), (&opt_out[..], true)] {
        let mut started = start(PLAIN, NORMAL, environment);
        assert_eq!(started.payload_parent == started.pid(), direct);
        kill(started.pid(), Signal::SIGTERM).unwrap();
        assert_eq!(started.end().signal(), Some(Signal::SIGTERM as i32));
    }
}

/// Elsewhere the payload takes the launcher's place.
#[cfg(not(target_os = "macos"))]
#[test]
fn the_payload_keeps_the_pid_of_the_launcher() {
    let started = start(PLAIN, NORMAL, &[]);
    assert_eq!(started.payload, started.pid());
    assert_eq!(
        started.payload_parent,
        Pid::from_raw(i32::try_from(std::process::id()).unwrap())
    );
}
