//! Ctrl+Z, the external editor and what the real `mhc` writes to its terminal.

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::{
    io::{Read, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::mpsc::{Receiver, channel},
    time::{Duration, Instant},
};

/// Longest wait for one piece of output; a debug build starts slowly on a busy machine.
const OUTPUT_LIMIT: Duration = Duration::from_secs(60);
/// Sent by every start of the terminal UI and by nothing else.
const TERMINAL_STARTED: &str = "\x1b[?2004h";
/// Runs `mhc` as a job of its own, as an interactive shell does: only a group with a parent in the
/// same session can be stopped. The first line reports the stop (or an early end), then Enter
/// brings the job back.
const JOB_SHELL: &str = r#"
set -m
"$@"
printf '\nLEFT %s;\n' "$?"
read -r _
fg
printf '\nENDED %s;\n' "$?"
"#;
/// The bash 3.2 that is `/bin/sh` on macOS does not notice a stopped job when it runs a script.
const JOB_CONTROL_SH: &str = if cfg!(target_os = "macos") {
    "/bin/dash"
} else {
    "/bin/sh"
};

/// `program` in `home`, with nothing of the user's environment but `PATH`.
fn isolated(program: &str, home: &Path) -> CommandBuilder {
    let native = home.join(".omo/agent/omo-senpi/omo-native");
    std::fs::create_dir_all(&native).expect("isolated omo state");
    for done in [home.join(".omo"), native] {
        std::fs::write(done.join("onboarding-completed"), "{}\n")
            .expect("onboarding already complete");
    }
    let mut command = CommandBuilder::new(program);
    command.env_clear();
    command.env("PATH", std::env::var_os("PATH").unwrap_or_default());
    command.env("HOME", home);
    command.env("TERM", "xterm-256color");
    command.cwd(home);
    command
}

struct Session {
    output: Receiver<Vec<u8>>,
    unread: Vec<u8>,
    input: Box<dyn Write + Send>,
    shell: Box<dyn Child + Send + Sync>,
    _terminal: Box<dyn MasterPty + Send>,
}

impl Session {
    fn start(home: &Path, editor: &str) -> Self {
        let mut command = isolated(JOB_CONTROL_SH, home);
        command.env("VISUAL", editor);
        command.args(["-c", JOB_SHELL, "sh", env!("CARGO_BIN_EXE_mhc")]);
        command.args(["--offline", "--no-session", "--no-approve"]);
        command.args(["--model", "openai/gpt-4o"]);
        Self::run(command)
    }

    fn run(command: CommandBuilder) -> Self {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 40,
                cols: 240,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("terminal");
        let shell = pair.slave.spawn_command(command).expect("command");
        // The master ends only when no other handle to the terminal is open.
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().expect("reader");
        let input = pair.master.take_writer().expect("writer");
        let (sender, output) = channel();
        std::thread::spawn(move || {
            let mut buffer = [0; 8192];
            // Linux ends a terminal nobody has open with an error instead of an empty read.
            while let Ok(count @ 1..) = reader.read(&mut buffer) {
                if sender.send(buffer[..count].to_vec()).is_err() {
                    break;
                }
            }
        });
        Self {
            output,
            unread: Vec::new(),
            input,
            shell,
            _terminal: pair.master,
        }
    }

    fn send(&mut self, keys: &str) {
        self.input.write_all(keys.as_bytes()).expect("keys");
        self.input.flush().expect("keys sent");
    }

    /// The output before the next `wanted`, which is consumed as well.
    fn until(&mut self, wanted: &str) -> String {
        let deadline = Instant::now() + OUTPUT_LIMIT;
        loop {
            let position = self
                .unread
                .windows(wanted.len())
                .position(|bytes| bytes == wanted.as_bytes());
            if let Some(position) = position {
                let rest = self.unread.split_off(position + wanted.len());
                let mut before = std::mem::replace(&mut self.unread, rest);
                before.truncate(position);
                return String::from_utf8_lossy(&before).into_owned();
            }
            match self
                .output
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(bytes) => self.unread.extend(bytes),
                Err(error) => panic!(
                    "{error} before {wanted:?}:\n{}",
                    String::from_utf8_lossy(&self.unread).escape_debug()
                ),
            }
        }
    }

    /// The text of the next OSC 52 copy.
    #[cfg(target_os = "linux")]
    fn copied(&mut self) -> String {
        use base64::Engine;
        self.until("\x1b]52;c;");
        let encoded = self.until("\x07");
        let copied = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .expect("base64");
        String::from_utf8(copied).expect("text")
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // The terminal closes with this value, which hangs up on whatever is left in it.
        let _ = self.shell.kill();
        let _ = self.shell.wait();
    }
}

