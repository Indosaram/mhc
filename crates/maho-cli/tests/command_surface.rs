//! Subprocess checks of the public command surface (docs/cleanroom/specs/cli-surface.md): every
//! command listed in help answers its own `--help`/`-h` without becoming a chat prompt, and the
//! `senpi-install` / `import-omo` commands behave as specified through the shipped binary.
//!
//! `ulw-loop` is listed in help; its `--help` case passes once the `mhc ulw-loop` dispatcher lands.

use crate::help_fast_path::parse_help_command_phrases;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

const EXIT_DEADLINE: Duration = Duration::from_secs(120);

struct Sandbox {
    root: tempfile::TempDir,
}

impl Sandbox {
    fn new() -> Self {
        Self {
            root: tempfile::tempdir().expect("sandbox"),
        }
    }

    fn path(&self) -> &Path {
        self.root.path()
    }

    fn agent_dir(&self) -> PathBuf {
        self.path().join("agent")
    }

    /// The binary with nothing from the developer's environment: no provider keys, a private home,
    /// agent directory and memory stores, offline, stdin closed.
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mhc"));
        command
            .env_clear()
            .env("HOME", self.path())
            .env("USERPROFILE", self.path())
            .env("MAHO_CODING_AGENT_DIR", self.agent_dir())
            .env("MAHO_MEMORY_HOME", self.path().join("memory"))
            .env("MNEMOPI_DATA_DIR", self.path().join("mnemopi"))
            .env("PI_OFFLINE", "1")
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .current_dir(self.path())
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        run_bounded(self.command(args))
    }
}

/// Waits for exit on a helper thread with a deadline; a child that outlives it is killed.
fn run_bounded(mut command: Command) -> Output {
    let child = command.spawn().expect("spawn mhc");
    let pid = child.id();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(child.wait_with_output());
    });
    match receiver.recv_timeout(EXIT_DEADLINE) {
        Ok(output) => output.expect("wait for mhc"),
        Err(_) => {
            #[cfg(unix)]
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
            #[cfg(windows)]
            let _ = Command::new("taskkill")
                .args(["/F", "/PID", &pid.to_string()])
                .status();
            panic!("mhc (pid {pid}) did not exit within {EXIT_DEADLINE:?}");
        }
    }
}

fn stdout_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn session_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(listing) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    listing
        .flatten()
        .flat_map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                session_files(&path)
            } else if path
                .extension()
                .is_some_and(|extension| extension == "jsonl")
            {
                vec![path]
            } else {
                Vec::new()
            }
        })
        .collect()
}

fn every_listed_command_answers(flag: &str) {
    // Given the sandbox and the top-level help it prints.
    let sandbox = Sandbox::new();
    let top = sandbox.run(&["--help"]);
    assert!(top.status.success(), "mhc --help: {}", stderr_of(&top));
    let top = stdout_of(&top);
    let phrases = parse_help_command_phrases(include_str!("../src/cli/help.txt"));
    assert!(!phrases.is_empty());
    let mut failures = Vec::new();
    for phrase in &phrases {
        // When `mhc <phrase> <flag>` runs.
        let mut args: Vec<&str> = phrase.split(' ').collect();
        args.push(flag);
        let output = sandbox.run(&args);
        let stdout = stdout_of(&output);
        // Then it exits 0 with that command's own usage, not the top-level help.
        if !output.status.success() {
            failures.push(format!(
                "`mhc {phrase} {flag}` exited {:?}: {}",
                output.status.code(),
                stderr_of(&output)
            ));
        } else if !stdout.contains(&format!("mhc {phrase}")) {
            failures.push(format!(
                "`mhc {phrase} {flag}` stdout does not name `mhc {phrase}`"
            ));
        } else if stdout == top {
            failures.push(format!("`mhc {phrase} {flag}` printed the top-level help"));
        }
    }
    // And no session was created by any of them.
    let sessions = session_files(&sandbox.agent_dir().join("sessions"));
    assert!(sessions.is_empty(), "help created sessions: {sessions:?}");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn every_listed_command_answers_its_own_long_help() {
    every_listed_command_answers("--help");
}

#[test]
fn every_listed_command_answers_its_own_short_help() {
    every_listed_command_answers("-h");
}

#[test]
fn top_level_help_lists_mcp_config_even_after_a_stale_cache_from_another_build() {
    let mcp_config_line = "--mcp-config <value>        Attach MCP servers for this session only";
    // Given a fresh sandbox, whose first help loads the extensions for their flags.
    let sandbox = Sandbox::new();
    let first = sandbox.run(&["--help"]);
    assert!(first.status.success(), "{}", stderr_of(&first));
    assert!(stdout_of(&first).contains(mcp_config_line));
    // And a cache entry rewritten as if another build of the same version had written it.
    let cache = sandbox.agent_dir().join("cache/help-flags.json");
    let mut file: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&cache).expect("help cache")).unwrap();
    let executable = Path::new(env!("CARGO_BIN_EXE_mhc")).file_name().unwrap();
    for entry in file["scopes"].as_object_mut().unwrap().values_mut() {
        entry["flags"]
            .as_array_mut()
            .unwrap()
            .retain(|flag| flag["name"] != "mcp-config");
        for input in entry["inputs"].as_array_mut().unwrap() {
            if Path::new(input["path"].as_str().unwrap()).file_name() == Some(executable) {
                input["state"] = serde_json::json!("f:0:0");
            }
        }
    }
    std::fs::write(&cache, serde_json::to_vec(&file).unwrap()).unwrap();
    // When help runs again.
    let second = sandbox.run(&["--help"]);
    // Then the stale entry is not served and --mcp-config is listed with its description.
    assert!(second.status.success(), "{}", stderr_of(&second));
    assert!(stdout_of(&second).contains(mcp_config_line));
}

