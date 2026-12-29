#![allow(dead_code)]

use crate::native_update_support;

use std::path::{Path, PathBuf};
use std::process::Output;

use native_update_support::*;
use sha2::{Digest, Sha256};

fn asset_name() -> String {
    let target = maho_cli::native_update::release::target().expect("supported update target");
    maho_cli::native_update::release::asset_name_for_target(target).expect("release asset name")
}

fn checksum_line(digest: &str) -> String {
    format!("{digest}  {}\n", asset_name())
}

fn output_text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn assert_status(output: &Output, success: bool) {
    let code = output.status.code().expect("child exited");
    assert_eq!(code == 0, success, "exit {code}\n{}", output_text(output));
}

fn assert_stdout_contains(output: &Output, needle: &str) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(needle),
        "stdout missing {needle:?}\n{}",
        output_text(output)
    );
}

fn install_real(fx: &Fixture) -> PathBuf {
    let package = build_package(&fx.dir.path().join("pkg-real"), Payload::RealMhc);
    install_versioned(fx, &real_version(), &package, None);
    package
}

fn archive_of(fx: &Fixture, package: &Path) -> (PathBuf, String) {
    let out = fx.dir.path().join("archives");
    std::fs::create_dir_all(&out).expect("archive directory");
    archive(package, &out)
}

fn probe_package(fx: &Fixture, fail_when_installed: bool) -> PathBuf {
    let label = if fail_when_installed {
        "pkg-fail"
    } else {
        "pkg-probe"
    };
    build_package(
        &fx.dir.path().join(label),
        Payload::Probe {
            version: NEW_VERSION.to_owned(),
            fail_when_installed,
        },
    )
}

fn update_to(fx: &Fixture, url: &str) -> tokio::process::Command {
    let mut command = mhc(fx, &launcher(fx));
    command.arg("update").env("MHC_UPDATE_RELEASE_URL", url);
    command
}

async fn printed_version(fx: &Fixture) -> String {
    let mut command = mhc(fx, &launcher(fx));
    command.arg("--version");
    let output = run(command).await;
    assert_status(&output, true);
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .trim_start_matches(['v', 'V'])
        .to_owned()
}

fn launcher_bytes(fx: &Fixture) -> Vec<u8> {
    std::fs::read(launcher(fx)).expect("read launcher")
}

fn staging_entries(fx: &Fixture) -> Vec<String> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(&fx.root).expect("read install root") {
        let name = entry.expect("install root entry").file_name();
        let name = name.to_string_lossy();
        if name.starts_with(".staging-") {
            names.push(name.into_owned());
        }
    }
    names
}

#[tokio::test]
async fn success_update_a_to_b() {
    let fx = fixture();
    install_real(&fx);
    let package = probe_package(&fx, false);
    let (archive_path, digest) = archive_of(&fx, &package);
    let server = serve_release(NEW_VERSION, &archive_path, checksum_line(&digest)).await;
    let before = launcher_bytes(&fx);
    let output = run(update_to(&fx, &server.url)).await;
    assert_status(&output, true);
    assert_stdout_contains(&output, &format!("Installed mhc {NEW_VERSION}"));
    assert_eq!(pointer(&fx), (NEW_VERSION.to_owned(), Some(real_version())));
    assert_eq!(launcher_bytes(&fx), before);
    assert_eq!(printed_version(&fx).await, NEW_VERSION);
    assert!(state_untouched(&fx), "user state changed");
}