#[test]
fn ctrl_z_leaves_the_terminal_alone_until_the_job_is_resumed() {
    let home = tempfile::tempdir().expect("home");
    let mut session = Session::start(home.path(), "unused");
    session.until(TERMINAL_STARTED);

    session.send("\x1a");
    let stopping = session.until("LEFT ");
    assert!(
        !stopping.contains(TERMINAL_STARTED),
        "the terminal was taken back before the stop: {}",
        stopping.escape_debug()
    );
    let stopped = 128 + nix::sys::signal::Signal::SIGTSTP as i32;
    assert_eq!(session.until(";"), stopped.to_string());

    session.send("\n");
    session.until(TERMINAL_STARTED);
    // The footer names the model: the whole screen is drawn again.
    session.until("gpt-4o");
    session.send("\x04");
    session.until("ENDED ");
    assert_eq!(session.until(";"), "0");
}

#[test]
fn ctrl_c_in_the_external_editor_does_not_end_the_session() {
    let home = tempfile::tempdir().expect("home");
    let editor = home.path().join("ed.sh");
    std::fs::write(
        &editor,
        "#!/bin/sh\n\
         trap 'exit 3' INT\n\
         echo \"EDITING pid=$PPID;\"\n\
         while :; do read -r _; done\n",
    )
    .expect("editor");
    std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755)).expect("executable");
    let mut session = Session::start(home.path(), &editor.to_string_lossy());
    session.until(TERMINAL_STARTED);

    session.send("\x07");
    session.until("EDITING pid=");
    let mhc = session.until(";").parse().expect("process id");
    // The terminal sends SIGINT to the editor and to mhc, which waits for it. A shell that gets the
    // signal just before it reads runs its trap only after the read, so the read gets a line too.
    session.send("\x03\n");
    let editing = session.until(TERMINAL_STARTED);
    assert!(!editing.contains("LEFT "), "{}", editing.escape_debug());
    session.until("exited with code 3; the message was not changed.");

    // Outside a hand-off SIGINT still ends the session, and in order.
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(mhc),
        nix::sys::signal::Signal::SIGINT,
    )
    .expect("signal");
    session.until("LEFT ");
    assert_eq!(session.until(";"), "0");
}

/// Print mode has no render loop to hand the sequence to. Linux only: elsewhere the copy would also
/// replace the clipboard of whoever runs the tests.
#[cfg(target_os = "linux")]
#[test]
fn a_copy_in_print_mode_reaches_the_terminal_of_a_remote_session() {
    let home = tempfile::tempdir().expect("home");
    let mut command = isolated(env!("CARGO_BIN_EXE_mhc"), home.path());
    command.env("SSH_CONNECTION", "192.0.2.1 50000 192.0.2.2 22");
    command.env("OPENAI_API_KEY", "unused");
    command.args(["-p", "--offline", "--no-session", "--no-approve"]);
    command.args(["--model", "openai/gpt-4o"]);
    command.args(["/todo append \"copied task\"", "/todo copy"]);
    let mut session = Session::run(command);
    let copied = session.copied();
    assert!(copied.contains("Copied task"), "{copied}");
    assert!(session.shell.wait().expect("exit status").success());
}

/// The real `mhc` with a saved session, whose answer is "the stored answer", open in its UI.
#[cfg(target_os = "linux")]
fn stored_session(home: &Path) -> Session {
    let mut command = isolated(env!("CARGO_BIN_EXE_mhc"), home);
    let entries = [
        serde_json::json!({
            "type": "session", "version": 3, "id": "copied-session",
            "timestamp": "2026-01-01T00:00:00.000Z", "cwd": home,
        }),
        serde_json::json!({
            "type": "message", "id": "aaaaaaa1", "parentId": null,
            "timestamp": "2026-01-01T00:00:01.000Z",
            "message": {"role": "user", "content": "question", "timestamp": 1},
        }),
        serde_json::json!({
            "type": "message", "id": "aaaaaaa2", "parentId": "aaaaaaa1",
            "timestamp": "2026-01-01T00:00:02.000Z",
            "message": {
                "role": "assistant", "content": [{"type": "text", "text": "the stored answer"}],
                "api": "openai-responses", "provider": "openai", "model": "gpt-4o",
                "usage": {
                    "input": 1, "output": 1, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 2,
                    "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0},
                },
                "stopReason": "stop", "timestamp": 2,
            },
        }),
    ];
    let file = home.join("copied.jsonl");
    std::fs::write(&file, entries.map(|entry| format!("{entry}\n")).concat()).expect("session");
    command.env("OPENAI_API_KEY", "unused");
    command.args(["--offline", "--no-approve", "--model", "openai/gpt-4o"]);
    command.arg("--session");
    command.arg(&file);
    let mut session = Session::run(command);
    session.until("the stored answer");
    session
}

