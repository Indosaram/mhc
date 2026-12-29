//! Acceptance test 7 (resolver) and the path rules of test 11 (W part).

#[cfg(unix)]
use crate::common;

#[cfg(unix)]
#[tokio::test]
async fn t7_override_without_ast_grep_in_its_version_is_skipped() {
    use maho_ast_grep::resolve::{Toolchain, resolve};
    let dir = tempfile::tempdir().expect("tempdir");
    let impostor = common::fake::script(
        dir.path(),
        "impostor",
        "newgrp 1.0 (shadow tools)",
        "exit 0",
    );
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).expect("mkdir");
    let genuine = common::fake::program(&bin, "ast-grep", "exit 0");
    let toolchain = Toolchain {
        override_path: Some(impostor.to_string_lossy().into_owned()),
        path_dirs: vec![bin],
        platform: "linux".into(),
        arch: "x64".into(),
        ..Toolchain::default()
    };
    let found = resolve(&toolchain).await.expect("resolved");
    assert_eq!(found, genuine);
}

#[tokio::test]
async fn empty_file_and_missing_file_do_not_pass() {
    use maho_ast_grep::resolve::probe;
    let dir = tempfile::tempdir().expect("tempdir");
    let empty = dir.path().join("sg");
    std::fs::write(&empty, b"").expect("write");
    assert!(!probe(&empty).await);
    assert!(!probe(&dir.path().join("absent")).await);
}

#[cfg(unix)]
#[tokio::test]
async fn a_program_that_passed_the_probe_is_not_run_again() {
    use maho_ast_grep::resolve::probe;
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("tempdir");
    let runs = dir.path().join("runs");
    let program = dir.path().join("ast-grep");
    let text = format!(
        "#!/bin/sh\necho run >> '{}'\necho 'ast-grep 0.0.0-fake'\n",
        runs.display()
    );
    std::fs::write(&program, text).expect("write");
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    assert!(probe(&program).await);
    assert!(probe(&program).await);
    let log = std::fs::read_to_string(&runs).expect("runs log");
    assert_eq!(log.lines().count(), 1);
}

/// L-013: `npm install --global @ast-grep/cli` puts only wrappers on `PATH`; the program is in the
/// package, or in its platform package when install scripts are blocked.
#[cfg(unix)]
#[tokio::test]
async fn given_an_npm_global_install_on_windows_when_resolving_then_the_packaged_program_is_found()
{
    use maho_ast_grep::resolve::{Toolchain, resolve};
    for package in [
        "node_modules/@ast-grep/cli",
        "node_modules/@ast-grep/cli/node_modules/@ast-grep/cli-win32-x64-msvc",
    ] {
        let bin = tempfile::tempdir().expect("tempdir");
        for wrapper in ["ast-grep", "ast-grep.cmd", "ast-grep.ps1"] {
            common::fake::program(bin.path(), wrapper, "exit 0");
        }
        let package = bin.path().join(package);
        std::fs::create_dir_all(&package).expect("mkdir");
        let program = common::fake::program(&package, "ast-grep.exe", "exit 0");
        let toolchain = Toolchain {
            path_dirs: vec![bin.path().to_path_buf()],
            platform: "win32".into(),
            arch: "x64".into(),
            ..Toolchain::default()
        };
        let found = resolve(&toolchain).await.expect("resolved");
        assert_eq!(found, program);
    }
}

/// L-013: an `ast-grep.exe` anywhere on `PATH` comes before npm's packages, and no wrapper is ever
/// a candidate.
#[test]
fn npm_programs_come_after_every_exe_on_path_and_only_next_to_the_wrapper() {
    use maho_ast_grep::resolve::Toolchain;
    let npm = tempfile::tempdir().expect("tempdir");
    let other = tempfile::tempdir().expect("tempdir");
    let candidates = |platform: &str| {
        Toolchain {
            path_dirs: vec![npm.path().to_path_buf(), other.path().to_path_buf()],
            platform: platform.into(),
            arch: "arm64".into(),
            ..Toolchain::default()
        }
        .candidates()
    };
    let on_path = [
        npm.path().join("ast-grep.exe"),
        other.path().join("ast-grep.exe"),
        npm.path().join("sg.exe"),
        other.path().join("sg.exe"),
    ];
    assert_eq!(candidates("win32"), on_path);

    std::fs::write(npm.path().join("ast-grep.cmd"), "").expect("write");
    let cli = npm.path().join("node_modules/@ast-grep/cli");
    let mut expected = on_path.to_vec();
    expected.push(cli.join("ast-grep.exe"));
    expected.push(cli.join("node_modules/@ast-grep/cli-win32-arm64-msvc/ast-grep.exe"));
    assert_eq!(candidates("win32"), expected);
    assert_eq!(candidates("linux").len(), 4);
}

#[test]
fn managed_install_comes_before_path_and_brew_comes_last() {
    use maho_ast_grep::resolve::Toolchain;
    let toolchain = Toolchain {
        override_path: Some("/o/sg".into()),
        home: Some("/home/u".into()),
        path_dirs: vec!["/usr/bin".into()],
        brew_dirs: vec!["/opt/homebrew/bin".into()],
        platform: "darwin".into(),
        arch: "arm64".into(),
    };
    let list: Vec<String> = toolchain
        .candidates()
        .iter()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .collect();
    assert_eq!(list.first().map(String::as_str), Some("/o/sg"));
    assert!(list[1].ends_with(".omo/runtime/ast-grep/darwin-arm64/ast-grep"));
    assert!(
        list.iter().position(|p| p == "/usr/bin/ast-grep")
            < list.iter().position(|p| p == "/opt/homebrew/bin/ast-grep")
    );
    assert!(
        list.iter().position(|p| p == "/usr/bin/sg")
            < list.iter().position(|p| p == "/opt/homebrew/bin/ast-grep")
    );
}

#[test]
fn t11_windows_style_paths_are_relative_even_when_case_differs() {
    use maho_ast_grep::paths::relative_to;
    assert_eq!(
        relative_to("C:/Work/Proj", r"c:\work\proj\src\a.js"),
        "src/a.js"
    );
    assert_eq!(relative_to(r"C:\Work\Proj\", "C:/WORK/PROJ/b.js"), "b.js");
    assert_eq!(
        relative_to("C:/Work/Proj", "D:/other/x.js"),
        "D:/other/x.js"
    );
    assert_eq!(relative_to("/w/p", "/w/p/src/a.js"), "src/a.js");
    assert_eq!(relative_to("/w/p", "/w/other/a.js"), "/w/other/a.js");
    assert_eq!(relative_to("/w/p", "/w/pp/a.js"), "/w/pp/a.js");
}
