use super::{PtyExit, PtySession, PtySessionOptions};
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::Duration;

#[cfg(unix)]
#[test]
fn pty_session_streams_raw_bytes_and_exit_code() {
    let output = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&output);
    let mut session = PtySession::start(
        PtySessionOptions::new("sh")
            .arg("-lc")
            .arg("printf 'hello-stream\\n'"),
        move |chunk| seen.lock().unwrap().extend_from_slice(chunk),
    )
    .unwrap();

    let exit = session.wait().unwrap();
    assert_eq!(exit.exit_code, Some(0));
    assert!(!exit.cancelled);
    assert!(!exit.timed_out);
    assert_eq!(
        String::from_utf8_lossy(&output.lock().unwrap()).as_ref(),
        "hello-stream\r\n"
    );
}

#[test]
fn background_wait_does_not_complete_before_reader_drain() {
    let output = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&output);
    let reader_gate = Arc::new((Mutex::new(false), Condvar::new()));
    let callback_gate = Arc::clone(&reader_gate);
    let (reader_started_tx, reader_started_rx) = mpsc::channel();
    let mut session = PtySession::start(fast_exit_command(), move |chunk| {
        reader_started_tx.send(()).unwrap();
        let (lock, ready) = &*callback_gate;
        let mut released = lock.lock().unwrap();
        while !*released {
            released = ready.wait(released).unwrap();
        }
        seen.lock().unwrap().extend_from_slice(chunk);
    })
    .unwrap();

    reader_started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let waiter = session.wait_in_background().unwrap();
    let (wait_done_tx, wait_done_rx) = mpsc::channel();
    std::thread::spawn(move || wait_done_tx.send(waiter.join().unwrap()).unwrap());

    let early_result = wait_done_rx.recv_timeout(Duration::from_millis(100));
    let completed_before_drain = early_result.is_ok();
    let (lock, ready) = &*reader_gate;
    *lock.lock().unwrap() = true;
    ready.notify_one();

    let exit = match early_result {
        Ok(result) => result.unwrap(),
        Err(mpsc::RecvTimeoutError::Timeout) => wait_done_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap(),
        Err(mpsc::RecvTimeoutError::Disconnected) => panic!("background wait channel disconnected"),
    };

    assert!(
        !completed_before_drain,
        "background wait completed before the reader callback drained final output"
    );
    assert_eq!(exit.exit_code, Some(0));
    assert!(String::from_utf8_lossy(&output.lock().unwrap()).contains("fast-exit-final-output"));
}

#[cfg(unix)]
fn fast_exit_command() -> PtySessionOptions {
    PtySessionOptions::new("sh")
        .arg("-lc")
        .arg("printf fast-exit-final-output")
}

#[cfg(windows)]
fn fast_exit_command() -> PtySessionOptions {
    PtySessionOptions::new("cmd.exe")
        .arg("/d")
        .arg("/q")
        .arg("/c")
        .arg("echo fast-exit-final-output")
        .timeout(Duration::from_secs(120))
}

#[test]
fn pty_session_reports_nonexistent_command_error() {
    let result = PtySession::start(
        PtySessionOptions::new("__senpi_missing_command_for_pty_test__"),
        |_| {},
    );

    assert!(result.is_err());
}

/// A folder path that existed and was deleted, as when a project is removed under a running mhc.
fn deleted_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("maho-pty-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::remove_dir(&dir).unwrap();
    dir
}

#[test]
fn pty_session_refuses_a_deleted_cwd() {
    let cwd = deleted_dir("deleted-cwd");

    let error = PtySession::start(fast_exit_command().cwd(&cwd), |_| {})
        .err()
        .expect("a deleted cwd must not start the command");

    assert_eq!(
        error.to_string(),
        format!(
            "Working directory does not exist: {}\nCannot execute bash commands.",
            cwd.display()
        )
    );
}

/// The folder can vanish after `PtySession::start` checked it, so the spawn itself must fail too
/// instead of falling back to the home directory.
#[test]
fn spawn_does_not_replace_a_missing_cwd_with_home() {
    let options = fast_exit_command();
    let mut command = portable_pty::CommandBuilder::new(&options.command);
    command.args(&options.args);
    command.env("HOME", std::env::temp_dir());
    command.env("USERPROFILE", std::env::temp_dir());
    command.cwd(deleted_dir("spawn-cwd"));
    let pair = portable_pty::native_pty_system()
        .openpty(portable_pty::PtySize::default())
        .unwrap();

    assert!(
        pair.slave.spawn_command(command).is_err(),
        "the command ran outside the requested cwd"
    );
}

