#![allow(dead_code)]

use crate::native_update_support;
use native_update_support::*;

use std::path::{Path, PathBuf};
use std::process::Output;

fn repo_script(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(name)
}

fn stage_env(fx: &Fixture, command: &mut tokio::process::Command) {
    command
        .env("HOME", &fx.home)
        .env("MAHO_CODING_AGENT_DIR", &fx.agent)
        .env_remove("__PI_INTERNAL_SPAWN")
        .env_remove("MHC_UPDATE_RELEASE_URL")
        .current_dir(&fx.home)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if cfg!(windows) {
        command.env("USERPROFILE", &fx.home);
    }
}

/// `sh install.sh` on unix, `powershell.exe -File install.ps1` on windows.
/// `MHC_PACKAGE_DIR` is an extracted package; nothing is downloaded and PATH is left alone.
fn installer(fx: &Fixture, package: &Path) -> tokio::process::Command {
    let mut command = if cfg!(windows) {
        let mut command = tokio::process::Command::new("powershell.exe");
        command.args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ]);
        command.arg(repo_script("install.ps1"));
        command
    } else {
        let mut command = tokio::process::Command::new("sh");
        command.arg(repo_script("install.sh"));
        command
    };
    installer_env(fx, package, &mut command);
    command
}

fn installer_env(fx: &Fixture, package: &Path, command: &mut tokio::process::Command) {
    command
        .env("MHC_PACKAGE_DIR", package)
        .env("MHC_INSTALL_DIR", &fx.root)
        .env("MHC_BIN_DIR", fx.dir.path().join("bin"))
        .env("MHC_NO_PATH_UPDATE", "1");
    stage_env(fx, command);
}

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let src = entry.path();
        let dest = to.join(entry.file_name());
        if src.is_dir() {
            copy_tree(&src, &dest)?;
        } else {
            copy_file_cheap(&src, &dest)?;
        }
    }
    Ok(())
}

fn built(work: &Path, name: &str, payload: Payload) -> PathBuf {
    let parent = work.join(name);
    std::fs::create_dir_all(&parent).expect("package parent directory");
    let package = build_package(&parent, payload);
    let payload_exe = package.join(format!("mhc{}", std::env::consts::EXE_SUFFIX));
    assert!(payload_exe.is_file(), "missing {}", payload_exe.display());
    assert!(
        package.join("manifest.json").is_file(),
        "missing manifest in {}",
        package.display()
    );
    package
}

fn probe(version: &str) -> Payload {
    Payload::Probe {
        version: version.to_owned(),
        fail_when_installed: false,
    }
}

