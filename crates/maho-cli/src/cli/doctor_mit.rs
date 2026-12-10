//! `mhc doctor`: the CLI face of [`maho_doctor`], which builds the read-only report of the harness
//! configuration (sources, load diagnostics, config profile), the session-start model profile
//! resolution, project trust, the credential store, task categories and the ast-grep program. This
//! module adds the package integrity check, which needs the install layout. The `/doctor` slash
//! command renders the library report in the TUI.
//! The `omo` build keeps its own `doctor` module.

use crate::native_update::manifest::{relative_path, sha256};
pub use maho_doctor::{available_models, DoctorReport};
use std::path::Path;

const USAGE: &str = "Usage: mhc doctor

Read-only checks, one section each: Configuration (files found and loaded, problems, active
profile), Model profile (the model the session-start profile resolves to), Project trust,
Credentials (auth.json is readable), Task categories (each configured category has a usable
model), ast-grep (the program the ast-grep tools run) and Package (the installed executables
match manifest.json). Exits 1 when a check reports FAIL.";

pub fn run_doctor(args: &[String]) -> Result<i32, String> {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("{USAGE}");
        return Ok(0);
    }
    if let Some(unknown) = args.first() {
        maho_core::output_guard::maho_write_stderr(&format!(
            "mhc doctor: unknown argument \"{unknown}\"\n{USAGE}\n"
        ));
        return Ok(2);
    }
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    let env = maho_config::process_env();
    let inventory = maho_doctor::model_inventory()?;
    let mut inputs = maho_doctor::DoctorInputs::from_process();
    if let Some(inventory) = &inventory {
        inputs
            .provider_problems
            .clone_from(&inventory.provider_problems);
    }
    let available = inventory.map(|inventory| inventory.available);
    let mut report = maho_doctor::build_report_with(&cwd, &env, available.as_deref(), &inputs);
    report.lines.push(String::new());
    report.lines.push("Package".to_owned());
    match std::env::current_exe() {
        Ok(exe) => match exe.parent() {
            Some(dir) => report.lines.extend(package_lines(dir)),
            None => report
                .lines
                .push("WARN the executable's directory is unknown".to_owned()),
        },
        Err(_) => report
            .lines
            .push("WARN the running executable cannot be located".to_owned()),
    }
    println!("{}", report.lines.join("\n"));
    Ok(i32::from(maho_doctor::any_failed(&report.lines)))
}

/// Package integrity: every executable `manifest.json` in `dir` lists has the recorded SHA-256.
fn package_lines(dir: &Path) -> Vec<String> {
    let manifest_path = dir.join("manifest.json");
    let content = match std::fs::read_to_string(&manifest_path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return vec![
                "WARN manifest.json is not available next to the executable (normal for a development build)"
                    .to_owned(),
            ];
        }
        Err(error) => return vec![format!("FAIL manifest.json cannot be read: {error}")],
    };
    let manifest: serde_json::Value = match serde_json::from_str(&content) {
        Ok(manifest) => manifest,
        Err(error) => return vec![format!("FAIL manifest.json is not valid JSON: {error}")],
    };
    let Some(executables) = manifest
        .get("executables")
        .and_then(serde_json::Value::as_array)
    else {
        return vec!["FAIL manifest.json has no executables list".to_owned()];
    };
    let mut lines = Vec::new();
    for entry in executables {
        let path = entry
            .get("path")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let Ok(relative) = relative_path(path) else {
            lines.push(format!(
                "FAIL native executable: {path} is not a safe package path"
            ));
            continue;
        };
        let expected = entry
            .get("sha256")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let matches = sha256(&dir.join(relative))
            .is_ok_and(|actual| !expected.is_empty() && actual.eq_ignore_ascii_case(expected));
        let verdict = if matches { "PASS" } else { "FAIL" };
        lines.push(format!("{verdict} native executable: {path}"));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn write_manifest(dir: &Path, path: &str, hash: &str) {
        let manifest = serde_json::json!({
            "schemaVersion": 1,
            "executables": [{ "path": path, "sha256": hash, "size": 3, "mode": "0755" }],
        });
        std::fs::write(dir.join("manifest.json"), manifest.to_string()).expect("manifest");
    }

    fn hash_of(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    #[test]
    fn given_matching_executable_when_checked_then_package_passes() {
        let dir = tempfile::tempdir().expect("dir");
        std::fs::write(dir.path().join("mhc"), b"abc").expect("exe");
        write_manifest(dir.path(), "mhc", &hash_of(b"abc").to_uppercase());
        assert_eq!(
            package_lines(dir.path()),
            vec!["PASS native executable: mhc".to_owned()]
        );
    }

    #[test]
    fn given_changed_executable_when_checked_then_package_fails() {
        let dir = tempfile::tempdir().expect("dir");
        std::fs::write(dir.path().join("mhc"), b"abd").expect("exe");
        write_manifest(dir.path(), "mhc", &hash_of(b"abc"));
        let lines = package_lines(dir.path());
        assert_eq!(lines, vec!["FAIL native executable: mhc".to_owned()]);
        assert!(maho_doctor::any_failed(&lines));
    }

    #[test]
    fn given_escaping_path_when_checked_then_package_fails() {
        let dir = tempfile::tempdir().expect("dir");
        write_manifest(dir.path(), "../outside/mhc", &hash_of(b"abc"));
        let lines = package_lines(dir.path());
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].starts_with("FAIL native executable: ../outside/mhc"),
            "{lines:?}"
        );
    }

    #[test]
    fn given_no_manifest_when_checked_then_package_warns() {
        let dir = tempfile::tempdir().expect("dir");
        let lines = package_lines(dir.path());
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("WARN "), "{lines:?}");
        assert!(!maho_doctor::any_failed(&lines));
    }

    #[test]
    fn given_manifest_without_executables_when_checked_then_package_fails() {
        let dir = tempfile::tempdir().expect("dir");
        std::fs::write(dir.path().join("manifest.json"), "{}").expect("manifest");
        assert!(maho_doctor::any_failed(&package_lines(dir.path())));
    }
}