#[cfg(unix)]
#[test]
fn pty_session_runs_in_the_requested_cwd() {
    let cwd = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("maho-pty-cwd-{}", std::process::id()));
    std::fs::create_dir_all(&cwd).unwrap();
    let output = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&output);
    let mut session = PtySession::start(PtySessionOptions::new("pwd").cwd(&cwd), move |chunk| {
        seen.lock().unwrap().extend_from_slice(chunk)
    })
    .unwrap();

    let exit = session.wait().unwrap();
    std::fs::remove_dir(&cwd).unwrap();

    assert_eq!(exit.exit_code, Some(0));
    assert_eq!(
        String::from_utf8_lossy(&output.lock().unwrap()),
        format!("{}\r\n", cwd.display())
    );
}

#[cfg(unix)]
#[test]
fn exact_env_child_sees_only_the_supplied_variables() {
    let output = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&output);
    let mut session = PtySession::start(
        PtySessionOptions::new("/usr/bin/env")
            .env("MAHO_PTY_EXACT", "yes")
            .exact_env(),
        move |chunk| seen.lock().unwrap().extend_from_slice(chunk),
    )
    .unwrap();

    assert_eq!(session.wait().unwrap().exit_code, Some(0));
    // Neither PATH from this process nor a synthesized SHELL reaches the child.
    assert_eq!(
        String::from_utf8_lossy(&output.lock().unwrap()),
        "MAHO_PTY_EXACT=yes\r\n"
    );
}

#[cfg(unix)]
#[test]
fn a_value_that_is_not_utf8_reaches_the_child_and_the_text_environment_wins() {
    use std::os::unix::ffi::OsStringExt;
    let output = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&output);
    let mut options = PtySessionOptions::new("/bin/sh")
        .arg("-c")
        .arg("printf '%s|%s' \"$DATA\" \"$BOTH\"")
        .env("BOTH", "text")
        .exact_env();
    options.non_utf8_env = ["DATA", "BOTH"]
        .map(|name| {
            (
                name.to_owned(),
                std::ffi::OsString::from_vec(b"/d/caf\xe9".to_vec()),
            )
        })
        .into();
    let mut session = PtySession::start(options, move |chunk| {
        seen.lock().unwrap().extend_from_slice(chunk)
    })
    .unwrap();

    assert_eq!(session.wait().unwrap().exit_code, Some(0));
    assert_eq!(output.lock().unwrap().as_slice(), b"/d/caf\xe9|text");
}

/// `NUMBER_OF_PROCESSORS` is stored in the machine's registry environment on every Windows, so it
/// comes back through the registry merge unless the environment is exact.
#[cfg(windows)]
#[test]
fn exact_env_child_does_not_get_registry_variables() {
    let system_root = std::env::var("SystemRoot").unwrap();
    let output = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&output);
    let mut session = PtySession::start(
        PtySessionOptions::new(format!("{system_root}\\System32\\cmd.exe"))
            .arg("/d")
            .arg("/q")
            .arg("/c")
            .arg("set")
            .env("SystemRoot", &system_root)
            .env("MAHO_PTY_EXACT", "yes")
            .exact_env()
            .timeout(Duration::from_secs(120)),
        move |chunk| seen.lock().unwrap().extend_from_slice(chunk),
    )
    .unwrap();

    assert_eq!(session.wait().unwrap().exit_code, Some(0));
    let text = String::from_utf8_lossy(&output.lock().unwrap()).into_owned();
    assert!(text.contains("MAHO_PTY_EXACT=yes"), "{text:?}");
    assert!(!text.contains("NUMBER_OF_PROCESSORS="), "{text:?}");
}

#[cfg(unix)]
#[test]
fn pty_session_times_out_hung_command() {
    let mut session = PtySession::start(
        PtySessionOptions::new("sh")
            .arg("-lc")
            .arg("sleep 30")
            .timeout(Duration::from_millis(100)),
        |_| {},
    )
    .unwrap();

    let exit = session.wait().unwrap();
    assert!(exit.cancelled);
    assert!(exit.timed_out);
    assert!(!session.timeout_armed(), "wait left the deadline armed");
}

