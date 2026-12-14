use crate::tool::types::EvalLanguage;
use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InterpreterDetection {
    Detected {
        path: String,
        version: String,
        resolved_path: Option<std::path::PathBuf>,
    },
    Unavailable,
}

pub struct InterpreterDetector {
    detected: Option<bool>,
    probe: InterpreterProbe,
}

pub type InterpreterProbe = std::sync::Arc<
    dyn Fn(
            String,
            Vec<String>,
            u64,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<(String, String), String>> + Send>,
        > + Send
        + Sync,
>;

impl InterpreterDetector {
    pub fn new(_node_version: String, _windows: bool) -> Self {
        Self::with_probe(std::sync::Arc::new(|command, args, timeout_ms| {
            Box::pin(probe_once((command, args), timeout_ms))
        }))
    }

    pub fn with_probe(probe: InterpreterProbe) -> Self {
        Self {
            detected: None,
            probe,
        }
    }

    pub async fn detect(&mut self, language: EvalLanguage) -> InterpreterDetection {
        if language != EvalLanguage::Js {
            return InterpreterDetection::Unavailable;
        }
        let available = match self.detected {
            Some(available) => available,
            None => {
                let available = (self.probe)("bun".into(), vec!["--version".into()], 3000)
                    .await
                    .is_ok();
                self.detected = Some(available);
                available
            }
        };
        if available {
            InterpreterDetection::Detected {
                path: "bun".into(),
                version: String::new(),
                resolved_path: None,
            }
        } else {
            InterpreterDetection::Unavailable
        }
    }
}

type ProbeKey = (String, Vec<String>);
type ProbeOutput = (String, String);

// PERF-DIVERGENCE(senpi codemode InterpreterDetector): upstream detects once per detector; this port builds a detector for every session start, so it keeps the output of each probe command line that succeeded for the rest of the process. The detection result is identical.
/// Output of the probe command lines that have succeeded in this process: the same `bun --version`
/// prints the same text. A failed probe is not kept, because a runtime can be installed while mhc
/// is up. A bare command is keyed (and run) by its resolved path, so the extension's runtime-info
/// probe of that same binary (`extension::runtime_info`) reuses the output instead of a second run.
static KNOWN: Mutex<BTreeMap<ProbeKey, ProbeOutput>> = Mutex::new(BTreeMap::new());

/// The output an earlier successful run of `program args` left in this process.
pub(crate) fn known_output(program: &str, args: &[String]) -> Option<ProbeOutput> {
    KNOWN
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&(program.to_owned(), args.to_vec()))
        .cloned()
}

/// Keeps the output of a successful run of `program args` for the rest of the process.
pub(crate) fn remember_output(program: &str, args: &[String], output: ProbeOutput) {
    KNOWN
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert((program.to_owned(), args.to_vec()), output);
}

/// The path a bare command resolves to on this process's PATH (Unix: the same `execvp` lookup the
/// spawn does); other commands, and every command on Windows, are kept as given, because
/// Windows' own `bun.exe` lookup differs from `resolve_command_path`'s PATHEXT walk.
fn resolved_program(command: String) -> String {
    if cfg!(windows) || command.contains(['/', '\\']) {
        return command;
    }
    let environment = std::env::vars().collect();
    let cwd = std::env::current_dir().unwrap_or_default();
    super::resolve_command::resolve_command_path(&command, &environment, &cwd, cfg!(windows))
        .map_or(command, |path| path.to_string_lossy().into_owned())
}

/// Runs the probe command line unless an earlier run of it succeeded in this process.
async fn probe_once((command, args): ProbeKey, timeout_ms: u64) -> Result<ProbeOutput, String> {
    let key = (resolved_program(command), args);
    if let Some(output) = known_output(&key.0, &key.1) {
        return Ok(output);
    }
    let output = run_probe(&key, timeout_ms).await?;
    remember_output(&key.0, &key.1, output.clone());
    Ok(output)
}

async fn run_probe(key: &ProbeKey, timeout_ms: u64) -> Result<ProbeOutput, String> {
    let mut process = tokio::process::Command::new(&key.0);
    process.args(&key.1).kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_millis(timeout_ms), process.output())
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err("bun probe failed".into());
    }
    Ok((
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    /// A probe program that logs each run to the returned file and exits with `code`.
    fn probe_program(dir: &Path, code: i32) -> (PathBuf, PathBuf) {
        let program = dir.join("probe");
        let runs = dir.join("runs");
        let log = runs.display();
        let script = format!("#!/bin/sh\necho run >> '{log}'\nexit {code}\n");
        std::fs::write(&program, script).expect("write probe");
        let executable = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(&program, executable).expect("chmod probe");
        (program, runs)
    }

    fn run_count(runs: &Path) -> usize {
        std::fs::read_to_string(runs).map_or(0, |log| log.lines().count())
    }

    async fn probe_with_new_detector(program: &Path) -> Result<ProbeOutput, String> {
        let detector = InterpreterDetector::new(String::new(), false);
        let command = program.to_string_lossy().into_owned();
        (detector.probe)(command, vec!["--version".into()], 10_000).await
    }

    #[tokio::test]
    async fn a_successful_probe_runs_once_for_every_detector() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (program, runs) = probe_program(dir.path(), 0);
        let first = probe_with_new_detector(&program).await;
        let second = probe_with_new_detector(&program).await;
        assert!(first.is_ok());
        assert_eq!(second, first);
        assert_eq!(run_count(&runs), 1);
    }

    #[tokio::test]
    async fn a_failed_probe_runs_again_for_the_next_detector() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (program, runs) = probe_program(dir.path(), 1);
        assert!(probe_with_new_detector(&program).await.is_err());
        assert!(probe_with_new_detector(&program).await.is_err());
        assert_eq!(run_count(&runs), 2);
    }

    #[tokio::test]
    async fn the_runtime_info_probe_reuses_the_detector_run_of_the_same_bun() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runs = dir.path().join("runs");
        let bun = dir.path().join("bun");
        let script = format!("#!/bin/sh\necho run >> '{}'\necho v1.4.0\n", runs.display());
        std::fs::write(&bun, script).expect("write bun");
        std::fs::set_permissions(&bun, std::fs::Permissions::from_mode(0o755)).expect("chmod bun");
        assert!(probe_with_new_detector(&bun).await.is_ok());
        let path = dir.path().to_string_lossy().into_owned();
        let environment = std::collections::HashMap::from([("PATH".to_owned(), path)]);
        let runtime = crate::extension::runtime_info::probe_js_runtime_info(&environment);
        assert_eq!(runtime.name, "bun");
        assert_eq!(runtime.version, "1.4.0");
        assert_eq!(run_count(&runs), 1);
    }
}