fn expect_ok(output: &Output, action: &str) {
    assert!(
        output.status.success(),
        "{action} failed ({:?})\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

fn reported_version(stdout: &[u8]) -> String {
    let text = String::from_utf8(stdout.to_vec()).expect("version stdout is utf-8");
    let trimmed = text.trim();
    trimmed
        .strip_prefix(['v', 'V'])
        .unwrap_or(trimmed)
        .to_owned()
}

async fn launcher_version(fx: &Fixture) -> String {
    let mut command = mhc(fx, &launcher(fx));
    command.arg("--version");
    let output = run(command).await;
    expect_ok(&output, "launcher --version");
    reported_version(&output.stdout)
}

/// Flat real package at `R` (no `current.json`), then the installer migrates it under the probe.
async fn install_flat_then_probe(fx: &Fixture, work: &Path) {
    copy_tree(&built(work, "real", Payload::RealMhc), &fx.root).expect("copy flat package");
    assert!(
        !fx.root.join("current.json").exists(),
        "flat layout has no current.json"
    );
    let output = run(installer(fx, &built(work, "new", probe(NEW_VERSION)))).await;
    expect_ok(&output, "installer over flat layout");
    let real = real_version();
    assert!(
        String::from_utf8_lossy(&output.stdout).contains(&format!("Installed mhc {NEW_VERSION}")),
        "stdout: {}",
        String::from_utf8_lossy(&output.stdout),
    );
    assert_eq!(pointer(fx), (NEW_VERSION.to_owned(), Some(real.clone())));
    assert!(
        versions(fx).contains(&real),
        "versions/{real} missing, have {:?}",
        versions(fx)
    );
}

#[tokio::test]
async fn installer_bootstrap() {
    let fx = fixture();
    let work = scratch_dir();
    let package = built(work.path(), "real", Payload::RealMhc);
    let output = run(installer(&fx, &package)).await;
    expect_ok(&output, "installer bootstrap");
    let version = real_version();
    assert!(
        String::from_utf8_lossy(&output.stdout).contains(&format!("Installed mhc {version}")),
        "stdout: {}",
        String::from_utf8_lossy(&output.stdout),
    );
    assert_eq!(pointer(&fx), (version.clone(), None));
    assert_eq!(launcher_version(&fx).await, version);
}

#[tokio::test]
async fn flat_migration() {
    let fx = fixture();
    let work = scratch_dir();
    install_flat_then_probe(&fx, work.path()).await;
}

#[tokio::test]
async fn update_after_migration() {
    let fx = fixture();
    let work = scratch_dir();
    install_flat_then_probe(&fx, work.path()).await;

    let package = built(work.path(), "newer", probe(NEWER_VERSION));
    let dist = work.path().join("dist");
    std::fs::create_dir_all(&dist).expect("archive directory");
    let (archive_path, sha) = archive(&package, &dist);
    let asset = archive_path
        .file_name()
        .and_then(|name| name.to_str())
        .expect("archive file name");
    let server = serve_release(NEWER_VERSION, &archive_path, format!("{sha}  {asset}\n")).await;

    // `current` is the probe after migration, so drive the update from the migrated real payload.
    // Its own session lease keeps versions/<real> during this run; retention is covered elsewhere.
    let real = real_version();
    let migrated = fx
        .root
        .join("versions")
        .join(&real)
        .join(format!("mhc{}", std::env::consts::EXE_SUFFIX));
    let mut command = mhc(&fx, &migrated);
    command
        .arg("update")
        .env("MHC_UPDATE_RELEASE_URL", &server.url)
        .env_remove("MAHO_BRAND");
    let output = run(command).await;
    expect_ok(&output, "migrated mhc update");
    let stdout = String::from_utf8(output.stdout).expect("update stdout is utf-8");
    assert!(
        stdout.contains(&format!("Installed mhc {NEWER_VERSION}")),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr),
    );
    assert_eq!(
        pointer(&fx),
        (NEWER_VERSION.to_owned(), Some(NEW_VERSION.to_owned()))
    );
    assert_eq!(launcher_version(&fx).await, NEWER_VERSION);
}

fn exe(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

fn installed_file(fx: &Fixture, version: &str, name: &str) -> PathBuf {
    fx.root.join("versions").join(version).join(name)
}

/// Swaps in a new file without writing through the hard link to the file other tests stage, which Windows may
/// refuse to delete while another test runs it.
fn replace_executable(path: &Path, aside: &Path, bytes: &[u8]) {
    std::fs::rename(path, aside).expect("move the executable aside");
    std::fs::write(path, bytes).expect("write the replacement executable");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
            .expect("make the replacement executable");
    }
}

/// A probe package whose launcher cannot start anything.
fn package_with_broken_launcher(work: &Path, name: &str, version: &str) -> PathBuf {
    let package = built(work, name, probe(version));
    replace_executable(
        &package.join(exe("mhc-launcher")),
        &work.join(format!("{name}-launcher")),
        b"#!/bin/sh\nexit 3\n",
    );
    package
}

fn truncate(path: &Path) {
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|file| file.set_len(16))
        .expect("truncate installed file");
}

fn read(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

/// Entries an unfinished or failed install would leave in the root.
fn leftovers(fx: &Fixture) -> Vec<String> {
    std::fs::read_dir(&fx.root)
        .expect("list install root")
        .map(|entry| entry.expect("install root entry").file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| {
            [".install.", ".damaged-", ".mhc."]
                .iter()
                .any(|prefix| name.starts_with(prefix))
        })
        .collect()
}

/// PowerShell wraps error text at the console width, so white space is ignored.
fn assert_refused(output: &Output, reason: &str) {
    let squash = |text: &str| text.split_whitespace().collect::<String>();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "the installer must fail");
    assert!(
        squash(&stderr).contains(&squash(reason)),
        "expected {reason:?} in stderr:\n{stderr}"
    );
}