#[cfg(unix)]
#[test]
fn pty_session_wait_releases_the_deadline() {
    let mut session =
        PtySession::start(fast_exit_command().timeout(Duration::from_secs(60)), |_| {}).unwrap();
    assert!(session.timeout_armed());

    let exit = session.wait().unwrap();

    assert_eq!(exit.exit_code, Some(0));
    assert!(!session.timeout_armed(), "wait left the deadline armed");
}

#[cfg(unix)]
#[test]
fn pty_session_background_wait_keeps_the_deadline_armed() {
    let mut session = PtySession::start(
        PtySessionOptions::new("sh")
            .arg("-lc")
            .arg("sleep 30")
            .timeout(Duration::from_millis(500)),
        |_| {},
    )
    .unwrap();
    assert!(session.timeout_armed());

    let waiter = session.wait_in_background().unwrap();
    let exit = waiter.join().unwrap().unwrap();

    assert!(
        exit.timed_out,
        "the background wait dropped the deadline its child was still running under"
    );
}

#[cfg(unix)]
#[test]
fn pty_session_kill_releases_the_deadline() {
    let mut session = PtySession::start(
        PtySessionOptions::new("sh")
            .arg("-lc")
            .arg("sleep 30")
            .timeout(Duration::from_secs(60)),
        |_| {},
    )
    .unwrap();
    assert!(session.timeout_armed());

    session.kill().unwrap();

    assert!(!session.timeout_armed(), "kill left the deadline armed");
}

/// A session dropped before its children are reaped must leave the deadline armed: the deadline
/// thread is then the only thing left that can end the command. The shell and its background sleep
/// ignore HUP, which is all the closing pseudoconsole can deliver, so only the armed deadline can
/// end them; the sleep is a grandchild because the direct child stays an unreaped zombie of this
/// test process and would look alive either way.
#[cfg(unix)]
#[test]
fn dropping_a_running_session_leaves_the_deadline_armed() {
    let output = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&output);
    let session = PtySession::start(
        PtySessionOptions::new("sh")
            .arg("-lc")
            .arg("trap '' HUP; sleep 30 & echo child=$!; wait")
            .timeout(Duration::from_secs(3)),
        move |chunk| seen.lock().unwrap().extend_from_slice(chunk),
    )
    .unwrap();
    let child_pid = wait_for_child_pid(&output);

    drop(session);

    wait_until(
        Duration::from_secs(20),
        "the deadline to end the abandoned child",
        || !process_exists(child_pid),
    );
}

/// A kill ends the whole tree, not just the direct child: a grandchild still attached to the
/// pseudoconsole keeps the ConPTY output pipe open, which blocks the reader and the exit wait until
/// it ends on its own. The session stays open here, so ConPTY's close event cannot end it instead.
#[cfg(windows)]
#[test]
fn windows_pty_session_kill_terminates_the_grandchild() {
    let (started_tx, started_rx) = mpsc::channel();
    let mut transcript = Vec::new();
    let mut session = PtySession::start(
        PtySessionOptions::new("cmd.exe")
            .arg("/d")
            .arg("/q")
            .arg("/c")
            .arg("ping -n 120 127.0.0.1")
            .timeout(Duration::from_secs(120)),
        move |chunk| {
            transcript.extend_from_slice(chunk);
            if String::from_utf8_lossy(&transcript).contains("127.0.0.1") {
                let _ = started_tx.send(());
            }
        },
    )
    .unwrap();
    // ping printed its banner, so it is running as cmd's child.
    started_rx.recv_timeout(Duration::from_secs(60)).unwrap();
    let cmd = session.pid().unwrap();
    let ping = ChildProcess::of(cmd);
    session.kill().unwrap();
    assert!(ping.ended_within(10_000), "ping outlived the kill");
    assert!(session.wait().unwrap().cancelled);
}