fn exe(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

/// The version `mhc` reports, installed with a small probe as its payload, and `mhc` itself in a version
/// directory of its own to run updates with. Returns the package and that `mhc`.
fn install_probe(fx: &Fixture) -> (PathBuf, PathBuf) {
    let package = build_package(
        &fx.dir.path().join("pkg-current"),
        Payload::Probe {
            version: real_version(),
            fail_when_installed: false,
        },
    );
    install_versioned(fx, &real_version(), &package, None);
    let directory = fx.root.join("versions").join("driver");
    std::fs::create_dir_all(&directory).expect("driver directory");
    let driver = directory.join(exe("mhc"));
    stage_executable(Path::new(env!("CARGO_BIN_EXE_mhc")), &driver).expect("driver mhc");
    (package, driver)
}

fn installed_file(fx: &Fixture, name: &str) -> PathBuf {
    fx.root.join("versions").join(real_version()).join(name)
}

/// Writes `bytes` as a new file: package files share their inode with what other tests stage, and Windows does
/// not delete a name of a program that another test runs.
fn replace(fx: &Fixture, path: &Path, bytes: &[u8]) {
    let aside = fx.dir.path().join("aside");
    std::fs::create_dir_all(&aside).expect("aside directory");
    let count = std::fs::read_dir(&aside).expect("list aside").count();
    std::fs::rename(path, aside.join(count.to_string())).expect("move the file aside");
    std::fs::write(path, bytes).expect("write the replacement");
}

/// Gives `package` another launcher, manifest included.
fn set_launcher(fx: &Fixture, package: &Path, bytes: &[u8]) {
    let name = exe("mhc-launcher");
    let path = package.join(&name);
    replace(fx, &path, bytes);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("make the launcher executable");
    }
    let manifest_path = package.join("manifest.json");
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&manifest_path).expect("read manifest"))
            .expect("parse manifest");
    let entry = manifest["executables"]
        .as_array_mut()
        .expect("executables")
        .iter_mut()
        .find(|entry| entry["path"] == name.as_str())
        .expect("launcher entry");
    entry["sha256"] = format!("{:x}", Sha256::digest(bytes)).into();
    entry["size"] = bytes.len().into();
    std::fs::write(
        &manifest_path,
        serde_json::to_vec(&manifest).expect("serialize manifest"),
    )
    .expect("write manifest");
}

async fn update_with(
    fx: &Fixture,
    program: &Path,
    version: &str,
    package: &Path,
    args: &[&str],
) -> Output {
    let (archive_path, digest) = archive_of(fx, package);
    let server = serve_release(version, &archive_path, checksum_line(&digest)).await;
    let mut command = mhc(fx, program);
    command
        .arg("update")
        .args(args)
        .env("MHC_UPDATE_RELEASE_URL", &server.url);
    run(command).await
}

/// Entries that only an unfinished update leaves in the install root.
fn leftovers(fx: &Fixture) -> Vec<String> {
    std::fs::read_dir(&fx.root)
        .expect("read install root")
        .map(|entry| entry.expect("install root entry").file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| {
            [".staging-", ".damaged-", ".mhc."]
                .iter()
                .any(|prefix| name.starts_with(prefix))
        })
        .collect()
}

