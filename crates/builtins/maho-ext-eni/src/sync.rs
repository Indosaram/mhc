//! Per-launch spell refresh.
//!
//! DIVERGENCE(pi-eni/core.ts): upstream ships the `spells/` tree inside the npm package and only ever
//! reads it. The native build has no package to carry 311 markdown files, so `--eni` clones the
//! upstream repository into the agent home, swaps the spell tree into place, and then starts the
//! session. `PI_ENI_OFFLINE=1` keeps the previous tree and skips the clone.

use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use crate::core::{EniPaths, count_spells_dir};

pub const DEFAULT_REPO: &str = "https://github.com/Indosaram/pi-eni.git";
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncOutcome {
    Updated { spells: usize },
    Skipped { reason: String },
    Failed { reason: String },
}

impl SyncOutcome {
    pub fn is_ok(&self) -> bool {
        !matches!(self, Self::Failed { .. })
    }
}

/// `PI_ENI_OFFLINE` set to anything but an empty value or `0` disables the network fetch.
pub fn offline_from_env(value: Option<OsString>) -> bool {
    match value {
        None => false,
        Some(value) => {
            let value = value.to_string_lossy();
            let value = value.trim();
            !matches!(value, "" | "0" | "false")
        }
    }
}

pub fn is_offline() -> bool {
    offline_from_env(std::env::var_os("PI_ENI_OFFLINE"))
}

fn staging_dir(paths: &EniPaths) -> PathBuf {
    paths.eni_home.join(".sync")
}

/// Replaces the synced tree with `source` atomically enough that a failure leaves the previous tree
/// in place: the old tree is renamed aside, the new one renamed in, and only then the copy dropped.
pub fn install_spells(source: &Path, bundled: &Path) -> std::io::Result<()> {
    if !source.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("staged spell tree missing at {}", source.display()),
        ));
    }
    let backup = bundled.with_extension("prev");
    if backup.exists() {
        fs::remove_dir_all(&backup)?;
    }
    let had_previous = bundled.exists();
    if had_previous {
        fs::rename(bundled, &backup)?;
    }
    if let Err(error) = fs::rename(source, bundled) {
        if had_previous {
            let _ = fs::rename(&backup, bundled);
        }
        return Err(error);
    }
    if had_previous {
        let _ = fs::remove_dir_all(&backup);
    }
    Ok(())
}

pub async fn refresh(paths: &EniPaths, repo: &str, timeout: Duration) -> SyncOutcome {
    if is_offline() {
        return SyncOutcome::Skipped {
            reason: "PI_ENI_OFFLINE is set".to_owned(),
        };
    }
    let staging = staging_dir(paths);
    if let Err(error) = fs::create_dir_all(&staging) {
        return SyncOutcome::Failed {
            reason: format!("cannot create {}: {error}", staging.display()),
        };
    }
    let repo_dir = staging.join("repo");
    if repo_dir.exists() {
        let _ = fs::remove_dir_all(&repo_dir);
    }

    let mut command = tokio::process::Command::new("git");
    command
        .args(["clone", "--depth", "1", "--single-branch", "--quiet"])
        .arg(repo)
        .arg(&repo_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    command.kill_on_drop(true);
    let exit = match tokio::time::timeout(timeout, command.output()).await {
        Err(_) => {
            cleanup(&staging);
            return SyncOutcome::Failed {
                reason: format!("git clone timed out after {}s", timeout.as_secs()),
            };
        }
        Ok(Err(error)) => {
            cleanup(&staging);
            return SyncOutcome::Failed {
                reason: format!("cannot run git: {error}"),
            };
        }
        Ok(Ok(output)) => output,
    };
    if !exit.status.success() {
        let stderr = String::from_utf8_lossy(&exit.stderr).trim().to_owned();
        cleanup(&staging);
        return SyncOutcome::Failed {
            reason: if stderr.is_empty() {
                format!("git clone exited with {}", exit.status)
            } else {
                format!("git clone failed: {stderr}")
            },
        };
    }

    let staged = repo_dir.join("spells");
    if !staged.is_dir() {
        cleanup(&staging);
        return SyncOutcome::Failed {
            reason: "upstream checkout has no spells/ directory".to_owned(),
        };
    }
    let spells = count_spells_dir(&staged);
    if spells == 0 {
        cleanup(&staging);
        return SyncOutcome::Failed {
            reason: "upstream spell tree is empty".to_owned(),
        };
    }
    if let Err(error) = install_spells(&staged, &paths.bundled_spell_dir) {
        cleanup(&staging);
        return SyncOutcome::Failed {
            reason: format!("cannot install spell tree: {error}"),
        };
    }
    cleanup(&staging);
    SyncOutcome::Updated { spells }
}

fn cleanup(staging: &Path) {
    let _ = fs::remove_dir_all(staging);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_flag_ignores_empty_and_false_values() {
        assert!(!offline_from_env(None));
        assert!(!offline_from_env(Some(OsString::from(""))));
        assert!(!offline_from_env(Some(OsString::from("0"))));
        assert!(!offline_from_env(Some(OsString::from("false"))));
        assert!(offline_from_env(Some(OsString::from("1"))));
        assert!(offline_from_env(Some(OsString::from("yes"))));
    }

    #[test]
    fn install_replaces_the_previous_tree() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bundled = dir.path().join("spells");
        let staged = dir.path().join("staged");
        fs::create_dir_all(bundled.join("old")).expect("old");
        fs::write(bundled.join("old/a.md"), "old").expect("old file");
        fs::create_dir_all(staged.join("new")).expect("new");
        fs::write(staged.join("new/b.md"), "new").expect("new file");

        install_spells(&staged, &bundled).expect("install");
        assert!(!bundled.join("old").exists());
        assert_eq!(
            fs::read_to_string(bundled.join("new/b.md")).expect("new file"),
            "new"
        );
        assert!(!bundled.with_extension("prev").exists());
    }

    #[test]
    fn failed_install_keeps_the_previous_tree() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bundled = dir.path().join("spells");
        fs::create_dir_all(bundled.join("old")).expect("old");
        fs::write(bundled.join("old/a.md"), "old").expect("old file");

        let missing = dir.path().join("missing");
        assert!(install_spells(&missing, &bundled).is_err());
        assert_eq!(
            fs::read_to_string(bundled.join("old/a.md")).expect("kept"),
            "old"
        );
    }
}