#[cfg(unix)]
#[test]
fn pty_session_writes_stdin_round_trip() {
    let output = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&output);
    let mut session = PtySession::start(PtySessionOptions::new("cat"), move |chunk| {
        seen.lock().unwrap().extend_from_slice(chunk);
    })
    .unwrap();

    session.write(b"cat-round-trip\n").unwrap();
    wait_until(Duration::from_secs(2), "cat-round-trip output", || {
        String::from_utf8_lossy(&output.lock().unwrap()).contains("cat-round-trip")
    });
    session.kill().unwrap();
    let _ = session.wait().unwrap();
    assert!(String::from_utf8_lossy(&output.lock().unwrap()).contains("cat-round-trip"));
}

#[cfg(unix)]
#[test]
fn pty_session_resizes_reported_terminal_size() {
    let output = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&output);
    let mut session = PtySession::start(
        PtySessionOptions::new("sh")
            .arg("-lc")
            .arg("printf 'ready\\n'; read _; stty size"),
        move |chunk| seen.lock().unwrap().extend_from_slice(chunk),
    )
    .unwrap();

    // Resize only after the shell announced itself, so the size it reports is the resized one.
    wait_until(Duration::from_secs(2), "shell ready", || {
        String::from_utf8_lossy(&output.lock().unwrap()).contains("ready")
    });
    session.resize(101, 33).unwrap();
    session.write(b"\n").unwrap();
    let exit = session.wait().unwrap();
    assert_eq!(exit.exit_code, Some(0));
    assert!(String::from_utf8_lossy(&output.lock().unwrap()).contains("33 101"));
}

#[cfg(unix)]
#[test]
fn pty_session_sends_signal_to_process_group() {
    let output = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&output);
    let mut session = PtySession::start(
        PtySessionOptions::new("sh")
            .arg("-lc")
            .arg("trap 'echo got-term; exit 7' TERM; echo ready; while :; do sleep 1; done"),
        move |chunk| seen.lock().unwrap().extend_from_slice(chunk),
    )
    .unwrap();

    wait_until(Duration::from_secs(2), "ready output", || {
        String::from_utf8_lossy(&output.lock().unwrap()).contains("ready")
    });
    session.signal("term").unwrap();
    let exit = session.wait().unwrap();
    assert_eq!(exit.exit_code, Some(7));
    assert!(String::from_utf8_lossy(&output.lock().unwrap()).contains("got-term"));
}

#[cfg(unix)]
#[test]
fn pty_session_kill_removes_child_process_tree() {
    let output = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&output);
    let mut session = PtySession::start(
        PtySessionOptions::new("sh")
            .arg("-lc")
            .arg("sleep 30 & echo child=$!; wait"),
        move |chunk| seen.lock().unwrap().extend_from_slice(chunk),
    )
    .unwrap();

    let child_pid = wait_for_child_pid(&output);
    session.kill().unwrap();
    let exit = session.wait().unwrap();
    assert!(exit.cancelled);
    wait_until(Duration::from_secs(3), "child process exit", || {
        !process_exists(child_pid)
    });
    assert!(!process_exists(child_pid), "child pid {child_pid} still exists");
}

#[cfg(unix)]
#[test]
fn pty_session_write_after_exit_returns_benign_error() {
    let mut session = PtySession::start(PtySessionOptions::new("true"), |_| {}).unwrap();
    let exit = session.wait().unwrap();
    assert_eq!(exit.exit_code, Some(0));

    let error = session.write(b"late").unwrap_err();
    assert!(error.to_string().contains("closed"));
}

#[cfg(unix)]
fn wait_for_child_pid(output: &Arc<Mutex<Vec<u8>>>) -> u32 {
    let mut child_pid = None;
    wait_until(Duration::from_secs(2), "child pid output", || {
        let text = String::from_utf8_lossy(&output.lock().unwrap()).into_owned();
        child_pid = text
            .split_whitespace()
            .find_map(|part| part.strip_prefix("child=")?.parse().ok());
        child_pid.is_some()
    });
    child_pid.expect("child pid output")
}