/// While the UI runs, only its own writer reaches the terminal: stdout leads to the debug log. The
/// two copies take different ways there, /copy on the render loop and /todo copy off it.
#[cfg(target_os = "linux")]
#[test]
fn a_copy_in_the_terminal_ui_reaches_the_terminal() {
    let home = tempfile::tempdir().expect("home");
    let mut session = stored_session(home.path());

    session.send("/copy\r");
    assert_eq!(session.copied(), "the stored answer");
    session.send("/todo append \"copied task\"\r");
    session.until("Copied task");
    // The list of subcommands would take the Enter; the extra word, which copy ignores, closes it.
    session.send("/todo copy all\r");
    let copied = session.copied();
    assert!(copied.contains("Copied task"), "{copied}");
}

/// The entry shares its renderer with the mode, which mounts the side column in it, and hands the
/// new one over when the TUI mode changes. The debug key renders while the renderer is shared, and
/// its log tells how many columns the mode left for the transcript.
#[test]
fn the_debug_key_sees_the_side_column_of_the_mounted_renderer() {
    let home = tempfile::tempdir().expect("home");
    let mut command = isolated(env!("CARGO_BIN_EXE_mhc"), home.path());
    std::fs::write(
        home.path().join(".omo/omo.jsonc"),
        r#"{"side_panel":{"enabled":true}}"#,
    )
    .expect("side panel on");
    command.args(["--offline", "--no-session", "--no-approve"]);
    command.args(["--model", "openai/gpt-4o", "--tui-mode", "fullscreen"]);
    let mut session = Session::run(command);
    session.until("SESSION");

    let log = home.path().join(".omo/agent/maho-debug.log");
    let widest = |session: &mut Session| {
        let _ = std::fs::remove_file(&log);
        session.send("\x1b[100;6u");
        // A redraw may show the notice of an earlier log once more.
        while !log.exists() {
            session.until("Debug log written");
        }
        let log = std::fs::read_to_string(&log).expect("debug log");
        log.lines()
            .filter_map(|line| line.split_once("(w=")?.1.split_once(')')?.0.parse().ok())
            .max()
            .unwrap_or(0_usize)
    };
    let beside_column = widest(&mut session);
    assert!((60..240).contains(&beside_column), "{beside_column}");

    session.send("/settings\r");
    session.until("Type to search");
    session.send("tui mode");
    session.until("Interface layout");
    for (mode, width) in [("regular", 240), ("fullscreen", beside_column)] {
        session.send("\r");
        session.until(&format!("TUI mode: {mode}"));
        assert_eq!(widest(&mut session), width, "{mode}");
    }
}

/// Set in the copy of this test binary that stands for a starting mhc: the config value to resolve.
const CONFIG_VALUE: &str = "MAHO_CONFIG_VALUE_PROBE";

/// Resolves `config` in a process that owns the terminal and does not listen for signals yet.
fn resolving(home: &Path, config: &str) -> Session {
    let program = std::env::current_exe().expect("test binary");
    let mut command = isolated(&program.to_string_lossy(), home);
    command.env(CONFIG_VALUE, config);
    command.args(["--exact", "terminal_handoff::config_value_probe"]);
    command.arg("--nocapture");
    Session::run(command)
}

