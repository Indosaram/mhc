//! Ctrl+Z and the external editor of the real `mhc` in a terminal, under a job-control shell.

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

struct Session {
    output: Receiver<Vec<u8>>,
    unread: Vec<u8>,
    input: Box<dyn Write + Send>,
    shell: Box<dyn Child + Send + Sync>,
    _terminal: Box<dyn MasterPty + Send>,
}

impl Session {
    fn start(home: &Path, editor: &str) -> Self {
        std::fs::create_dir_all(home.join(".omo")).expect("isolated omo state");
        std::fs::write(home.join(".omo/onboarding-completed"), "{}\n")
            .expect("onboarding already complete");
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 40,
                cols: 240,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("terminal");
        let mut command = CommandBuilder::new("/bin/sh");
        command.env_clear();
        command.env("PATH", std::env::var_os("PATH").unwrap_or_default());
        command.env("HOME", home);
        command.env("TERM", "xterm-256color");
        command.env("VISUAL", editor);
        command.cwd(home);
        command.args(["-c", JOB_SHELL, "sh", env!("CARGO_BIN_EXE_mhc")]);
        command.args(["--offline", "--no-session", "--no-approve"]);
        command.args(["--model", "openai/gpt-4o"]);
        let shell = pair.slave.spawn_command(command).expect("shell");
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
    // The terminal sends SIGINT to the editor and to mhc, which waits for it.
    session.send("\x03");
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