#[cfg(windows)]
#[test]
fn windows_pty_session_writes_resizes_kills_and_reports_exit() {
    let output = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&output);
    // The timeout is only a hang guard: ConPTY startup on shared CI runners can take tens of
    // seconds, so it must stay far above the wait_until deadlines below.
    let mut session = PtySession::start(
        PtySessionOptions::new("cmd.exe")
            .arg("/d")
            .arg("/q")
            .timeout(Duration::from_secs(120)),
        move |chunk| seen.lock().unwrap().extend_from_slice(chunk),
    )
    .unwrap();

    // Fail fast with forensics if anything below blocks (e.g. a reader-thread join that never
    // returns): abort well before the 45-minute CI job timeout so the run stays diagnostic.
    let watchdog_done = Arc::new(AtomicBool::new(false));
    spawn_windows_test_watchdog(
        Duration::from_secs(240),
        Arc::clone(&watchdog_done),
        Arc::clone(&output),
    );

    session.resize(100, 30).unwrap();
    // The session answers ConPTY's startup cursor-position query itself (see session.rs), so the
    // withheld prompt is released without the test standing in for a terminal. Just wait for it.
    windows_wait(
        &output,
        Duration::from_secs(60),
        "initial cmd.exe prompt",
        |text| text.contains('>'),
    );
    session.write(b"echo windows-pty-round-trip\r\n").unwrap();
    windows_wait(
        &output,
        Duration::from_secs(30),
        "windows-pty-round-trip output",
        |text| text.contains("windows-pty-round-trip"),
    );
    session.kill().unwrap();
    let exit = session.wait().unwrap();
    watchdog_done.store(true, Ordering::SeqCst);

    assert!(exit.cancelled);
    assert!(String::from_utf8_lossy(&output.lock().unwrap()).contains("windows-pty-round-trip"));
}

#[cfg(unix)]
fn wait_until(timeout: Duration, what: &str, mut predicate: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if predicate() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(predicate(), "timed out after {timeout:?} waiting for {what}");
}