#[test]
fn an_unknown_word_falls_through_to_the_top_level_help() {
    // Given the top-level help.
    let sandbox = Sandbox::new();
    let top = stdout_of(&sandbox.run(&["--help"]));
    // When an unlisted word asks for help.
    let output = sandbox.run(&["no-such-command", "--help"]);
    // Then it gets exactly the top-level help, which proves the per-command check can see a fall-through.
    assert!(output.status.success(), "{}", stderr_of(&output));
    assert_eq!(stdout_of(&output), top);
}

#[test]
fn host_session_help_prints_its_own_usage() {
    // Given the sandbox.
    let sandbox = Sandbox::new();
    for flag in ["--help", "-h"] {
        // When asking `host session` for help.
        let output = sandbox.run(&["host", "session", flag]);
        // Then it exits 0 with its usage under the mhc command name.
        let stdout = stdout_of(&output);
        assert!(output.status.success(), "{flag}: {}", stderr_of(&output));
        assert!(
            stdout.starts_with("Usage: mhc host session"),
            "{flag}: {stdout}"
        );
    }
}

#[test]
fn memory_help_lists_its_subcommands() {
    // Given the sandbox.
    let sandbox = Sandbox::new();
    // When asking for memory help.
    let output = sandbox.run(&["memory", "--help"]);
    // Then it starts with its usage line and lists status and search.
    let stdout = stdout_of(&output);
    assert!(stdout.starts_with("Usage: mhc memory"), "{stdout}");
    assert!(
        stdout.contains("status") && stdout.contains("search"),
        "{stdout}"
    );
}

#[test]
fn permission_flags_that_cannot_be_combined_exit_two() {
    let sandbox = Sandbox::new();
    for args in [
        ["--permission", "bash=deny", "--permission", "bash=allow"],
        [
            "--permission-preset",
            "read-only",
            "--permission-preset",
            "full-access",
        ],
    ] {
        // Given two values of which the second would undo the first.
        let mut args = args.to_vec();
        args.extend(["-p", "hello"]);
        // When it runs.
        let output = sandbox.run(&args);
        // Then it exits 2, names the flag and starts nothing.
        let stderr = stderr_of(&output);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(stderr.contains(&format!("Error: {} ", args[0])), "{stderr}");
    }
}

#[test]
fn senpi_install_needs_a_known_action() {
    let sandbox = Sandbox::new();
    for args in [vec!["senpi-install"], vec!["senpi-install", "frob"]] {
        // Given no action or an unknown one.
        // When it runs.
        let output = sandbox.run(&args);
        // Then it exits 1 naming both actions, and writes no settings.
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        let stderr = stderr_of(&output);
        assert!(
            stderr.contains("install") && stderr.contains("uninstall"),
            "{stderr}"
        );
        assert!(!sandbox.agent_dir().join("settings.json").exists());
    }
}