fn assert_same_file(left: &Path, right: &Path) {
    let read = |path: &Path| {
        std::fs::read(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
    };
    assert!(
        read(left) == read(right),
        "{} differs from {}",
        left.display(),
        right.display()
    );
}

const OUTDATED_LAUNCHER: &[u8] = b"outdated launcher";
const BROKEN_LAUNCHER: &[u8] = b"#!/bin/sh\nexit 3\n";

#[tokio::test]
async fn an_update_replaces_a_different_launcher() {
    let fx = fixture();
    let (_, driver) = install_probe(&fx);
    replace(&fx, &launcher(&fx), OUTDATED_LAUNCHER);
    let package = probe_package(&fx, false);
    let output = update_with(&fx, &driver, NEW_VERSION, &package, &[]).await;
    assert_status(&output, true);
    assert_same_file(&launcher(&fx), &package.join(exe("mhc-launcher")));
    assert_eq!(pointer(&fx), (NEW_VERSION.to_owned(), Some(real_version())));
    assert_eq!(printed_version(&fx).await, NEW_VERSION);
    assert!(leftovers(&fx).is_empty(), "{:?}", leftovers(&fx));
    assert!(
        fx.root
            .join("versions")
            .join(format!("{NEW_VERSION}.lock"))
            .is_file(),
        "sessions of users who cannot create the lock share it"
    );
}

#[tokio::test]
async fn an_update_with_a_broken_launcher_keeps_the_old_install() {
    let fx = fixture();
    let (_, driver) = install_probe(&fx);
    let before = launcher_bytes(&fx);
    let package = probe_package(&fx, false);
    set_launcher(&fx, &package, BROKEN_LAUNCHER);
    let output = update_with(&fx, &driver, NEW_VERSION, &package, &[]).await;
    assert_status(&output, false);
    let reported = output_text(&output);
    assert!(
        reported.contains("the new launcher does not work"),
        "{reported}"
    );
    assert!(reported.contains("previous version restored"), "{reported}");
    assert!(launcher_bytes(&fx) == before, "the launcher changed");
    assert_eq!(pointer(&fx), (real_version(), None));
    assert_eq!(printed_version(&fx).await, real_version());
    assert!(leftovers(&fx).is_empty(), "{:?}", leftovers(&fx));
}

/// The new launcher works until it has the name of the root launcher, so only the check after the swap fails.
#[tokio::test]
async fn a_launcher_that_fails_once_installed_is_swapped_back() {
    let fx = fixture();
    let (_, driver) = install_probe(&fx);
    let before = launcher_bytes(&fx);
    let package = probe_package(&fx, false);
    let probe = std::fs::read(env!("CARGO_BIN_EXE_mhc-update-probe")).expect("read the probe");
    set_launcher(&fx, &package, &probe);
    // The probe reads the manifest beside itself.
    std::fs::write(
        fx.root.join("manifest.json"),
        serde_json::json!({"probeVersion": NEW_VERSION, "probeFailNamed": "mhc"}).to_string(),
    )
    .expect("write the probe manifest");
    let output = update_with(&fx, &driver, NEW_VERSION, &package, &[]).await;
    assert_status(&output, false);
    let reported = output_text(&output);
    assert!(
        !reported.contains("the new launcher does not work"),
        "it failed before the swap: {reported}"
    );
    assert!(
        reported.contains("candidate version check failed"),
        "{reported}"
    );
    assert!(reported.contains("previous version restored"), "{reported}");
    assert!(launcher_bytes(&fx) == before, "the launcher changed");
    assert_eq!(pointer(&fx), (real_version(), None));
    assert_eq!(printed_version(&fx).await, real_version());
    assert!(leftovers(&fx).is_empty(), "{:?}", leftovers(&fx));
}

/// The updater of an older mhc switched to this version without its launcher.
#[tokio::test]
async fn an_up_to_date_install_still_gets_its_launcher() {
    let fx = fixture();
    let (package, driver) = install_probe(&fx);
    replace(&fx, &launcher(&fx), OUTDATED_LAUNCHER);
    let output = update_with(&fx, &driver, &real_version(), &package, &[]).await;
    assert_status(&output, true);
    assert_stdout_contains(&output, "is up to date");
    assert_same_file(&launcher(&fx), &package.join(exe("mhc-launcher")));
    assert_eq!(printed_version(&fx).await, real_version());
    assert!(leftovers(&fx).is_empty(), "{:?}", leftovers(&fx));
}

#[tokio::test]
async fn force_repairs_a_damaged_package_and_keeps_other_files() {
    let fx = fixture();
    let (package, driver) = install_probe(&fx);
    let helper = installed_file(&fx, &exe("lsp-daemon"));
    replace(&fx, &helper, b"cut off");
    std::fs::write(installed_file(&fx, "cache"), "cache").expect("write a cache");
    let output = update_with(&fx, &driver, &real_version(), &package, &["--force"]).await;
    assert_status(&output, true);
    assert_stdout_contains(&output, "Repaired mhc");
    assert_same_file(&helper, &package.join(exe("lsp-daemon")));
    assert!(installed_file(&fx, "cache").is_file());
    assert_eq!(pointer(&fx), (real_version(), None));
    assert_eq!(printed_version(&fx).await, real_version());
    assert!(leftovers(&fx).is_empty(), "{:?}", leftovers(&fx));

    let output = update_with(&fx, &driver, &real_version(), &package, &["--force"]).await;
    assert_status(&output, true);
    assert_stdout_contains(&output, "verified; nothing to repair");
}

/// The usual case: `mhc update --force` through the launcher, so the damaged package is the running one. Every
/// file that differs is replaced, the running program included.
#[tokio::test]
async fn force_repairs_the_package_it_runs_from() {
    let fx = fixture();
    install_real(&fx);
    replace(&fx, &installed_file(&fx, &exe("lsp-daemon")), b"cut off");
    let package = build_package(
        &fx.dir.path().join("pkg-repair"),
        Payload::Probe {
            version: real_version(),
            fail_when_installed: false,
        },
    );
    let output = update_with(&fx, &launcher(&fx), &real_version(), &package, &["--force"]).await;
    assert_status(&output, true);
    assert_stdout_contains(&output, "Repaired mhc");
    for name in [exe("mhc"), exe("lsp-daemon"), "manifest.json".to_owned()] {
        assert_same_file(&installed_file(&fx, &name), &package.join(&name));
    }
    assert_eq!(printed_version(&fx).await, real_version());
}

#[tokio::test]
async fn force_leaves_a_damaged_version_in_use_alone() {
    let fx = fixture();
    let (package, driver) = install_probe(&fx);
    let helper = installed_file(&fx, &exe("lsp-daemon"));
    replace(&fx, &helper, b"cut off");
    let session =
        maho_cli::native_update::install::SessionLease::acquire(&fx.root, &real_version())
            .expect("session lease");
    assert!(session.is_some());
    let output = update_with(&fx, &driver, &real_version(), &package, &["--force"]).await;
    assert_status(&output, false);
    let reported = output_text(&output);
    assert!(reported.contains("damaged but in use"), "{reported}");
    assert_eq!(std::fs::read(&helper).expect("helper"), b"cut off");
    assert_eq!(pointer(&fx), (real_version(), None));
}

#[tokio::test]
async fn force_never_installs_an_older_release() {
    let fx = fixture();
    let (package, driver) = install_probe(&fx);
    let before = versions(&fx);
    let output = update_with(&fx, &driver, "0.0.0-alpha", &package, &["--force"]).await;
    assert_status(&output, false);
    let reported = output_text(&output);
    assert!(
        reported.contains("is older than the installed"),
        "{reported}"
    );
    assert_eq!(versions(&fx), before);
    assert_eq!(pointer(&fx), (real_version(), None));
}

/// The launcher does not read `previous`, so mhc still starts with this pointer.
#[tokio::test]
async fn force_replaces_a_damaged_pointer_and_keeps_a_copy() {
    let fx = fixture();
    let (package, _) = install_probe(&fx);
    // The version that runs the repair becomes the current one, so it has to be the installed one.
    let program = installed_file(&fx, &exe("mhc"));
    std::fs::rename(&program, fx.dir.path().join("probe")).expect("move the probe aside");
    stage_executable(Path::new(env!("CARGO_BIN_EXE_mhc")), &program).expect("real mhc");
    let damaged = format!(
        r#"{{"schemaVersion":1,"current":"{}","previous":"../outside"}}"#,
        real_version()
    );
    std::fs::write(fx.root.join("current.json"), &damaged).expect("damage the pointer");
    let output = update_with(&fx, &launcher(&fx), &real_version(), &package, &["--force"]).await;
    assert_status(&output, true);
    assert_eq!(pointer(&fx), (real_version(), None));
    assert_eq!(
        std::fs::read_to_string(fx.root.join(".current.json.bad")).expect("kept copy"),
        damaged
    );
    assert_eq!(printed_version(&fx).await, real_version());
}

/// An install made by an administrator, before anyone could create the lock of its version.
#[cfg(unix)]
#[tokio::test]
async fn a_read_only_install_without_a_version_lock_starts() {
    use std::os::unix::fs::PermissionsExt;
    let fx = fixture();
    install_real(&fx);
    let directories = [fx.root.join("versions"), fx.root.clone()];
    let set_mode = |mode: u32| {
        for directory in &directories {
            std::fs::set_permissions(directory, std::fs::Permissions::from_mode(mode))
                .expect("change the install root");
        }
    };
    set_mode(0o555);
    let writable = std::fs::File::create(fx.root.join("versions").join("probe")).is_ok();
    let mut command = mhc(&fx, &launcher(&fx));
    command.arg("list");
    let output = run(command).await;
    set_mode(0o755);
    if writable {
        // Running as root: permissions do not restrict access.
        return;
    }
    assert_status(&output, true);
    let lock = fx
        .root
        .join("versions")
        .join(format!("{}.lock", real_version()));
    assert!(!lock.exists());
}

#[tokio::test]
async fn latest_is_noop() {
    let fx = fixture();
    let package = install_real(&fx);
    let (archive_path, digest) = archive_of(&fx, &package);
    let version = real_version();
    let before_versions = versions(&fx);
    let before_pointer = pointer(&fx);
    let server = serve_release(&version, &archive_path, checksum_line(&digest)).await;
    let output = run(update_to(&fx, &server.url)).await;
    assert_status(&output, true);
    assert_stdout_contains(&output, "is up to date");
    assert_eq!(
        versions(&fx),
        before_versions,
        "update created a version directory"
    );
    assert_eq!(pointer(&fx), before_pointer);
}

#[tokio::test]
async fn bad_checksum_refused() {
    let fx = fixture();
    install_real(&fx);
    let package = probe_package(&fx, false);
    let (archive_path, _) = archive_of(&fx, &package);
    let before_pointer = pointer(&fx);
    let before_versions = versions(&fx);
    let server = serve_release(
        NEW_VERSION,
        &archive_path,
        checksum_line(&"deadbeef".repeat(8)),
    )
    .await;
    let output = run(update_to(&fx, &server.url)).await;
    assert_status(&output, false);
    assert_eq!(pointer(&fx), before_pointer);
    assert_eq!(versions(&fx), before_versions);
}

#[tokio::test]
async fn invalid_archive_refused() {
    let fx = fixture();
    install_real(&fx);
    let garbage = fx.dir.path().join("garbage.bin");
    let bytes = b"this is not an mhc archive";
    std::fs::write(&garbage, bytes).expect("write garbage archive");
    let digest = format!("{:x}", Sha256::digest(bytes));
    let before_pointer = pointer(&fx);
    let before_versions = versions(&fx);
    let server = serve_release(NEW_VERSION, &garbage, checksum_line(&digest)).await;
    let output = run(update_to(&fx, &server.url)).await;
    assert_status(&output, false);
    assert_eq!(pointer(&fx), before_pointer);
    assert_eq!(versions(&fx), before_versions);
    let staging = staging_entries(&fx);
    assert!(staging.is_empty(), "staging left behind: {staging:?}");
}

#[tokio::test]
async fn rollback_after_installed_validation_failure() {
    let fx = fixture();
    install_real(&fx);
    let previous = pointer(&fx).1;
    let package = probe_package(&fx, true);
    let (archive_path, digest) = archive_of(&fx, &package);
    let server = serve_release(NEW_VERSION, &archive_path, checksum_line(&digest)).await;
    let output = run(update_to(&fx, &server.url)).await;
    assert_status(&output, false);
    let reported = output_text(&output);
    assert!(reported.contains("previous version restored"), "{reported}");
    assert_eq!(pointer(&fx), (real_version(), previous));
    assert_eq!(printed_version(&fx).await, real_version());
}

fn flip_one_byte(path: &Path) {
    let mut bytes = std::fs::read(path).expect("read archive");
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0xff;
    std::fs::write(path, bytes).expect("write tampered archive");
}

#[tokio::test]
async fn tampered_archive_fails_signature_and_installs_nothing() {
    let fx = fixture();
    install_real(&fx);
    let package = probe_package(&fx, false);
    let (archive_path, _) = archive_of(&fx, &package);
    // The checksum matches the tampered bytes, so only the signature can catch the change.
    let signed = std::fs::read(&archive_path).expect("read archive");
    flip_one_byte(&archive_path);
    let digest = format!(
        "{:x}",
        Sha256::digest(std::fs::read(&archive_path).expect("read tampered"))
    );
    let before_pointer = pointer(&fx);
    let before_versions = versions(&fx);
    let server = serve_release_signed(
        NEW_VERSION,
        &archive_path,
        checksum_line(&digest),
        Signing::ValidFor(signed),
    )
    .await;
    let output = run(update_to(&fx, &server.url)).await;
    assert_status(&output, false);
    assert!(
        output_text(&output).contains("signature verification failed"),
        "{}",
        output_text(&output)
    );
    assert_eq!(pointer(&fx), before_pointer);
    assert_eq!(versions(&fx), before_versions);
    assert!(staging_entries(&fx).is_empty());
}

#[tokio::test]
async fn signature_from_a_different_key_is_refused() {
    let fx = fixture();
    install_real(&fx);
    let package = probe_package(&fx, false);
    let (archive_path, digest) = archive_of(&fx, &package);
    let before_pointer = pointer(&fx);
    let server = serve_release_signed(
        NEW_VERSION,
        &archive_path,
        checksum_line(&digest),
        Signing::OtherKey,
    )
    .await;
    let output = run(update_to(&fx, &server.url)).await;
    assert_status(&output, false);
    assert!(
        output_text(&output).contains("signature verification failed"),
        "{}",
        output_text(&output)
    );
    assert_eq!(pointer(&fx), before_pointer);
}

#[tokio::test]
async fn missing_signature_is_refused_for_signed_era_versions() {
    let fx = fixture();
    install_real(&fx);
    let package = probe_package(&fx, false);
    let (archive_path, digest) = archive_of(&fx, &package);
    let before_pointer = pointer(&fx);
    let server = serve_release_signed(
        NEW_VERSION,
        &archive_path,
        checksum_line(&digest),
        Signing::Missing,
    )
    .await;
    for allow in [false, true] {
        let mut command = update_to(&fx, &server.url);
        if allow {
            command.arg("--allow-unsigned");
        }
        let output = run(command).await;
        assert_status(&output, false);
        assert!(
            output_text(&output).contains("no signature"),
            "{}",
            output_text(&output)
        );
        assert_eq!(pointer(&fx), before_pointer);
    }
}

#[tokio::test]
async fn verbose_version_reports_channel_and_embedded_key() {
    let fx = fixture();
    install_real(&fx);
    let mut command = mhc(&fx, &launcher(&fx));
    command.args(["--version", "--verbose"]);
    let output = run(command).await;
    assert_status(&output, true);
    let text = output_text(&output);
    assert!(text.contains("channel: "), "{text}");
    assert!(text.contains("release-key: "), "{text}");
}