/// Wait until `ready` holds, or panic with forensic evidence (bytes received, lossy transcript, hex
/// head) on timeout so a Windows CI failure is diagnostic rather than opaque. ConPTY's startup
/// cursor-position query is answered by the session itself, so this only observes output.
#[cfg(windows)]
fn windows_wait(output: &Arc<Mutex<Vec<u8>>>, timeout: Duration, what: &str, ready: impl Fn(&str) -> bool) {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let text = String::from_utf8_lossy(&output.lock().unwrap()).into_owned();
        if ready(&text) {
            return;
        }
        if std::time::Instant::now() >= deadline {
            let raw = output.lock().unwrap();
            panic!(
                "timed out after {timeout:?} waiting for {what}: received {} bytes; \
                 lossy={:?}; hex_head=[{}]",
                raw.len(),
                String::from_utf8_lossy(&raw),
                windows_hex_head(&raw, 256),
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(windows)]
fn windows_hex_head(bytes: &[u8], max: usize) -> String {
    bytes
        .iter()
        .take(max)
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Spawn a detached watchdog that aborts the test process with forensic evidence if `done` is not
/// set within `limit`. This bounds any unexpected block (a hung reader-thread join, a stuck kill)
/// so a Windows CI failure surfaces a diagnostic dump instead of silently consuming the 45-minute
/// job timeout.
#[cfg(windows)]
fn spawn_windows_test_watchdog(limit: Duration, done: Arc<AtomicBool>, output: Arc<Mutex<Vec<u8>>>) {
    std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + limit;
        while std::time::Instant::now() < deadline {
            if done.load(Ordering::SeqCst) {
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        if done.load(Ordering::SeqCst) {
            return;
        }
        let raw = output.lock().unwrap();
        eprintln!(
            "WATCHDOG: Windows PTY test exceeded {limit:?} without completing; \
             received {} bytes; lossy={:?}; hex_head=[{}]",
            raw.len(),
            String::from_utf8_lossy(&raw),
            windows_hex_head(&raw, 256),
        );
        std::process::abort();
    });
}

#[cfg(unix)]
fn process_exists(pid: u32) -> bool {
    // SAFETY: libc::kill with signal 0 performs existence/permission checking only. The pid comes
    // from test child output and no Rust memory is shared with libc.
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

/// Wait on another thread, so a session that never ends fails the test instead of hanging it.
fn wait_bounded(session: &mut PtySession) -> PtyExit {
    let waiter = session.wait_in_background().expect("the only waiter");
    let (done, exited) = mpsc::channel();
    std::thread::spawn(move || done.send(waiter.join()));
    exited
        .recv_timeout(Duration::from_secs(20))
        .expect("the session did not end")
        .expect("the waiter panicked")
        .expect("an exit status")
}

/// Start the command and hand its output back as a channel.
fn start_observed(options: PtySessionOptions) -> (PtySession, mpsc::Receiver<Vec<u8>>) {
    let (sender, output) = mpsc::channel();
    let session = PtySession::start(options, move |chunk| {
        let _ = sender.send(chunk.to_vec());
    })
    .expect("the session starts");
    (session, output)
}

/// Read output until the wanted part of it is there.
fn read_until<T>(output: &mpsc::Receiver<Vec<u8>>, find: impl Fn(&str) -> Option<T>) -> T {
    let mut seen = Vec::new();
    loop {
        if let Some(found) = find(&String::from_utf8_lossy(&seen)) {
            return found;
        }
        match output.recv_timeout(Duration::from_secs(60)) {
            Ok(chunk) => seen.extend(chunk),
            Err(error) => panic!("{error} after {:?}", String::from_utf8_lossy(&seen)),
        }
    }
}

fn read_until_text(output: &mpsc::Receiver<Vec<u8>>, text: &str) {
    read_until(output, |seen| seen.contains(text).then_some(()));
}

/// Tells when every process that has the write end of the FIFO at the returned path is gone.
#[cfg(unix)]
fn exit_watch(tag: &str) -> (String, mpsc::Receiver<()>) {
    use std::io::Read;
    let path = std::env::temp_dir().join(format!("maho-pty-{tag}-{}", std::process::id()));
    let path = path.to_str().expect("a UTF-8 temp dir").to_owned();
    let name = std::ffi::CString::new(path.clone()).expect("a path without NUL");
    // SAFETY: `name` is a live, NUL-terminated string.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let (sender, ended) = mpsc::channel();
    let fifo = path.clone();
    std::thread::spawn(move || {
        // Blocks until the first writer, then until the last one closed it.
        let mut reader = std::fs::File::open(&fifo).expect("the FIFO opens");
        std::fs::remove_file(&fifo).expect("the FIFO is removed");
        reader.read_to_end(&mut Vec::new()).expect("the FIFO ends");
        let _ = sender.send(());
    });
    (path, ended)
}

#[cfg(unix)]
const HOLDER_ENV: &str = "MAHO_PTY_TEST_HOLDER";

/// Not a test of its own: the tests below run it in their session as the process that detaches,
/// because macOS has no setsid program.
#[cfg(unix)]
#[test]
fn detached_holder() {
    use std::os::unix::process::CommandExt;
    if std::env::var_os(HOLDER_ENV).is_none() {
        return;
    }
    // SAFETY: setsid takes nothing; it fails for a group leader, which a shell's child is not.
    assert_ne!(unsafe { libc::setsid() }, -1);
    // The shell reports the pid: this is not the main thread, and macOS loses a SIGKILL that comes
    // while such a thread starts another program.
    let error = std::process::Command::new("sh")
        .args(["-c", "echo \"holder=$$\"; exec sleep 300"])
        .exec();
    panic!("{error}");
}

/// A shell that runs `prelude`, starts the detached holder, and exits with 0 on a line of input.
/// Returns once the holder detached.
#[cfg(unix)]
fn holder_session(tag: &str, prelude: &str) -> (PtySession, i32, mpsc::Receiver<()>) {
    let (fifo, ended) = exit_watch(tag);
    let program = std::env::current_exe().expect("this test program");
    let (session, output) = start_observed(
        PtySessionOptions::new("sh")
            .arg("-c")
            .arg(format!(
                "{prelude} \"$0\" --exact session_tests::detached_holder --nocapture 3>\"$1\" & read _; exit 0"
            ))
            .arg(program.to_str().expect("a UTF-8 program path"))
            .arg(fifo)
            .env(HOLDER_ENV, "1")
            .timeout(Duration::from_secs(120)),
    );
    let holder = read_until(&output, |seen| {
        let (pid, _) = seen.split_once("holder=")?.1.split_once('\r')?;
        pid.parse().ok()
    });
    (session, holder, ended)
}

/// The detached process keeps the terminal open, but its parent is gone: the session ends anyway,
/// says so, and leaves the process alone.
#[cfg(unix)]
#[test]
fn a_detached_process_does_not_keep_the_session() {
    let (mut session, holder, ended) = holder_session("detached", "");

    session.write(b"\n").unwrap();
    let exit = wait_bounded(&mut session);

    assert_eq!(exit.exit_code, Some(0));
    assert!(!exit.cancelled);
    // macOS takes the terminal from every process when the session leader exits.
    assert_eq!(session.terminal_held(), !cfg!(target_os = "macos"));
    assert_eq!(ended.try_recv(), Err(mpsc::TryRecvError::Empty));
    // SAFETY: kill takes plain integers; the FIFO shows that the holder still runs.
    assert_eq!(unsafe { libc::kill(holder, libc::SIGKILL) }, 0);
    ended.recv_timeout(Duration::from_secs(20)).unwrap();
}

#[cfg(unix)]
#[test]
fn a_kill_reaches_a_process_that_left_the_group() {
    let (mut session, _, ended) = holder_session("left-group", "");

    session.kill().unwrap();
    let exit = wait_bounded(&mut session);

    assert!(exit.cancelled);
    assert!(!session.terminal_held());
    ended.recv_timeout(Duration::from_secs(20)).unwrap();
}

/// The kill after a stop still reaches what the stop reached, although init is its parent by then.
#[cfg(unix)]
#[test]
fn a_kill_after_a_stop_reaches_what_the_shell_left_behind() {
    let (mut session, _, ended) = holder_session("escalation", "trap '' TERM;");

    session.signal("TERM").unwrap();
    session.write(b"\n").unwrap();
    session.reap_shell();
    session.kill().unwrap();

    ended.recv_timeout(Duration::from_secs(20)).unwrap();
}

/// A background process that ignores the hang-up outlives the shell inside its process group.
#[cfg(unix)]
#[test]
fn a_kill_after_the_shell_exited_reaches_its_process_group() {
    let (fifo, ended) = exit_watch("group");
    let (mut session, output) = start_observed(
        PtySessionOptions::new("sh")
            .arg("-c")
            .arg("trap '' HUP; (exec 3>\"$0\"; echo ready; exec sleep 300) & read _; exit 0")
            .arg(fifo),
    );
    read_until_text(&output, "ready");

    session.write(b"\n").unwrap();
    session.reap_shell();
    session.kill().unwrap();

    ended.recv_timeout(Duration::from_secs(20)).unwrap();
}

/// An open handle of a process that a session's cmd.exe started.
#[cfg(windows)]
struct ChildProcess(*mut std::ffi::c_void);

#[cfg(windows)]
unsafe extern "system" {
    fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> *mut std::ffi::c_void;
    fn WaitForSingleObject(handle: *mut std::ffi::c_void, milliseconds: u32) -> u32;
    fn TerminateProcess(process: *mut std::ffi::c_void, exit_code: u32) -> i32;
    fn CloseHandle(object: *mut std::ffi::c_void) -> i32;
}

#[cfg(windows)]
impl ChildProcess {
    fn of(parent: u32) -> Self {
        const PROCESS_TERMINATE: u32 = 0x0001;
        const SYNCHRONIZE: u32 = 0x0010_0000;
        let pid = crate::process_tree_windows::process_table()
            .into_iter()
            .find_map(|(pid, candidate)| (candidate == parent).then_some(pid))
            .expect("a child of cmd.exe");
        // SAFETY: OpenProcess takes plain integers; the handle is checked before use.
        let handle = unsafe { OpenProcess(PROCESS_TERMINATE | SYNCHRONIZE, 0, pid) };
        assert!(!handle.is_null());
        Self(handle)
    }

    fn ended_within(&self, milliseconds: u32) -> bool {
        const WAIT_OBJECT_0: u32 = 0;
        // SAFETY: the handle is open and allows SYNCHRONIZE.
        unsafe { WaitForSingleObject(self.0, milliseconds) == WAIT_OBJECT_0 }
    }

    fn terminate(&self) {
        // SAFETY: the handle is open and allows PROCESS_TERMINATE.
        assert_ne!(unsafe { TerminateProcess(self.0, 1) }, 0);
    }
}

#[cfg(windows)]
impl Drop for ChildProcess {
    fn drop(&mut self) {
        // SAFETY: the handle came from OpenProcess and is closed exactly once.
        unsafe { CloseHandle(self.0) };
    }
}

#[cfg(windows)]
fn cmd(command: &str) -> PtySessionOptions {
    PtySessionOptions::new("cmd.exe")
        .arg("/d")
        .arg("/q")
        .arg("/c")
        .arg(command)
        .timeout(Duration::from_secs(120))
}

/// A session whose cmd.exe already exited while the ping it started still runs in the same console.
#[cfg(windows)]
fn orphaned_ping() -> (PtySession, u64, ChildProcess) {
    let (mut session, output) = start_observed(cmd("start /b ping -n 120 127.0.0.1"));
    read_until_text(&output, "127.0.0.1");
    let shell = session.pid().expect("the pid of cmd.exe");
    let created = crate::process_tree_windows::creation_time(shell).expect("its creation time");
    let ping = ChildProcess::of(shell);
    session.reap_shell();
    (session, created, ping)
}

#[cfg(windows)]
#[test]
fn windows_kill_after_the_shell_exited_ends_its_child() {
    let (mut session, _, ping) = orphaned_ping();

    session.kill().unwrap();

    assert!(ping.ended_within(10_000), "ping outlived the kill");
}

#[cfg(windows)]
#[test]
fn windows_only_a_kill_without_a_job_may_have_missed_something() {
    for has_job in [true, false] {
        let (mut session, _, _ping) = orphaned_ping();
        if !has_job {
            session.forget_job();
        }
        assert!(!session.kill_may_have_missed(), "nothing was killed yet");

        session.kill().unwrap();

        assert_eq!(session.kill_may_have_missed(), !has_job);
    }
}

/// The walk that stands in for the job where Windows refuses one.
#[cfg(windows)]
#[test]
fn windows_process_walk_ends_the_child_of_an_exited_shell() {
    let (session, created, ping) = orphaned_ping();
    let shell = session.pid().unwrap();

    crate::process_tree_windows::terminate_process_tree(shell, created, &mut Vec::new()).unwrap();

    assert!(ping.ended_within(10_000), "ping outlived the walk");
}

/// A session whose cmd.exe started ping in a console of its own, so that closing the session's
/// console does not end it.
#[cfg(windows)]
fn ping_in_its_own_console() -> (PtySession, ChildProcess) {
    let (session, output) = start_observed(cmd(
        "start /min ping -n 120 127.0.0.1 & echo started & set /p line=",
    ));
    read_until_text(&output, "started");
    let ping = ChildProcess::of(session.pid().expect("the pid of cmd.exe"));
    (session, ping)
}

/// What happens when mhc dies: Windows closes its handles, and the job ends the background command.
#[cfg(windows)]
#[test]
fn windows_closing_the_job_ends_the_whole_command() {
    let (mut session, ping) = ping_in_its_own_console();

    // Without its deadline nothing but the session holds the job.
    session.release_deadline();
    drop(session);

    assert!(ping.ended_within(10_000), "ping outlived its job");
}

#[cfg(windows)]
#[test]
fn windows_what_a_finished_command_started_lives_on() {
    let (mut session, ping) = ping_in_its_own_console();

    session.write(b"\r\n").unwrap();
    let exit = wait_bounded(&mut session);
    drop(session);

    assert!(!exit.cancelled);
    assert!(!ping.ended_within(1_000), "the finished session took ping down");
    ping.terminate();
}

#[cfg(windows)]
#[test]
fn windows_interrupt_is_typed_as_ctrl_c() {
    // Test runners that spawn binaries with CREATE_NEW_PROCESS_GROUP set the inherited
    // IgnoreCtrlC flag; re-enable Ctrl+C so ping.exe observes ConPTY's CTRL_C_EVENT.
    extern "system" {
        fn SetConsoleCtrlHandler(handler_routine: *const std::ffi::c_void, add: i32) -> i32;
    }
    unsafe {
        let _ = SetConsoleCtrlHandler(std::ptr::null(), 0);
    }

    let (mut session, output) = start_observed(
        PtySessionOptions::new("ping.exe")
            .arg("-t")
            .arg("127.0.0.1")
            .timeout(Duration::from_secs(120)),
    );
    read_until_text(&output, "127.0.0.1");

    session.signal("SIGINT").unwrap();
    let exit = wait_bounded(&mut session);

    assert!(!exit.cancelled && !exit.timed_out);
}
