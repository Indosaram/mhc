//! `~/.omo` holds an identity file and is where isolated tasks keep their worktrees: it is listed, globbed and searched
//! like any directory, and only the identity files in it stay hidden. HOME belongs to the whole process, so the checks
//! run in a child that has its own.

use maho_machine_ops::files::local_files::LocalFileOps;
use maho_machine_ops::{
    AbortSignal, DEFAULT_LIMITS, FileOps, GlobRequest, GrepRequest, ListRequest, MachineOpError,
    OpContext, OpErrorCode, OpPrincipal, OpScope, PolicyHooks, PrincipalKind, ReadRequest,
    with_device_identity_directory,
};
use std::path::{Path, PathBuf};

const PROBE: &str = "MAHO_IDENTITY_SHARED_HOME_PROBE";

fn context() -> OpContext {
    OpContext {
        scope: OpScope {
            id: "identity-shared-home".to_owned(),
            root: None,
        },
        principal: OpPrincipal {
            kind: PrincipalKind::LocalSession,
            id: "test".to_owned(),
        },
        signal: AbortSignal::default(),
        limits: DEFAULT_LIMITS,
        policy: PolicyHooks::default(),
        audit: None,
        path_lock: None,
    }
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn sorted_names(paths: impl Iterator<Item = PathBuf>) -> Vec<String> {
    let mut names: Vec<String> = paths
        .map(|path| {
            path.file_name()
                .expect("an entry has a name")
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

async fn list(files: &dyn FileOps, dir: &Path) -> Result<Vec<String>, MachineOpError> {
    let listed = files
        .list(ListRequest { path: text(dir) }, &context())
        .await?;
    Ok(sorted_names(
        listed
            .entries
            .into_iter()
            .map(|entry| PathBuf::from(entry.name)),
    ))
}

async fn glob(files: &dyn FileOps, dir: &Path) -> Result<Vec<String>, MachineOpError> {
    let globbed = files
        .glob(
            GlobRequest {
                pattern: "*".to_owned(),
                cwd: Some(text(dir)),
                limit: None,
            },
            &context(),
        )
        .await?;
    Ok(sorted_names(
        globbed.entries.into_iter().map(|entry| entry.path),
    ))
}

async fn grep(files: &dyn FileOps, path: &Path) -> Result<Vec<String>, MachineOpError> {
    let grepped = files
        .grep(
            GrepRequest {
                path: text(path),
                pattern: "needle".to_owned(),
                limit: None,
            },
            &context(),
        )
        .await?;
    Ok(sorted_names(
        grepped.matches.into_iter().map(|found| found.path),
    ))
}

fn assert_refused(outcome: Result<impl std::fmt::Debug, MachineOpError>, what: &Path) {
    let error = outcome.expect_err("a protected identity is refused");
    assert_eq!(error.code, OpErrorCode::PolicyDenied, "{error}");
    assert!(
        error.message.starts_with("IDENTITY_FILE_REFUSED"),
        "{}: {error}",
        what.display()
    );
}

async fn check_searches(omo: &Path, worktree: &Path) {
    // The walk, and fd where this machine has one.
    for files in [LocalFileOps::new_walking(), LocalFileOps::new(None)] {
        assert_eq!(list(&files, worktree).await.expect("list"), ["plain.txt"]);
        assert_eq!(glob(&files, worktree).await.expect("glob"), ["plain.txt"]);
        assert_eq!(grep(&files, worktree).await.expect("grep"), ["plain.txt"]);
        assert_eq!(
            list(&files, omo).await.expect("list ~/.omo"),
            ["agent", "settings.txt"]
        );
        assert_eq!(
            glob(&files, omo).await.expect("glob ~/.omo"),
            ["agent", "plain.txt", "settings.txt", "wt", "x"]
        );
        assert_eq!(
            grep(&files, omo).await.expect("grep ~/.omo"),
            ["plain.txt", "settings.txt"]
        );
    }
}

async fn check(home: &Path) {
    // Given: the identity and its siblings beside a settings file, and a worktree holding a file and hard links to them
    let omo = home.join(".omo");
    let worktree = omo.join("agent").join("wt").join("x");
    let service = omo.join("device-service");
    std::fs::create_dir_all(&worktree).expect("mkdir worktree");
    std::fs::create_dir(&service).expect("mkdir service");
    let identities = [
        "device-identity.json",
        "device-identity.pending",
        "device-identity.json.bak",
        "device-identity.json.12.tmp",
    ]
    .map(|name| omo.join(name));
    for (index, identity) in identities.iter().enumerate() {
        std::fs::write(identity, format!("needle {index}\n")).expect("write identity");
        std::fs::hard_link(identity, worktree.join(format!("alias{index}.txt")))
            .expect("hard link");
    }
    for path in [
        omo.join("settings.txt"),
        service.join("notes.txt"),
        worktree.join("plain.txt"),
    ] {
        std::fs::write(path, "needle\n").expect("write fixture");
    }

    // Then: each search answers without them, also when an override names ~/.omo itself
    check_searches(&omo, &worktree).await;
    with_device_identity_directory(Some(omo.clone()), check_searches(&omo, &worktree)).await;

    // And: named directly they are still refused, as is the whole service directory
    let files = LocalFileOps::new_walking();
    for (index, identity) in identities.iter().enumerate() {
        for path in [identity.clone(), worktree.join(format!("alias{index}.txt"))] {
            let read = ReadRequest {
                path: text(&path),
                offset: None,
                limit_bytes: None,
            };
            assert_refused(files.read(read, &context()).await, &path);
            assert_refused(grep(&files, &path).await, &path);
        }
    }
    assert_refused(list(&files, &service).await, &service);
    assert_refused(glob(&files, &service).await, &service);
    assert_refused(grep(&files, &service).await, &service);

    #[cfg(unix)]
    check_fd_excludes(home, &omo).await;
}

/// fd is told to leave the identity files out, so its `--max-results` counts only what is returned.
#[cfg(unix)]
async fn check_fd_excludes(home: &Path, omo: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let fd = home.join("fd");
    std::fs::write(&fd, "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$0.args\"\n").expect("write stub fd");
    std::fs::set_permissions(&fd, std::fs::Permissions::from_mode(0o755))
        .expect("make the stub executable");
    let args_file = home.join("fd.args");
    let files = LocalFileOps::new(Some(std::sync::Arc::new(move || {
        let fd = fd.clone();
        Box::pin(async move { Some(fd) })
    })));

    assert!(glob(&files, omo).await.expect("glob").is_empty());

    let recorded = std::fs::read_to_string(args_file).expect("the stub recorded its arguments");
    let args: Vec<&str> = recorded.lines().collect();
    let mut excluded: Vec<&str> = args
        .windows(2)
        .filter(|pair| pair[0] == "--exclude")
        .map(|pair| pair[1])
        .collect();
    excluded.sort_unstable();
    assert_eq!(
        excluded,
        [
            "/device-identity.json",
            "/device-identity.json.12.tmp",
            "/device-identity.json.bak",
            "/device-identity.pending",
            "/device-service",
        ]
    );
}

#[test]
fn a_directory_below_the_shared_home_is_searched_without_the_identity_files() {
    if let Some(home) = std::env::var_os(PROBE) {
        tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(check(Path::new(&home)));
        return;
    }
    let home = tempfile::tempdir().expect("tempdir");
    let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args([
            "--exact",
            "identity_shared_home::a_directory_below_the_shared_home_is_searched_without_the_identity_files",
            "--nocapture",
        ])
        .env(PROBE, home.path())
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("OMO_DEVICE_SERVICE_STATE_DIR")
        .output()
        .expect("run the child");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