/// Installs the probe as `NEW_VERSION`, applies `damage`, installs the same package again and expects a
/// working install.
async fn reinstall_repairs(damage: impl FnOnce(&Fixture)) -> Fixture {
    let fx = fixture();
    let work = scratch_dir();
    let package = built(work.path(), "package", probe(NEW_VERSION));
    expect_ok(&run(installer(&fx, &package)).await, "first install");
    damage(&fx);
    expect_ok(&run(installer(&fx, &package)).await, "reinstall");
    assert_eq!(launcher_version(&fx).await, NEW_VERSION);
    assert_eq!(pointer(&fx), (NEW_VERSION.to_owned(), None));
    for name in [exe("mhc"), exe("lsp-daemon"), "manifest.json".to_owned()] {
        assert!(
            read(&installed_file(&fx, NEW_VERSION, &name)) == read(&package.join(&name)),
            "{name} differs from the package"
        );
    }
    assert!(leftovers(&fx).is_empty(), "{:?}", leftovers(&fx));
    fx
}

#[tokio::test]
async fn reinstall_repairs_a_truncated_payload() {
    reinstall_repairs(|fx| truncate(&installed_file(fx, NEW_VERSION, &exe("mhc")))).await;
}

#[tokio::test]
async fn reinstall_repairs_a_truncated_helper() {
    reinstall_repairs(|fx| truncate(&installed_file(fx, NEW_VERSION, &exe("lsp-daemon")))).await;
}

#[tokio::test]
async fn reinstall_repairs_a_truncated_manifest() {
    reinstall_repairs(|fx| truncate(&installed_file(fx, NEW_VERSION, "manifest.json"))).await;
}

#[tokio::test]
async fn reinstall_replaces_a_malformed_pointer_and_keeps_a_copy() {
    let malformed = br#"{"schemaVersion":1,"current":"9999"#;
    let fx = reinstall_repairs(|fx| {
        std::fs::write(fx.root.join("current.json"), malformed).expect("damage the pointer");
    })
    .await;
    assert_eq!(read(&fx.root.join(".current.json.bad")), malformed);
}

#[tokio::test]
async fn reinstall_restores_a_missing_pointer() {
    reinstall_repairs(|fx| {
        std::fs::remove_file(fx.root.join("current.json")).expect("remove the pointer");
    })
    .await;
}

#[tokio::test]
async fn reinstall_restores_a_missing_launcher() {
    reinstall_repairs(|fx| std::fs::remove_file(launcher(fx)).expect("remove the launcher")).await;
}

/// An update killed between its two renames on Windows: the old launcher stands aside, the new one waits and
/// there is no `mhc.exe`. Running the installer again is the recovery.
#[tokio::test]
async fn reinstall_recovers_from_a_launcher_swap_that_was_killed() {
    let fx = fixture();
    let work = scratch_dir();
    let package = built(work.path(), "package", probe(NEW_VERSION));
    expect_ok(&run(installer(&fx, &package)).await, "first install");
    std::fs::rename(launcher(&fx), fx.root.join(exe(".mhc.old-killed"))).expect("old launcher");
    std::fs::copy(
        package.join(exe("mhc-launcher")),
        fx.root.join(exe(".mhc.new-killed")),
    )
    .expect("staged launcher");
    expect_ok(&run(installer(&fx, &package)).await, "reinstall");
    assert_eq!(launcher_version(&fx).await, NEW_VERSION);
    assert_eq!(pointer(&fx), (NEW_VERSION.to_owned(), None));
}

/// Caches that the scripts of a package write beside themselves are not damage.
#[tokio::test]
async fn reinstall_reuses_a_package_with_extra_files() {
    let fx = reinstall_repairs(|fx| {
        std::fs::write(installed_file(fx, NEW_VERSION, "cache"), "cache").expect("write a cache");
    })
    .await;
    assert_eq!(read(&installed_file(&fx, NEW_VERSION, "cache")), b"cache");
}

