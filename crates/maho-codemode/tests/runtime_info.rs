use maho_codemode::extension::runtime_info::*;

#[test]
fn bun_marker_selects_runtime_identity() {
    assert_eq!(
        js_runtime_info("24.1.0", Some("1.4.0"), "/bin/bun").name,
        "bun"
    );
    assert_eq!(
        js_runtime_info("24.1.0", Some(""), "/bin/node").name,
        "node"
    );
    assert_eq!(
        js_runtime_info("24.1.0", None, "/bin/node").version,
        "24.1.0"
    );
}

#[test]
fn bun_identity_preserves_version_and_path() {
    let runtime = js_runtime_info("26.7.0", Some("1.4.0"), "/opt/bun/bin/bun");
    assert_eq!(runtime.version, "1.4.0");
    assert_eq!(runtime.path.as_deref(), Some("/opt/bun/bin/bun"));
}

#[test]
fn bun_runtime_label_uses_bun_version() {
    assert_eq!(js_runtime_label("26.7.0", Some("1.4.0")), "bun 1.4.0");
}

#[test]
fn node_runtime_label_uses_node_version() {
    assert_eq!(js_runtime_label("26.7.0", None), "node 26.7.0");
}

#[test]
fn probe_without_runtime_on_path_falls_back_to_node_identity() {
    let runtime = probe_js_runtime_info(&std::collections::HashMap::from([(
        "PATH".to_owned(),
        String::new(),
    )]));
    assert_eq!(runtime.name, "node");
    assert_eq!(runtime.version, "");
}

#[cfg(unix)]
mod fake_runtime {
    use super::*;
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    /// A PATH holding one `bun` that appends to `runs` each time it runs, prints `v1.4.0` and
    /// exits with `code`.
    fn path_with_bun(dir: &Path, code: i32) -> HashMap<String, String> {
        let log = dir.join("runs");
        let log = log.display();
        let script = format!("#!/bin/sh\necho run >> '{log}'\necho v1.4.0\nexit {code}\n");
        let bun = dir.join("bun");
        std::fs::write(&bun, script).expect("write bun");
        std::fs::set_permissions(&bun, std::fs::Permissions::from_mode(0o755)).expect("chmod bun");
        let path = dir.to_string_lossy().into_owned();
        HashMap::from([("PATH".to_owned(), path)])
    }

    fn runs(dir: &Path) -> usize {
        std::fs::read_to_string(dir.join("runs")).map_or(0, |log| log.lines().count())
    }

    #[test]
    fn a_runtime_that_reported_its_version_is_not_run_again() {
        let dir = tempfile::tempdir().unwrap();
        let environment = path_with_bun(dir.path(), 0);
        let first = probe_js_runtime_info(&environment);
        let second = probe_js_runtime_info(&environment);
        assert_eq!(first.name, "bun");
        assert_eq!(first.version, "1.4.0");
        assert_eq!(second.version, first.version);
        assert_eq!(runs(dir.path()), 1);
    }

    #[test]
    fn a_runtime_that_failed_is_run_again() {
        let dir = tempfile::tempdir().unwrap();
        let environment = path_with_bun(dir.path(), 1);
        assert_eq!(probe_js_runtime_info(&environment).name, "node");
        assert_eq!(probe_js_runtime_info(&environment).name, "node");
        assert_eq!(runs(dir.path()), 2);
    }
}

#[cfg(windows)]
#[test]
fn a_bun_that_is_only_a_cmd_file_is_probed() {
    let dir = tempfile::tempdir().unwrap();
    let shim = dir.path().join("bun.cmd");
    std::fs::write(&shim, "@echo v1.4.0\r\n").unwrap();
    let runtime = probe_js_runtime_info(&std::collections::HashMap::from([(
        "Path".to_owned(),
        dir.path().to_string_lossy().into_owned(),
    )]));
    assert_eq!(runtime.name, "bun");
    assert_eq!(runtime.version, "1.4.0");
    assert_eq!(
        runtime.path.as_deref().map(std::path::Path::new),
        Some(shim.as_path())
    );
}
