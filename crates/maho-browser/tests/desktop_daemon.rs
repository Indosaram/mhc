//! The vendored desktop daemon, run for real with the local Python. Without the `cua` package it
//! still starts, reports the import error in its ready event, answers `ping`, and turns screen
//! actions into a clear error.
use maho_browser::computer::{
    ComputerBackend, DesktopDaemon, DesktopTarget, Point, install_daemon_script,
};
use std::time::Duration;

fn python() -> Option<&'static str> {
    let ok = std::process::Command::new("python3")
        .arg("-c")
        .arg("import sys; sys.exit(0 if sys.version_info >= (3, 8) else 1)")
        .status()
        .ok()?
        .success();
    ok.then_some("python3")
}

#[test]
fn daemon_starts_answers_and_reports_missing_cua() {
    let Some(python) = python() else {
        eprintln!("skipped: python3 unavailable");
        return;
    };
    let Ok(dir) = tempfile::tempdir() else { return };
    let script = install_daemon_script(dir.path()).unwrap_or_else(|error| panic!("{error}"));
    // Installing again reuses the same file.
    assert_eq!(install_daemon_script(dir.path()).ok(), Some(script.clone()));
    let mut daemon = DesktopDaemon::start(python, &script, Duration::from_secs(20))
        .unwrap_or_else(|error| panic!("daemon did not start: {error}"));
    assert_eq!(daemon.ready.version, "0.1.0");
    assert_eq!(daemon.ping().ok().as_deref(), Some("0.1.0"));
    assert_eq!(daemon.target, DesktopTarget::Localhost);
    assert_eq!(daemon.label(), "desktop");
    assert_eq!(daemon.list_sandboxes().map(|list| list.len()), Ok(0));
    if !daemon.ready.cua_available {
        assert!(daemon.ready.cua_import_error.is_some());
        let error = daemon.screenshot().err().unwrap_or_default();
        assert!(
            error.contains("cua Python package is not installed"),
            "{error}"
        );
        let error = daemon
            .click(Point { x: 1.0, y: 2.0 }, "left", 1, &[])
            .err()
            .unwrap_or_default();
        assert!(error.contains("-32001"), "{error}");
    }
    let unknown = daemon
        .call("teleport", serde_json::json!({}), None)
        .err()
        .unwrap_or_default();
    assert!(unknown.contains("Unknown method"), "{unknown}");
    assert!(daemon.move_to(Point { x: 0.0, y: 0.0 }).is_err());
    daemon.shutdown();
    assert!(daemon.ping().is_err());
}

#[cfg(unix)]
#[test]
fn the_daemon_script_lives_in_a_folder_only_this_user_can_use() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("tempdir");
    let mode = |path: &std::path::Path| {
        std::fs::metadata(path)
            .expect("script folder")
            .permissions()
            .mode()
            & 0o777
    };
    // A new folder, and one left open to others by an earlier version
    let created = dir.path().join("created");
    let existing = dir.path().join("existing");
    std::fs::create_dir(&existing).expect("existing folder");
    std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o777)).expect("open it");
    for folder in [&created, &existing] {
        install_daemon_script(folder).unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(mode(folder), 0o700, "{}", folder.display());
    }
    // A link planted in its place is refused, and the folder it leads to is left as it was
    let target = dir.path().join("target");
    std::fs::create_dir(&target).expect("link target");
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).expect("mode");
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&target, &link).expect("link");
    let error = install_daemon_script(&link).err().unwrap_or_default();
    assert!(error.contains("it is a link"), "{error}");
    assert_eq!(mode(&target), 0o755);
}

#[test]
fn a_missing_interpreter_is_reported() {
    let Ok(dir) = tempfile::tempdir() else { return };
    let Ok(script) = install_daemon_script(dir.path()) else {
        return;
    };
    let error = DesktopDaemon::start("/nonexistent/python3", &script, Duration::from_secs(5))
        .err()
        .unwrap_or_default();
    assert!(error.contains("cannot start the desktop daemon"), "{error}");
}