#[tokio::test]
async fn a_healthy_package_with_different_content_is_refused() {
    let fx = fixture();
    let work = scratch_dir();
    let package = built(work.path(), "first", probe(NEW_VERSION));
    expect_ok(&run(installer(&fx, &package)).await, "first install");
    // Same version, different manifest.
    let other = built(
        work.path(),
        "other",
        Payload::Probe {
            version: NEW_VERSION.to_owned(),
            fail_when_installed: true,
        },
    );
    let output = run(installer(&fx, &other)).await;
    assert_refused(&output, "already exists with different content");
    assert!(
        read(&installed_file(&fx, NEW_VERSION, "manifest.json"))
            == read(&package.join("manifest.json"))
    );
    assert_eq!(launcher_version(&fx).await, NEW_VERSION);
}

#[tokio::test]
async fn a_damaged_version_in_use_is_not_replaced() {
    let fx = fixture();
    let work = scratch_dir();
    let package = built(work.path(), "package", probe(NEW_VERSION));
    expect_ok(&run(installer(&fx, &package)).await, "first install");
    let helper = installed_file(&fx, NEW_VERSION, &exe("lsp-daemon"));
    truncate(&helper);

    let session = maho_cli::native_update::install::SessionLease::acquire(&fx.root, NEW_VERSION)
        .expect("session lease");
    let output = run(installer(&fx, &package)).await;
    assert_refused(
        &output,
        &format!("mhc {NEW_VERSION} is damaged but in use; close all mhc sessions"),
    );
    assert_eq!(read(&helper).len(), 16, "the version stays untouched");
    assert!(leftovers(&fx).is_empty(), "{:?}", leftovers(&fx));

    drop(session);
    expect_ok(&run(installer(&fx, &package)).await, "repair");
    assert!(read(&helper) == read(&package.join(exe("lsp-daemon"))));
}

#[tokio::test]
async fn an_outdated_launcher_is_replaced() {
    let fx = fixture();
    let work = scratch_dir();
    let old = built(work.path(), "old", probe(NEW_VERSION));
    expect_ok(&run(installer(&fx, &old)).await, "first install");
    std::fs::remove_file(launcher(&fx)).expect("remove the launcher");
    std::fs::write(launcher(&fx), "outdated launcher").expect("write an outdated launcher");

    let new = built(work.path(), "new", probe(NEWER_VERSION));
    expect_ok(&run(installer(&fx, &new)).await, "second install");
    assert!(read(&launcher(&fx)) == read(&new.join(exe("mhc-launcher"))));
    assert_eq!(launcher_version(&fx).await, NEWER_VERSION);
    assert!(leftovers(&fx).is_empty(), "{:?}", leftovers(&fx));
}

#[tokio::test]
async fn a_failing_new_launcher_leaves_the_old_install_working() {
    let fx = fixture();
    let work = scratch_dir();
    let old = built(work.path(), "old", probe(NEW_VERSION));
    expect_ok(&run(installer(&fx, &old)).await, "first install");

    let new = package_with_broken_launcher(work.path(), "new", NEWER_VERSION);
    let output = run(installer(&fx, &new)).await;
    assert_refused(&output, "the previous state was restored");
    assert!(read(&launcher(&fx)) == read(&old.join(exe("mhc-launcher"))));
    assert_eq!(pointer(&fx), (NEW_VERSION.to_owned(), None));
    assert_eq!(launcher_version(&fx).await, NEW_VERSION);
    assert!(leftovers(&fx).is_empty(), "{:?}", leftovers(&fx));
}

#[tokio::test]
async fn a_failed_flat_migration_is_undone() {
    let fx = fixture();
    let work = scratch_dir();
    let old = built(work.path(), "old", probe(NEW_VERSION));
    copy_tree(&old, &fx.root).expect("copy flat package");

    let new = package_with_broken_launcher(work.path(), "new", NEWER_VERSION);
    let output = run(installer(&fx, &new)).await;
    assert_refused(&output, "the previous state was restored");
    assert!(!fx.root.join("current.json").exists());
    assert!(!fx.root.join("versions").join(NEW_VERSION).exists());
    assert!(fx.root.join("licenses").join("LICENSE").is_file());
    assert_eq!(launcher_version(&fx).await, NEW_VERSION, "the flat payload");
}

