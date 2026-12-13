use crate::tool::types::EvalRuntimeInfo;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

pub fn js_runtime_info(
    node_version: &str,
    bun_version: Option<&str>,
    exec_path: &str,
) -> EvalRuntimeInfo {
    match bun_version.filter(|version| !version.is_empty()) {
        Some(version) => EvalRuntimeInfo {
            name: "bun".into(),
            version: version.into(),
            path: Some(exec_path.into()),
            isolation: None,
        },
        None => EvalRuntimeInfo {
            name: "node".into(),
            version: node_version.into(),
            path: Some(exec_path.into()),
            isolation: None,
        },
    }
}

pub fn js_runtime_label(node_version: &str, bun_version: Option<&str>) -> String {
    let runtime = js_runtime_info(node_version, bun_version, "");
    format!("{} {}", runtime.name, runtime.version)
}

// PERF-DIVERGENCE(senpi jsRuntimeInfo): upstream reads `process.versions` without spawning anything; this port spawned `<runtime> --version` on every extension registration, and now spawns it once per binary per process. The version string is identical.
/// Versions printed by the runtimes that have run `--version` successfully, by path. Registration
/// asks again for every session and the same file prints the same version. A failed run is not
/// kept: a runtime can be installed while mhc is up.
static VERSIONS: Mutex<BTreeMap<PathBuf, String>> = Mutex::new(BTreeMap::new());

/// What `<path> --version` printed without a leading `v`; `None` when it failed or printed nothing.
fn version_of(path: &Path) -> Option<String> {
    if let Some(version) = VERSIONS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(path)
    {
        return Some(version.clone());
    }
    let output = std::process::Command::new(path)
        .arg("--version")
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    let version = String::from_utf8_lossy(&output.stdout)
        .trim()
        .trim_start_matches('v')
        .to_owned();
    if version.is_empty() {
        return None;
    }
    VERSIONS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(path.to_path_buf(), version.clone());
    Some(version)
}

/// Identity of the bun/node binary the native JS kernel spawns, probed with `--version` on PATH.
/// Native counterpart of `jsRuntimeInfo()` reading `process.versions` in the host process.
pub fn probe_js_runtime_info(
    environment: &std::collections::HashMap<String, String>,
) -> EvalRuntimeInfo {
    let cwd = std::env::current_dir().unwrap_or_default();
    let probe = |command: &str| -> Option<(String, String)> {
        let path = crate::interpreters::resolve_command::resolve_command_path(
            command,
            environment,
            &cwd,
            cfg!(windows),
        )?;
        let version = version_of(&path)?;
        Some((version, path.to_string_lossy().into_owned()))
    };
    match probe("bun") {
        Some((version, path)) => js_runtime_info("", Some(&version), &path),
        None => {
            let (version, path) = probe("node").unwrap_or_else(|| (String::new(), "node".into()));
            js_runtime_info(&version, None, &path)
        }
    }
}
