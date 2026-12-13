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
/// is up.
static KNOWN: Mutex<BTreeMap<ProbeKey, ProbeOutput>> = Mutex::new(BTreeMap::new());

/// Runs the probe command line unless an earlier run of it succeeded in this process.
async fn probe_once(key: ProbeKey, timeout_ms: u64) -> Result<ProbeOutput, String> {
    let known = KNOWN
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
        .cloned();
    if let Some(output) = known {
        return Ok(output);
    }
    let output = run_probe(&key, timeout_ms).await?;
    KNOWN
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(key, output.clone());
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
}