/// A migration killed at either end of its last two moves is completed by the next install.
#[tokio::test]
async fn an_interrupted_flat_migration_is_completed() {
    for payload_moved in [false, true] {
        let fx = fixture();
        let work = scratch_dir();
        copy_tree(&built(work.path(), "old", probe(NEW_VERSION)), &fx.root)
            .expect("copy flat package");
        let package = fx.root.join("versions").join(NEW_VERSION);
        std::fs::create_dir_all(&package).expect("version directory");
        for entry in std::fs::read_dir(&fx.root).expect("list flat root") {
            let name = entry.expect("flat entry").file_name();
            let stays = name == "versions"
                || name == "manifest.json"
                || (name == exe("mhc").as_str() && !payload_moved);
            if !stays {
                std::fs::rename(fx.root.join(&name), package.join(&name)).expect("move entry");
            }
        }

        let new = built(work.path(), "new", probe(NEWER_VERSION));
        expect_ok(&run(installer(&fx, &new)).await, "continue the migration");
        assert_migrated(&fx).await;
    }
}

async fn assert_migrated(fx: &Fixture) {
    assert_eq!(
        pointer(fx),
        (NEWER_VERSION.to_owned(), Some(NEW_VERSION.to_owned()))
    );
    assert_eq!(launcher_version(fx).await, NEWER_VERSION);
    assert!(!fx.root.join("manifest.json").exists());
    for name in [
        exe("mhc"),
        "manifest.json".to_owned(),
        "licenses".to_owned(),
    ] {
        let path = installed_file(fx, NEW_VERSION, &name);
        assert!(path.exists(), "missing {}", path.display());
    }
}

/// Installs `NEW_VERSION`, then runs `install` with a `NEWER_VERSION` package whose launcher differs and
/// expects it to fail without touching the first install.
async fn failed_copy_keeps_the_install(
    install: impl FnOnce(&Fixture, &Path) -> tokio::process::Command,
) -> Output {
    let fx = fixture();
    let work = scratch_dir();
    let old = built(work.path(), "old", probe(NEW_VERSION));
    expect_ok(&run(installer(&fx, &old)).await, "first install");
    let new = package_with_broken_launcher(work.path(), "new", NEWER_VERSION);
    let output = run(install(&fx, &new)).await;
    assert!(!output.status.success(), "{output:?}");
    assert!(read(&launcher(&fx)) == read(&old.join(exe("mhc-launcher"))));
    assert_eq!(pointer(&fx), (NEW_VERSION.to_owned(), None));
    assert_eq!(launcher_version(&fx).await, NEW_VERSION);
    assert!(leftovers(&fx).is_empty(), "{:?}", leftovers(&fx));
    output
}

#[tokio::test]
async fn a_running_updater_stops_the_installer() {
    let fx = fixture();
    let work = scratch_dir();
    let package = built(work.path(), "package", probe(NEW_VERSION));
    let _updater = hold_update_lock(&fx);
    let output = run(installer(&fx, &package)).await;
    assert_refused(&output, "another mhc update or install is running");
    assert!(versions(&fx).is_empty());
}

/// The lock `mhc update` holds while it runs.
fn hold_update_lock(fx: &Fixture) -> std::fs::File {
    let lock = std::fs::File::create(fx.root.join(".update.lock")).expect("create the update lock");
    lock.try_lock().expect("take the update lock");
    lock
}

#[cfg(unix)]
mod unix {
    use super::*;

    use std::ffi::OsString;
    use std::os::unix::fs::PermissionsExt;

    fn write_script(directory: &Path, name: &str, body: &str) {
        std::fs::create_dir_all(directory).expect("script directory");
        let path = directory.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("make script executable");
    }

    /// PATH with `directory` ahead of the real one.
    fn path_with(directory: &Path) -> OsString {
        let path = std::env::var_os("PATH").expect("PATH");
        let entries = std::iter::once(directory.to_path_buf()).chain(std::env::split_paths(&path));
        std::env::join_paths(entries).expect("join PATH")
    }

    fn fake_machine(directory: &Path, system: &str, machine: &str, translated: &str) {
        write_script(
            directory,
            "uname",
            &format!("case \"$1\" in -s) echo {system} ;; -m) echo {machine} ;; esac"),
        );
        write_script(directory, "sysctl", &format!("echo {translated}"));
    }