/// Does nothing unless [`resolving`] started it.
#[test]
fn config_value_probe() {
    let Ok(config) = std::env::var(CONFIG_VALUE) else {
        return;
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let value = runtime.block_on(maho_core::resolve_config_value::resolve_config_value(
        &config, None,
    ));
    println!("RESOLVED {value:?};");
}

#[test]
fn a_config_command_can_ask_for_a_password_on_the_terminal() {
    let home = tempfile::tempdir().expect("home");
    let mut session = resolving(
        home.path(),
        "!printf 'PASSWORD;' >/dev/tty; read -r word </dev/tty; echo \"got $word\"",
    );
    session.until("PASSWORD;");
    session.send("secret\n");
    session.until("RESOLVED ");
    assert_eq!(session.until(";"), "Some(\"got secret\")");
}

#[test]
fn ctrl_c_during_startup_ends_the_config_command() {
    let home = tempfile::tempdir().expect("home");
    let fifo = home.path().join("alive");
    let made = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("mkfifo");
    assert!(made.success());
    let config = format!(
        "!(echo started; exec sleep 600) >'{}' | cat",
        fifo.display()
    );
    let mut session = resolving(home.path(), &config);
    let (sender, helper) = channel();
    std::thread::spawn(move || {
        let mut file = std::fs::File::open(&fifo).expect("open the FIFO");
        let mut started = [0; 8];
        file.read_exact(&mut started).expect("the helper starts");
        sender.send(()).expect("the test waits for the start");
        // Only the helper holds the other end, so this ends with it.
        file.read_to_end(&mut Vec::new()).expect("read to the end");
        sender.send(()).expect("the test waits for the end");
    });
    helper
        .recv_timeout(OUTPUT_LIMIT)
        .expect("the helper starts");
    session.send("\x03");
    helper.recv_timeout(OUTPUT_LIMIT).expect("the helper ends");
}

/// A library or a child writes to the descriptors themselves. Linux only: `/proc` opens what
/// another process has there.
#[cfg(target_os = "linux")]
#[test]
fn native_output_while_the_ui_runs_goes_to_the_log_and_the_exit_hint_to_the_terminal() {
    let home = tempfile::tempdir().expect("home");
    let mut session = stored_session(home.path());
    let mhc = session.shell.process_id().expect("process id");
    let mut logs = Vec::new();
    for fd in [1, 2] {
        let descriptor = format!("/proc/{mhc}/fd/{fd}");
        logs.push(std::fs::read_link(&descriptor).expect("descriptor"));
        std::fs::OpenOptions::new()
            .append(true)
            .open(&descriptor)
            .expect("open descriptor")
            .write_all(format!("native line {fd}\n").as_bytes())
            .expect("native write");
    }

    session.send("\x04");
    let shown = session.until("To resume this session:");
    assert!(!shown.contains("native line"), "{}", shown.escape_debug());
    for (fd, log) in [1, 2].into_iter().zip(logs) {
        let text = std::fs::read_to_string(&log).expect("log");
        assert!(text.contains(&format!("native line {fd}\n")), "{log:?}");
    }
}

/// Reports the end of `mhc`, which the shell also waits for: until then a killed one keeps its pid.
const REPORT_END: &str = "\"$@\"\nprintf '\\nENDED %s;\\n' \"$?\"";

fn open_session(home: &Path, file: &Path, editor: &str) -> Session {
    let mut command = isolated("/bin/sh", home);
    command.env("VISUAL", editor);
    command.args(["-c", REPORT_END, "sh", env!("CARGO_BIN_EXE_mhc")]);
    command.args(["--offline", "--no-approve", "--model", "openai/gpt-4o"]);
    command.arg("--session");
    command.arg(file);
    Session::run(command)
}

fn saved_session(home: &Path) -> std::path::PathBuf {
    let file = home.join("held.jsonl");
    let header = serde_json::json!({
        "type": "session", "version": 3, "id": "01a2c20e-74d6-7410-99af-f3a2d57ad1dd",
        "timestamp": "2026-12-30T00:00:00.000Z", "cwd": home,
    });
    std::fs::write(&file, format!("{header}\n")).expect("session");
    file
}

#[test]
fn one_yes_takes_a_session_over_from_a_process_that_does_not_react() {
    let home = tempfile::tempdir().expect("home");
    let file = saved_session(home.path());
    let mut frozen = open_session(home.path(), &file, "unused");
    frozen.until("gpt-4o");

    let mut next = open_session(home.path(), &file, "unused");
    next.until("is open in another process (pid ");
    let holder = next.until(")").parse().expect("process id");
    next.until("Take over (stop it there)? [y/N]");
    // A stopped process gets SIGTERM only when it continues, which nobody makes it do.
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(holder),
        nix::sys::signal::Signal::SIGSTOP,
    )
    .expect("stop");
    next.send("y\n");
    let taking_over = next.until(TERMINAL_STARTED);
    assert!(
        taking_over.contains(&format!("Stopping the other process (pid {holder}")),
        "{}",
        taking_over.escape_debug()
    );
    frozen.until("ENDED ");
    let killed = 128 + nix::sys::signal::Signal::SIGKILL as i32;
    assert_eq!(frozen.until(";"), killed.to_string());
}

#[test]
fn sigterm_ends_a_session_whose_event_loop_does_not_look_at_signals() {
    let home = tempfile::tempdir().expect("home");
    let editor = home.path().join("ed.sh");
    std::fs::write(
        &editor,
        "#!/bin/sh\necho \"EDITING pid=$PPID;\"\nwhile read -r _; do :; done\n",
    )
    .expect("editor");
    std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755)).expect("executable");
    let file = saved_session(home.path());
    let mut session = open_session(home.path(), &file, &editor.to_string_lossy());
    session.until("gpt-4o");
    // The event loop waits for the editor.
    session.send("\x07");
    session.until("EDITING pid=");
    let mhc = session.until(";").parse().expect("process id");
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(mhc),
        nix::sys::signal::Signal::SIGTERM,
    )
    .expect("signal");
    session.until("ENDED ");
    let terminated = 128 + nix::sys::signal::Signal::SIGTERM as i32;
    assert_eq!(session.until(";"), terminated.to_string());
}
