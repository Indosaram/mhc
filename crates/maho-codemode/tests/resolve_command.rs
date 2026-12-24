use maho_codemode::interpreters::resolve_command::*;

#[cfg(unix)]
#[test]
fn ignores_non_executable_and_directories() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("probe"), "not executable").unwrap();
    let env = std::collections::HashMap::from([(
        "PATH".into(),
        root.path().to_string_lossy().into_owned(),
    )]);
    assert!(resolve_command_path("probe", &env, root.path(), false).is_none());
    assert!(
        resolve_command_path(&root.path().to_string_lossy(), &env, root.path(), false).is_none()
    );
}

#[cfg(unix)]
#[test]
fn slash_command_normalizes_dot_segments_without_resolving_symlinks() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("bin")).unwrap();
    let executable = root.path().join("bin/probe");
    std::fs::write(&executable, "fixture").unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
    symlink("bin", root.path().join("alias")).unwrap();
    let env = Default::default();
    assert_eq!(
        resolve_command_path("./bin/../alias/./probe", &env, root.path(), false),
        Some(root.path().join("alias/probe"))
    );
}

#[test]
fn windows_extension_candidates_prefer_lowercase_before_original() {
    let root = tempfile::tempdir().unwrap();
    for name in ["probe.exe", "probe.EXE"] {
        std::fs::write(root.path().join(name), "fixture").unwrap();
    }
    let env = std::collections::HashMap::from([
        ("PATH".into(), root.path().to_string_lossy().into_owned()),
        ("PATHEXT".into(), ".EXE".into()),
    ]);
    assert_eq!(
        resolve_command_path("probe", &env, root.path(), true),
        Some(root.path().join("probe.exe"))
    );
}

#[test]
fn injected_windows_resolution_splits_path_on_semicolons() {
    let root = tempfile::tempdir().unwrap();
    let first = root.path().join("missing");
    std::fs::write(root.path().join("probe.exe"), "fixture").unwrap();
    let env = std::collections::HashMap::from([
        (
            "PATH".into(),
            format!("{};{}", first.display(), root.path().display()),
        ),
        ("PATHEXT".into(), ".EXE".into()),
    ]);
    assert_eq!(
        resolve_command_path("probe", &env, root.path(), true),
        Some(root.path().join("probe.exe"))
    );
}

#[cfg(windows)]
#[test]
fn path_directory_trailing_backslash_does_not_add_separator() {
    let root = tempfile::tempdir().unwrap();
    let folder = root.path().join("folder");
    std::fs::create_dir(&folder).unwrap();
    let expected = folder.join("probe.exe");
    std::fs::write(&expected, "fixture").unwrap();
    let env = std::collections::HashMap::from([
        ("PATH".into(), format!("{}\\", folder.display())),
        ("PATHEXT".into(), ".EXE".into()),
    ]);
    assert_eq!(
        resolve_command_path("probe", &env, root.path(), true),
        Some(expected)
    );
}

#[test]
fn bun_installed_through_npm_is_started_by_its_own_exe() {
    let root = tempfile::tempdir().unwrap();
    // npm writes a shell script beside the .cmd; Windows can start only the latter.
    for name in ["bun", "bun.cmd"] {
        std::fs::write(root.path().join(name), "fixture").unwrap();
    }
    let shim = root.path().join("bun.cmd");
    let env = std::collections::HashMap::from([(
        "Path".into(),
        root.path().to_string_lossy().into_owned(),
    )]);
    let resolve = || resolve_runtime_path("bun", &env, root.path(), true);
    assert_eq!(resolve(), Some(shim));

    let bin = root.path().join("node_modules").join("bun").join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let exe = bin.join("bun.exe");
    std::fs::write(&exe, "fixture").unwrap();
    assert_eq!(resolve(), Some(exe.clone()));
    assert_eq!(
        runtime_program("bun", &env, root.path(), true),
        exe.into_os_string()
    );
    assert_eq!(runtime_program("bun", &env, root.path(), false), "bun");
}

#[test]
fn a_runtime_that_is_not_found_is_spawned_by_name() {
    let root = tempfile::tempdir().unwrap();
    assert_eq!(
        runtime_program("bun", &Default::default(), root.path(), true),
        "bun"
    );
}