    /// Other users of a shared install must be able to read the pointer and to share the version lock.
    #[tokio::test]
    async fn a_private_umask_still_installs_files_other_users_can_read() {
        let fx = fixture();
        let work = scratch_dir();
        let package = built(work.path(), "package", probe(NEW_VERSION));
        let mut command = tokio::process::Command::new("sh");
        command
            .args(["-c", "umask 077 && exec sh \"$1\"", "sh"])
            .arg(repo_script("install.sh"));
        installer_env(&fx, &package, &mut command);
        expect_ok(&run(command).await, "install with umask 077");
        let mode = |path: PathBuf| {
            std::fs::metadata(&path)
                .unwrap_or_else(|error| panic!("inspect {}: {error}", path.display()))
                .permissions()
                .mode()
                & 0o777
        };
        let lock = fx.root.join("versions").join(format!("{NEW_VERSION}.lock"));
        assert_eq!(mode(lock), 0o644);
        assert_eq!(mode(fx.root.join("current.json")), 0o644);
        assert_eq!(mode(launcher(&fx)), 0o755);
        assert_eq!(mode(installed_file(&fx, NEW_VERSION, "mhc")), 0o755);
    }

    /// Mode 000 stands for a lock file another user made under umask 077. The session holds the version's
    /// folder instead, and the owner's installer opens the file to everyone for the next one.
    #[tokio::test]
    async fn a_session_that_may_not_open_the_lock_file_stops_a_repair() {
        let fx = fixture();
        let work = scratch_dir();
        let package = built(work.path(), "package", probe(NEW_VERSION));
        expect_ok(&run(installer(&fx, &package)).await, "first install");
        truncate(&installed_file(&fx, NEW_VERSION, "lsp-daemon"));
        let lock = fx.root.join("versions").join(format!("{NEW_VERSION}.lock"));
        let set_mode = |mode| {
            std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(mode))
                .expect("lock file mode");
        };
        set_mode(0o000);
        let session =
            maho_cli::native_update::install::SessionLease::acquire(&fx.root, NEW_VERSION)
                .expect("the session starts");
        assert!(session.is_some());
        set_mode(0o600);