#[test]
fn senpi_install_registers_and_unregisters_the_plugin() {
    // Given a plugin directory named by the override variable.
    let sandbox = Sandbox::new();
    let plugin = sandbox.path().join("plugin");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("package.json"),
        r#"{"name":"@code-yeongyu/omo-senpi"}"#,
    )
    .unwrap();
    let run = |action: &str| {
        let mut command = sandbox.command(&["senpi-install", action]);
        command.env("OMO_SENPI_PLUGIN_PATH", &plugin);
        run_bounded(command)
    };
    // When installing.
    let installed = run("install");
    // Then one JSON line reports success and the settings list the plugin.
    assert_eq!(
        installed.status.code(),
        Some(0),
        "{}",
        stderr_of(&installed)
    );
    let line: serde_json::Value = serde_json::from_str(stdout_of(&installed).trim()).unwrap();
    assert_eq!(line["ok"], serde_json::json!(true));
    assert_eq!(line["launcher_path"], serde_json::Value::Null);
    let settings = std::fs::read_to_string(sandbox.agent_dir().join("settings.json")).unwrap();
    let settings_json: serde_json::Value = serde_json::from_str(&settings).unwrap();
    assert!(
        settings_json["packages"]
            .as_array()
            .is_some_and(|packages| packages
                .iter()
                .any(|entry| entry.as_str() == Some(plugin.to_string_lossy().as_ref()))),
        "{settings}"
    );
    // When uninstalling.
    let removed = run("uninstall");
    // Then it reports the removal.
    let line: serde_json::Value = serde_json::from_str(stdout_of(&removed).trim()).unwrap();
    assert_eq!(line["removed"], serde_json::json!(true));
}

#[test]
fn senpi_install_failure_is_a_json_line_and_exit_one() {
    // Given no plugin directory.
    let sandbox = Sandbox::new();
    let mut command = sandbox.command(&["senpi-install", "install"]);
    command.env("OMO_SENPI_PLUGIN_PATH", sandbox.path().join("absent"));
    // When installing.
    let output = run_bounded(command);
    // Then stdout is a failure line naming the variable, exit 1, no settings written.
    assert_eq!(output.status.code(), Some(1));
    let line: serde_json::Value = serde_json::from_str(stdout_of(&output).trim()).unwrap();
    assert_eq!(line["ok"], serde_json::json!(false));
    assert!(
        line["error"]
            .as_str()
            .unwrap()
            .contains("OMO_SENPI_PLUGIN_PATH")
    );
    assert!(!sandbox.agent_dir().join("settings.json").exists());
}

#[test]
fn import_omo_is_a_no_op_when_mhc_already_reads_the_source() {
    // Given an agent directory at the default ~/.omo/agent and no override.
    let sandbox = Sandbox::new();
    let agent = sandbox.path().join(".omo/agent");
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::write(agent.join("settings.json"), "{}").unwrap();
    let listing = || {
        let mut names: Vec<_> = std::fs::read_dir(&agent)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let before = listing();
    let mut command = sandbox.command(&["import-omo"]);
    command.env_remove("MAHO_CODING_AGENT_DIR");
    // When importing without --from.
    let output = run_bounded(command);
    // Then it says nothing was imported and the directory is unchanged.
    assert_eq!(output.status.code(), Some(0), "{}", stderr_of(&output));
    assert!(
        stdout_of(&output).contains("nothing was imported"),
        "{}",
        stdout_of(&output)
    );
    assert_eq!(listing(), before);
}

#[test]
fn import_omo_rejects_bad_arguments_and_prints_its_usage() {
    let sandbox = Sandbox::new();
    // Given --from without a value / Then exit 1.
    assert_eq!(
        sandbox.run(&["import-omo", "--from"]).status.code(),
        Some(1)
    );
    // Given an unknown option / Then exit 1 naming it.
    let bogus = sandbox.run(&["import-omo", "--bogus"]);
    assert_eq!(bogus.status.code(), Some(1));
    assert!(
        stderr_of(&bogus).contains("--bogus"),
        "{}",
        stderr_of(&bogus)
    );
    // Given --help / Then exit 0 with the usage line.
    let help = sandbox.run(&["import-omo", "--help"]);
    assert_eq!(help.status.code(), Some(0));
    assert!(
        stdout_of(&help).contains("mhc import-omo [--from <directory>] [--force]"),
        "{}",
        stdout_of(&help)
    );
}

#[test]
fn import_omo_from_a_directory_reports_the_entry_count() {
    // Given a source with one settings file and a separate destination.
    let sandbox = Sandbox::new();
    let source = sandbox.path().join("src");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("settings.json"), "{\"a\":1}").unwrap();
    let destination = sandbox.path().join("dst");
    let mut command = sandbox.command(&["import-omo", "--from", &source.to_string_lossy()]);
    command.env("MAHO_CODING_AGENT_DIR", &destination);
    // When importing.
    let output = run_bounded(command);
    // Then one entry is reported and copied.
    assert_eq!(output.status.code(), Some(0), "{}", stderr_of(&output));
    assert!(
        stdout_of(&output).starts_with("Imported 1 entries into "),
        "{}",
        stdout_of(&output)
    );
    assert_eq!(
        std::fs::read_to_string(destination.join("settings.json")).unwrap(),
        "{\"a\":1}"
    );
}
