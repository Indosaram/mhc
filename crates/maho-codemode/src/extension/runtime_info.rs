use crate::tool::types::EvalRuntimeInfo;
use std::path::Path;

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

// PERF-DIVERGENCE(senpi jsRuntimeInfo): upstream reads `process.versions` without spawning anything; this port spawned `<runtime> --version` on every extension registration, and now spawns it once per binary per process, sharing the run with the interpreter detector's `bun --version` probe of the same binary. The version string is identical.
/// What `<path> --version` printed without a leading `v`; `None` when it failed or printed nothing.
/// Registration asks again for every session and the same file prints the same version, so a
/// successful run is kept for the process (with the interpreter detector's probes). A failed run
/// is not kept: a runtime can be installed while mhc is up.
fn version_of(path: &Path) -> Option<String> {
    let program = path.to_string_lossy();
    let args = ["--version".to_owned()];
    let stdout = match crate::interpreters::detect::known_output(&program, &args) {
        Some((stdout, _)) => stdout,
        None => {
            let output = std::process::Command::new(path)
                .args(&args)
                .output()
                .ok()
                .filter(|output| output.status.success())?;
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            crate::interpreters::detect::remember_output(&program, &args, (stdout.clone(), stderr));
            stdout
        }
    };
    let version = stdout.trim().trim_start_matches('v').to_owned();
    (!version.is_empty()).then_some(version)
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