        assert_refused(
            &run(installer(&fx, &package)).await,
            &format!("mhc {NEW_VERSION} is damaged but in use; close all mhc sessions"),
        );
        let mode = std::fs::metadata(&lock)
            .expect("lock file")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o644);
        drop(session);
        expect_ok(&run(installer(&fx, &package)).await, "repair");
    }

    /// macOS has no flock(1); the installer takes the same lock through perl.
    #[tokio::test]
    async fn a_running_updater_stops_the_installer_without_flock() {
        let fx = fixture();
        let work = scratch_dir();
        let package = built(work.path(), "package", probe(NEW_VERSION));
        let tools = work.path().join("tools");
        for tool in ["sh", "uname", "mkdir", "perl"] {
            let program =
                maho_support::which_safe(tool).unwrap_or_else(|| panic!("{tool} is not on PATH"));
            write_script(
                &tools,
                tool,
                &format!("exec '{}' \"$@\"", program.display()),
            );
        }
        let _updater = hold_update_lock(&fx);
        let mut command = installer(&fx, &package);
        command.env("PATH", &tools);
        assert_refused(
            &run(command).await,
            "another mhc update or install is running",
        );
        assert!(versions(&fx).is_empty());
    }

    #[tokio::test]
    async fn an_interrupted_install_removes_its_work_directory() {
        let fx = fixture();
        let work = scratch_dir();
        let package = built(work.path(), "package", probe(NEW_VERSION));
        let tools = work.path().join("tools");
        // TERM arrives while the package is being copied. HUP takes the same path, but a shell cannot trap it
        // when the test run itself was started under nohup.
        write_script(&tools, "cp", "kill -TERM \"$PPID\"");
        let mut command = installer(&fx, &package);
        command.env("PATH", path_with(&tools));
        let output = run(command).await;
        assert_eq!(output.status.code(), Some(143), "{output:?}");
        assert!(leftovers(&fx).is_empty(), "{:?}", leftovers(&fx));
        assert!(versions(&fx).is_empty());
    }

    /// The disk fills up, or the user presses Ctrl+C, while the launcher or its backup is being copied.
    #[tokio::test]
    async fn an_unfinished_launcher_copy_keeps_the_old_launcher() {
        let cp = maho_support::which_safe("cp").expect("cp is not on PATH");
        for (action, code) in [("exit 1", 1), ("kill -TERM \"$PPID\"; exit 0", 143)] {
            for file in ["launcher.new", "launcher.old"] {
                let tools = scratch_dir();
                write_script(
                    tools.path(),
                    "cp",
                    &format!(
                        "for target; do :; done\n\
                         case \"$target\" in */{file}) echo partial >\"$target\"; {action} ;; esac\n\
                         exec '{}' \"$@\"",
                        cp.display()
                    ),
                );
                let output = failed_copy_keeps_the_install(|fx, package| {
                    let mut command = installer(fx, package);
                    command.env("PATH", path_with(tools.path()));
                    command
                })
                .await;
                assert_eq!(output.status.code(), Some(code), "{file}: {output:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_killed_flat_migration_is_completed_by_the_next_install() {
        let mv = maho_support::which_safe("mv").expect("mv is not on PATH");
        for last_moved in ["licenses", "mhc"] {
            let fx = fixture();
            let work = scratch_dir();
            let old = built(work.path(), "old", probe(NEW_VERSION));
            copy_tree(&old, &fx.root).expect("copy flat package");
            let new = built(work.path(), "new", probe(NEWER_VERSION));
            let tools = work.path().join("tools");
            // Descriptor 9 holds the update lock; it must be free before the killed installer is reported.
            write_script(
                &tools,
                "mv",
                &format!(
                    "'{}' \"$@\" || exit\n\
                     case \"$1\" in */root/{last_moved}) exec 9>&-; kill -KILL \"$PPID\" ;; esac",
                    mv.display()
                ),
            );
            let mut command = installer(&fx, &new);
            command.env("PATH", path_with(&tools));
            let output = run(command).await;
            assert_eq!(output.status.code(), None, "{output:?}");

            expect_ok(&run(installer(&fx, &new)).await, "continue the migration");
            assert_migrated(&fx).await;
        }
    }

    #[tokio::test]
    async fn the_path_hint_names_the_file_the_shell_reads() {
        let fx = fixture();
        let work = scratch_dir();
        let package = built(work.path(), "package", probe(NEW_VERSION));
        let bash = if cfg!(target_os = "macos") {
            ".bash_profile"
        } else {
            ".bashrc"
        };
        for (shell, file) in [
            ("/bin/zsh", Some(".zshrc")),
            ("/bin/bash", Some(bash)),
            ("/usr/bin/fish", None),
            ("/bin/dash", Some(".profile")),
        ] {
            let mut command = installer(&fx, &package);
            command.env("SHELL", shell);
            let output = run(command).await;
            expect_ok(&output, shell);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let expected = match file {
                Some(file) => format!(">> \"{}\"", fx.home.join(file).display()),
                None => format!("fish_add_path \"{}\"", fx.dir.path().join("bin").display()),
            };
            assert!(stdout.contains(&expected), "{shell}: {stdout}");
            assert!(stdout.contains("open a new terminal"), "{shell}: {stdout}");
        }
    }

    #[tokio::test]
    async fn platforms_without_a_release_are_refused() {
        let work = scratch_dir();
        for (system, machine) in [("Linux", "aarch64"), ("Darwin", "x86_64")] {
            let fx = fixture();
            let tools = work.path().join(system);
            fake_machine(&tools, system, machine, "0");
            let mut command = installer(&fx, work.path());
            command.env("PATH", path_with(&tools));
            assert_refused(
                &run(command).await,
                &format!("no prebuilt mhc for {system} {machine}"),
            );
        }
    }

    #[tokio::test]
    async fn rosetta_installs_the_apple_silicon_package() {
        let fx = fixture();
        let work = scratch_dir();
        fake_machine(work.path(), "Darwin", "x86_64", "1");
        let mut command = installer(&fx, work.path());
        command
            .env("PATH", path_with(work.path()))
            .env_remove("MHC_PACKAGE_DIR")
            .env("MHC_INSTALL_BASE_URL", "file:///no-such-mhc-release");
        assert_refused(
            &run(command).await,
            "download failed: file:///no-such-mhc-release/mhc-macos-aarch64.tar.gz",
        );
    }
}

#[cfg(windows)]
mod windows {
    use super::*;

    use std::os::windows::fs::OpenOptionsExt;

    const FILE_SHARE_READ: u32 = 1;

    /// A scanner that never lets go of the launcher: the installer gives up after its bounded retries and the
    /// old install still works.
    #[tokio::test]
    async fn a_locked_launcher_ends_with_the_cause_and_the_old_install() {
        let fx = fixture();
        let work = scratch_dir();
        let old = built(work.path(), "old", probe(NEW_VERSION));
        expect_ok(&run(installer(&fx, &old)).await, "first install");
        let new = package_with_broken_launcher(work.path(), "new", NEWER_VERSION);

        let scanner = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(launcher(&fx))
            .expect("hold the launcher");
        let output = run(installer(&fx, &new)).await;
        drop(scanner);
        assert_refused(&output, "another program (often antivirus) is using");
        assert_eq!(pointer(&fx), (NEW_VERSION.to_owned(), None));
        assert_eq!(launcher_version(&fx).await, NEW_VERSION);
        assert!(leftovers(&fx).is_empty(), "{:?}", leftovers(&fx));
    }

    /// `exit` leaves the script like Ctrl+C does: only its `finally` blocks run.
    #[tokio::test]
    async fn an_unfinished_launcher_copy_keeps_the_old_launcher() {
        for action in ["throw 'disk full'", "exit 130"] {
            for partial in ["", "[IO.File]::WriteAllText($Destination, 'partial');"] {
                let script = format!(
                    "function Copy-Item {{ param($LiteralPath, $Destination, [switch]$Recurse, [switch]$Force) \
                     if ($Destination -like '*launcher.exe') {{ {partial} {action} }} \
                     Microsoft.PowerShell.Management\\Copy-Item @PSBoundParameters }}; \
                     & $env:MHC_TEST_INSTALLER"
                );
                failed_copy_keeps_the_install(|fx, package| {
                    let mut command = tokio::process::Command::new("powershell.exe");
                    command
                        .args([
                            "-NoProfile",
                            "-NonInteractive",
                            "-ExecutionPolicy",
                            "Bypass",
                        ])
                        .args(["-Command", &script])
                        .env("MHC_TEST_INSTALLER", repo_script("install.ps1"));
                    installer_env(fx, package, &mut command);
                    command
                })
                .await;
            }
        }
    }

    /// A private key below HKEY_CURRENT_USER, removed when the test ends.
    struct TestKey(String);

    impl TestKey {
        fn reg(&self, action: &str, args: &[&str]) -> Output {
            std::process::Command::new("reg.exe")
                .arg(action)
                .arg(format!("HKCU\\{}", self.0))
                .args(args)
                .output()
                .expect("run reg.exe")
        }
    }

    impl Drop for TestKey {
        fn drop(&mut self) {
            self.reg("delete", &["/f"]);
        }
    }

    #[tokio::test]
    async fn the_user_path_keeps_its_variables_and_type() {
        let fx = fixture();
        let work = scratch_dir();
        let package = built(work.path(), "package", probe(NEW_VERSION));
        let key = TestKey(format!(
            "Software\\mhc-installer-test-{}",
            std::process::id()
        ));
        let created = key.reg(
            "add",
            &[
                "/v",
                "Path",
                "/t",
                "REG_EXPAND_SZ",
                "/d",
                "%USERPROFILE%\\bin",
                "/f",
            ],
        );
        expect_ok(&created, "reg add");
        // The second run finds the entry and adds nothing.
        for attempt in ["first install", "second install"] {
            let mut command = installer(&fx, &package);
            command
                .env_remove("MHC_NO_PATH_UPDATE")
                .env("MHC_PATH_REGISTRY_KEY", &key.0);
            expect_ok(&run(command).await, attempt);
            let query = key.reg("query", &["/v", "Path"]);
            expect_ok(&query, "reg query");
            let text = String::from_utf8_lossy(&query.stdout);
            let line = text
                .lines()
                .find(|line| line.contains("REG_EXPAND_SZ"))
                .unwrap_or_else(|| panic!("{attempt}: the type changed: {text}"));
            let value = line
                .split_once("REG_EXPAND_SZ")
                .map(|(_, value)| value.trim())
                .expect("Path value");
            assert_eq!(
                value,
                format!("%USERPROFILE%\\bin;{}", fx.root.display()),
                "{attempt}"
            );
        }
    }
}
