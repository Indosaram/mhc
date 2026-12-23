use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use super::pointer::{self, Pointer};
use super::{
    archive, download, layout::Layout, lease, manifest, release::Release, retention, signature,
};

pub use super::lease::SessionLease;

pub struct Installed {
    pub version: String,
    pub warnings: Vec<String>,
    /// False when the version was already installed, intact and current.
    pub changed: bool,
}

/// The shared lock on this payload's own `R/versions/<v>.lock`, held until the process ends.
static OWN_LEASE: OnceLock<SessionLease> = OnceLock::new();

/// Takes this process's session lease. There is none when this binary is not part of a versioned install
/// (flat legacy install, dev build) or when the install root is read-only and has no lock file. Never
/// refuses because other sessions or an updater are running.
pub fn hold_session_lease() -> Result<(), String> {
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let executable = std::fs::canonicalize(executable).map_err(|error| error.to_string())?;
    let Ok(layout) = super::layout::discover(&executable) else {
        return Ok(());
    };
    let lease = SessionLease::acquire(&layout.root, &layout.version)
        .map_err(|error| format!("cannot lock mhc {}: {error}", layout.version))?;
    if let Some(lease) = lease
        && OWN_LEASE.set(lease).is_err()
    {
        return Err("this process already holds a session lease".into());
    }
    Ok(())
}

/// Runs `attempt` up to ten times while Windows reports that another program has the file open. Each
/// attempt is a rename of `maho_support`, which waits about a second itself, because a scanner can hold a
/// new package longer than that.
pub(super) fn patiently<T>(
    path: &Path,
    mut attempt: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    for _ in 1..10 {
        match attempt() {
            Err(error) if maho_support::is_sharing_violation(&error) => {}
            done => return done,
        }
    }
    attempt().map_err(|error| {
        if maho_support::is_sharing_violation(&error) {
            io::Error::new(
                error.kind(),
                format!(
                    "{error}; another program (often antivirus) is using {}; close mhc sessions and try again",
                    path.display()
                ),
            )
        } else {
            error
        }
    })
}

/// A rename within the install root. Tests replace it to make a step fail.
type Rename<'a> = &'a dyn Fn(&Path, &Path) -> io::Result<()>;

fn move_path(from: &Path, to: &Path) -> io::Result<()> {
    patiently(from, || maho_support::rename_over(from, to))
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| error.to_string())?
}

/// What `<executable> --version` prints, without white space around it and a leading `v`.
async fn printed_version(executable: &Path) -> Result<String, String> {
    let mut command = tokio::process::Command::new(executable);
    command
        .arg("--version")
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    if let Some(parent) = executable.parent() {
        command.current_dir(parent);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("cannot run {}: {error}", executable.display()))?;
    let stdout = child.stdout.take().ok_or("candidate stdout unavailable")?;
    use tokio::io::AsyncReadExt;
    let mut bounded_stdout = stdout.take(4097);
    let mut bytes = Vec::new();
    let outcome = tokio::time::timeout(Duration::from_secs(30), async {
        bounded_stdout
            .read_to_end(&mut bytes)
            .await
            .map_err(|error| error.to_string())?;
        if bytes.len() > 4096 {
            return Err("candidate version output exceeds limit".to_owned());
        }
        let status = child.wait().await.map_err(|error| error.to_string())?;
        if !status.success() {
            return Err("candidate version check failed".to_owned());
        }
        Ok(())
    })
    .await;
    let result = match outcome {
        Ok(result) => result,
        Err(_) => Err("candidate version check timed out".to_owned()),
    };
    if let Err(error) = result {
        if child
            .try_wait()
            .map_err(|cleanup| cleanup.to_string())?
            .is_none()
        {
            child
                .kill()
                .await
                .map_err(|cleanup| format!("{error}; cannot reap candidate: {cleanup}"))?;
        }
        return Err(error);
    }
    let version = String::from_utf8(bytes).map_err(|error| error.to_string())?;
    Ok(without_v(&version).to_owned())
}

fn without_v(version: &str) -> &str {
    let version = version.trim();
    version.strip_prefix(['v', 'V']).unwrap_or(version)
}

async fn check_version(executable: &Path, expected: &str) -> Result<(), String> {
    let version = printed_version(executable).await?;
    if version != without_v(expected) {
        return Err(format!(
            "candidate version mismatch: expected {expected}, got {version}"
        ));
    }
    Ok(())
}

fn exe(root: &Path, name: &str) -> PathBuf {
    root.join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
}

/// Downloads, verifies and extracts the release into `workspace`, then validates the staged package.
pub async fn stage(
    release: &Release,
    workspace: &Path,
    allow_unsigned: bool,
) -> Result<PathBuf, String> {
    stage_with_key(
        release,
        workspace,
        allow_unsigned,
        signature::RELEASE_PUBKEY,
    )
    .await
}

async fn stage_with_key(
    release: &Release,
    workspace: &Path,
    allow_unsigned: bool,
    pubkey: Option<&str>,
) -> Result<PathBuf, String> {
    if pubkey.is_none() {
        return Err(signature::SignatureError::NoTrustRoot.to_string());
    }
    let archive_path = workspace.join(&release.asset_name);
    let signature_text = download::verified_archive(release, &archive_path).await?;
    signature::verify_archive(
        pubkey,
        &archive_path,
        signature_text.as_deref(),
        &release.version,
        allow_unsigned,
    )
    .map_err(|error| error.to_string())?;
    let extraction = workspace.join("extracted");
    let zipped = release.asset_name.ends_with(".zip");
    let candidate = blocking(move || {
        let candidate = archive::extract(&archive_path, &extraction, zipped)?;
        manifest::validate(&candidate)?;
        Ok(candidate)
    })
    .await?;
    check_version(&exe(&candidate, "mhc"), &release.version).await?;
    Ok(candidate)
}

/// Places the validated package at `R/versions/<version>` and returns whether that changed anything. An
/// identical installed package is reused and a damaged one repaired; an intact one with different content is
/// never replaced.
fn place_package(
    root: &Path,
    version: &str,
    candidate: &Path,
    rename: Rename<'_>,
) -> Result<bool, String> {
    let versions = root.join("versions");
    std::fs::create_dir_all(&versions)
        .map_err(|error| format!("cannot create {}: {error}", versions.display()))?;
    lease::create_version_lock(root, version)
        .map_err(|error| format!("cannot create the lock of mhc {version}: {error}"))?;
    let target = versions.join(version);
    if !target.exists() {
        rename(candidate, &target).map_err(|error| {
            format!("cannot install package into {}: {error}", target.display())
        })?;
        archive::sync_directory(&versions)?;
        return Ok(true);
    }
    if manifest::validate_listed(&target).is_err() {
        repair_package(root, version, candidate, &target, rename)?;
        return Ok(true);
    }
    let read_manifest = |package: &Path| {
        std::fs::read(package.join("manifest.json")).map_err(|error| error.to_string())
    };
    if read_manifest(&target)? != read_manifest(candidate)? {
        return Err(format!(
            "version {version} is already installed with different content"
        ));
    }
    Ok(false)
}

/// Replaces the files of the damaged package `target` that differ from `candidate`. Single files, because
/// Windows cannot rename the directory of a running program, and `mhc update --force` runs from the package
/// it repairs. Other files in the directory stay. A failure puts every old file back.
fn repair_package(
    root: &Path,
    version: &str,
    candidate: &Path,
    target: &Path,
    rename: Rename<'_>,
) -> Result<(), String> {
    let _lock = lock_for_repair(root, version)?;
    let mut damaged: Vec<PathBuf> = manifest::files(candidate)?
        .into_iter()
        // An installed file that cannot be read is damaged as well.
        .filter(|path| {
            !matches!(
                manifest::same_file(&candidate.join(path), &target.join(path)),
                Ok(true)
            )
        })
        .collect();
    // The manifest goes last, so that a killed repair still shows as damage.
    damaged.sort_by_key(|path| path == Path::new("manifest.json"));
    let aside = tempfile::Builder::new()
        .prefix(&format!(".damaged-{version}-"))
        .tempdir_in(root)
        .map_err(|error| format!("cannot create a directory for damaged files: {error}"))?;
    let mut replaced = Vec::new();
    let Err(error) = replace_files(
        candidate,
        target,
        aside.path(),
        &damaged,
        &mut replaced,
        rename,
    ) else {
        return archive::seal_directories(target);
    };
    let error = format!("cannot repair {}: {error}", target.display());
    match restore_files(target, aside.path(), &replaced, rename) {
        Ok(()) => Err(error),
        Err(restore) => Err(format!(
            "{error}; cannot restore it: {restore}; its old files are in {}",
            aside.keep().display()
        )),
    }
}

/// Moves each of `paths` from `target` to `aside` and its new version from `candidate` to `target`. A path is
/// added to `replaced` once `target` no longer has the old file.
fn replace_files(
    candidate: &Path,
    target: &Path,
    aside: &Path,
    paths: &[PathBuf],
    replaced: &mut Vec<PathBuf>,
    rename: Rename<'_>,
) -> io::Result<()> {
    let create_parent = |path: &Path| path.parent().map_or(Ok(()), std::fs::create_dir_all);
    for path in paths {
        let installed = target.join(path);
        if exists(&installed)? {
            let old = aside.join(path);
            create_parent(&old)?;
            rename(&installed, &old)?;
        }
        replaced.push(path.clone());
        create_parent(&installed)?;
        rename(&candidate.join(path), &installed)?;
    }
    Ok(())
}

/// Undoes [`replace_files`], last file first. Every file is tried; the first error is returned.
fn restore_files(
    target: &Path,
    aside: &Path,
    replaced: &[PathBuf],
    rename: Rename<'_>,
) -> io::Result<()> {
    let mut result = Ok(());
    for path in replaced.iter().rev() {
        let old = aside.join(path);
        let restored = exists(&old).and_then(|had_old| {
            if had_old {
                rename(&old, &target.join(path))
            } else {
                remove_if_present(&target.join(path))
            }
        });
        result = result.and(restored);
    }
    result
}

/// Whether something is at `path`, a broken link included.
fn exists(path: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Locks `version` against all sessions. This process gives up its own lease for it: the version being
/// repaired is about to become or stay current, which protects it from cleanup.
fn lock_for_repair(root: &Path, version: &str) -> Result<std::fs::File, String> {
    let failed = |error: io::Error| format!("cannot lock mhc {version}: {error}");
    if let Some(own) = OWN_LEASE.get()
        && own.is_for(root, version)
    {
        own.release().map_err(failed)?;
    }
    lease::try_exclusive_version(root, version)
        .map_err(failed)?
        .ok_or_else(|| {
            format!(
                "mhc {version} is damaged but in use; close all mhc sessions and run this again"
            )
        })
}

/// A path in the install root for a launcher that waits for its turn or steps aside.
fn launcher_path(root: &Path, prefix: &str) -> PathBuf {
    let mut path = maho_support::unique_temp_path(&root.join(prefix)).into_os_string();
    path.push(std::env::consts::EXE_SUFFIX);
    path.into()
}

/// Copies the launcher of `package` into the root and syncs it, so that only renames remain. `None` when
/// the root launcher is the same already.
fn stage_launcher(root: &Path, package: &Path) -> Result<Option<PathBuf>, String> {
    let packaged = exe(package, "mhc-launcher");
    if manifest::same_file(&packaged, &exe(root, "mhc"))? {
        return Ok(None);
    }
    let staged = launcher_path(root, ".mhc.new-");
    let copied = std::fs::copy(&packaged, &staged).and_then(|_| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))?;
        }
        std::fs::OpenOptions::new()
            .write(true)
            .open(&staged)?
            .sync_all()
    });
    match copied {
        Ok(()) => Ok(Some(staged)),
        Err(error) => {
            // A partial copy is of no use; cleanup finds it if it cannot be removed now.
            let _ = std::fs::remove_file(&staged);
            Err(format!(
                "cannot copy the launcher into {}: {error}",
                root.display()
            ))
        }
    }
}

/// The root launcher after [`swap_launcher`], with the previous one still at hand.
struct LauncherSwap {
    launcher: PathBuf,
    /// `None` when the root had no launcher.
    previous: Option<PathBuf>,
}

impl LauncherSwap {
    fn undo(&self) -> io::Result<()> {
        match &self.previous {
            Some(previous) => move_path(previous, &self.launcher),
            None => remove_if_present(&self.launcher),
        }
    }
}

/// Puts the launcher `staged` at `R/mhc`. A failure leaves the previous launcher in place.
///
/// Unix replaces it with one rename. Windows (`aside`) cannot replace a running program but can rename it,
/// so the old one steps aside first. A process killed between these two renames leaves no `mhc.exe`; running
/// `install.ps1` again puts it back.
fn swap_launcher(
    root: &Path,
    staged: &Path,
    aside: bool,
    rename: Rename<'_>,
) -> io::Result<LauncherSwap> {
    let launcher = exe(root, "mhc");
    if !exists(&launcher)? {
        rename(staged, &launcher)?;
        return Ok(LauncherSwap {
            launcher,
            previous: None,
        });
    }
    let previous = launcher_path(root, ".mhc.old-");
    if aside {
        rename(&launcher, &previous)?;
        if let Err(error) = rename(staged, &launcher) {
            return Err(
                match patiently(&previous, || rename(&previous, &launcher)) {
                    Ok(()) => error,
                    Err(restore) => io::Error::other(format!(
                        "{error}; cannot move the previous launcher back from {}: {restore}; run the release installer again",
                        previous.display()
                    )),
                },
            );
        }
    } else {
        let kept = std::fs::hard_link(&launcher, &previous)
            .or_else(|_| std::fs::copy(&launcher, &previous).map(|_| ()));
        if let Err(error) = kept.and_then(|()| rename(staged, &launcher)) {
            // Only a second name of the launcher; a later update removes it if this cannot.
            let _ = std::fs::remove_file(&previous);
            return Err(error);
        }
    }
    Ok(LauncherSwap {
        launcher,
        previous: Some(previous),
    })
}

/// Makes the launcher of the installed package `package` the root launcher when they differ, and checks
/// that it starts `version`. Returns whether it was replaced; on failure the previous one is back.
/// The caller holds the update lease.
async fn install_launcher(root: &Path, package: &Path, version: &str) -> Result<bool, String> {
    let staged = {
        let (root, package) = (root.to_path_buf(), package.to_path_buf());
        blocking(move || stage_launcher(&root, &package)).await?
    };
    let Some(staged) = staged else {
        check_version(&exe(root, "mhc"), version).await?;
        return Ok(false);
    };
    // The staged launcher reads the same pointer, so it proves itself before anything is replaced.
    let checked = check_version(&staged, version).await;
    let swapped = match checked {
        Ok(()) => {
            let (root, staged) = (root.to_path_buf(), staged.clone());
            blocking(move || {
                // The renames wait only briefly here, because on Windows there is no launcher between them;
                // the whole swap is what is repeated.
                patiently(&exe(&root, "mhc"), || {
                    swap_launcher(&root, &staged, cfg!(windows), &maho_support::rename_over)
                })
                .map_err(|error| format!("cannot replace the launcher: {error}"))
            })
            .await
        }
        Err(error) => Err(format!("the new launcher does not work: {error}")),
    };
    let swap = match swapped {
        Ok(swap) => swap,
        Err(error) => {
            return Err(match remove_if_present(&staged) {
                Ok(()) => error,
                Err(cleanup) => format!("{error}; cannot remove {}: {cleanup}", staged.display()),
            });
        }
    };
    let verified = match archive::sync_directory(root) {
        Ok(()) => check_version(&swap.launcher, version).await,
        Err(error) => Err(error),
    };
    if let Err(error) = verified {
        return Err(match swap.undo() {
            Ok(()) => error,
            Err(restore) => format!(
                "{error}; cannot restore the previous launcher: {restore}; run the release installer again"
            ),
        });
    }
    if let Some(previous) = &swap.previous {
        // Windows refuses while a session runs it; the next update removes it.
        let _ = std::fs::remove_file(previous);
    }
    Ok(true)
}

/// Replaces the root launcher when the current package carries a different one. Returns whether it did;
/// `false` as well when another updater is running or this user cannot write the install root.
pub(super) async fn refresh_launcher(root: &Path) -> Result<bool, String> {
    let differs = |root: PathBuf| {
        blocking(move || {
            let package = root.join("versions").join(pointer::read(&root)?.current);
            let same = manifest::same_file(&exe(&package, "mhc-launcher"), &exe(&root, "mhc"))?;
            Ok((!same).then_some(package))
        })
    };
    if differs(root.to_path_buf()).await?.is_none() {
        return Ok(false);
    }
    let _update = match lease::UpdateLease::acquire(root) {
        Ok(lease) => lease,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock
                    | io::ErrorKind::PermissionDenied
                    | io::ErrorKind::ReadOnlyFilesystem
            ) =>
        {
            return Ok(false);
        }
        Err(error) => return Err(error.to_string()),
    };
    // Another updater may have finished before the lease was free.
    let Some(package) = differs(root.to_path_buf()).await? else {
        return Ok(false);
    };
    {
        let package = package.clone();
        blocking(move || manifest::validate_listed(&package))
            .await
            .map_err(|error| {
                format!("the installed mhc is damaged: {error}; run `mhc update --force`")
            })?;
    }
    let version = printed_version(&exe(&package, "mhc")).await?;
    install_launcher(root, &package, &version).await
}

/// Atomically points new launches at `version`, then runs `activate`; on failure the previous pointer is
/// restored.
async fn switch<T, F, Fut>(
    root: &Path,
    old: &Pointer,
    version: &str,
    activate: F,
) -> Result<T, String>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<T, String>>,
{
    let previous = if old.current == version {
        old.previous.clone()
    } else {
        Some(old.current.clone())
    };
    let activated = match pointer::publish(root, &Pointer::new(version.to_owned(), previous)) {
        Ok(()) => activate().await,
        Err(error) => Err(error),
    };
    activated.map_err(|error| match pointer::publish(root, old) {
        Ok(()) => format!("{error}; previous version restored"),
        Err(restore) => {
            format!("{error}; cannot restore previous version pointer: {restore}")
        }
    })
}

pub async fn install(release: &Release, allow_unsigned: bool) -> Result<Installed, String> {
    let root = Layout::current()?.root;
    let _update = lease::UpdateLease::acquire(&root).map_err(|error| error.to_string())?;
    install_locked(&root, release, allow_unsigned).await
}

/// Startup auto-update into the install root `root`; only signed releases are installed. `None` when
/// another updater holds the root. A pointer already at or past `release` (another session updated
/// first) is reported as installed without downloading.
pub(super) async fn install_unattended(
    root: &Path,
    release: &Release,
) -> Result<Option<Installed>, String> {
    let _update = match lease::UpdateLease::acquire(root) {
        Ok(lease) => lease,
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let current = pointer::read(root)?.current;
    if super::release::compare_versions(&current, &release.version)? != std::cmp::Ordering::Less {
        return Ok(Some(Installed {
            version: current,
            warnings: Vec::new(),
            changed: false,
        }));
    }
    install_locked(root, release, false).await.map(Some)
}

async fn install_locked(
    root: &Path,
    release: &Release,
    allow_unsigned: bool,
) -> Result<Installed, String> {
    let root = root.to_path_buf();
    let version = pointer::version_dir(&release.version)?;
    let mut warnings = Vec::new();
    let (old, damaged_pointer) = match pointer::read_or_set_aside(&root)? {
        Some(pointer) => (pointer, false),
        None => {
            warnings.push(format!(
                "{} was damaged and has been replaced (copy kept as {})",
                pointer::FILE_NAME,
                pointer::DAMAGED_FILE_NAME
            ));
            // The version that runs this update is known to work.
            (Pointer::new(Layout::current()?.version, None), true)
        }
    };
    // The running payload may be older than the current one, so its caller cannot tell. A name that is no
    // release version (a local build) cannot be compared; the user asked for the release.
    if super::release::compare_versions(&version, &old.current) == Ok(std::cmp::Ordering::Less) {
        return Err(format!(
            "mhc {} is already installed; refusing to go back to {version}",
            old.current
        ));
    }
    let staging = tempfile::Builder::new()
        .prefix(".staging-")
        .tempdir_in(&root)
        .map_err(|error| format!("cannot create staging directory: {error}"))?;
    let candidate = stage(release, staging.path(), allow_unsigned).await?;
    let placed = {
        let (root, version) = (root.clone(), version.clone());
        blocking(move || place_package(&root, &version, &candidate, &move_path)).await?
    };
    let launcher_replaced = switch(&root, &old, &version, || async {
        let package = root.join("versions").join(&version);
        let installed = package.clone();
        blocking(move || manifest::validate_listed(&installed)).await?;
        check_version(&exe(&package, "mhc"), &version).await?;
        install_launcher(&root, &package, &version).await
    })
    .await?;
    // The update is complete; what is left of the staging directory goes with the next one.
    if let Err(error) = staging.close() {
        warnings.push(format!("staging cleanup failed: {error}"));
    }
    warnings.extend(retention::run(
        &root,
        &[version.as_str(), old.current.as_str()],
    ));
    Ok(Installed {
        changed: placed || launcher_replaced || damaged_pointer || old.current != version,
        version,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn installed_root(
        versions: &[&str],
        current: &str,
    ) -> Result<tempfile::TempDir, Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        for version in versions {
            std::fs::create_dir_all(root.path().join("versions").join(version))?;
        }
        pointer::publish(root.path(), &Pointer::new(current.into(), None))?;
        Ok(root)
    }

    #[tokio::test]
    async fn failed_post_switch_validation_restores_previous_pointer() -> TestResult {
        let root = installed_root(&["1.0.0", "1.1.0"], "1.0.0")?;
        let old = pointer::read(root.path())?;
        let error = switch(root.path(), &old, "1.1.0", || async {
            assert_eq!(pointer::read(root.path())?.current, "1.1.0");
            Err::<(), _>("launcher printed the wrong version".to_owned())
        })
        .await
        .err()
        .ok_or("switch must fail")?;
        assert!(error.contains("previous version restored"), "{error}");
        assert_eq!(pointer::read(root.path())?, old);
        Ok(())
    }

    #[tokio::test]
    async fn successful_switch_records_previous_version() -> TestResult {
        let root = installed_root(&["1.0.0", "1.1.0"], "1.0.0")?;
        let old = pointer::read(root.path())?;
        switch(root.path(), &old, "1.1.0", || async { Ok(()) }).await?;
        assert_eq!(
            pointer::read(root.path())?,
            Pointer::new("1.1.0".into(), Some("1.0.0".into()))
        );
        Ok(())
    }

    fn release(version: &str) -> Release {
        Release {
            version: version.into(),
            tag: format!("v{version}"),
            asset_url: "https://invalid.example/mhc.tar.gz".into(),
            checksum_url: "https://invalid.example/SHA256SUMS".into(),
            signature_url: None,
            asset_name: "mhc.tar.gz".into(),
        }
    }

    #[tokio::test]
    async fn unattended_install_yields_to_a_running_updater() -> TestResult {
        let root = installed_root(&["2026.1.1"], "2026.1.1")?;
        let _running = lease::UpdateLease::acquire(root.path())?;
        assert!(
            install_unattended(root.path(), &release("2026.2.1"))
                .await?
                .is_none()
        );
        assert_eq!(pointer::read(root.path())?.current, "2026.1.1");
        Ok(())
    }

    #[tokio::test]
    async fn unattended_install_skips_a_release_another_session_installed() -> TestResult {
        let root = installed_root(&["2026.1.1", "2026.2.1"], "2026.2.1")?;
        let installed = install_unattended(root.path(), &release("2026.2.1"))
            .await?
            .ok_or("no updater is running")?;
        assert_eq!(installed.version, "2026.2.1");
        assert!(installed.warnings.is_empty());
        assert_eq!(pointer::read(root.path())?.current, "2026.2.1");
        Ok(())
    }

    #[tokio::test]
    async fn update_completes_while_sessions_hold_shared_locks() -> TestResult {
        let root = installed_root(&["1.0.0", "1.1.0", "0.9.0"], "1.0.0")?;
        let first = SessionLease::acquire(root.path(), "1.0.0")?;
        let second = SessionLease::acquire(root.path(), "1.0.0")?;
        let _update = lease::UpdateLease::acquire(root.path())?;
        let old = pointer::read(root.path())?;
        switch(root.path(), &old, "1.1.0", || async { Ok(()) }).await?;
        assert!(retention::run(root.path(), &["1.1.0", "1.0.0"]).is_empty());
        assert_eq!(pointer::read(root.path())?.current, "1.1.0");
        assert!(root.path().join("versions/1.1.0").is_dir());
        assert!(
            root.path().join("versions/1.0.0").is_dir(),
            "running sessions keep their package"
        );
        assert!(
            !root.path().join("versions/0.9.0").exists(),
            "unheld version is removed"
        );
        drop((first, second));
        Ok(())
    }

    /// An install root with the fixture package staged as an update and its launcher at the root.
    fn root_with_candidate() -> Result<(tempfile::TempDir, PathBuf), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let candidate = root.path().join(".staging-x/package");
        std::fs::create_dir_all(&candidate)?;
        manifest::tests::fixture(&candidate)?;
        Ok((root, candidate))
    }

    /// A second identical package installed as `1.0.0`.
    fn install_fixture(root: &Path) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let target = root.join("versions/1.0.0");
        std::fs::create_dir_all(&target)?;
        manifest::tests::fixture(&target)?;
        Ok(target)
    }

    fn names(directory: &Path) -> io::Result<Vec<String>> {
        let mut names = std::fs::read_dir(directory)?
            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
            .collect::<io::Result<Vec<_>>>()?;
        names.sort();
        Ok(names)
    }

    #[test]
    fn a_new_package_is_published_with_its_lock_and_then_reused() -> TestResult {
        let (root, candidate) = root_with_candidate()?;
        assert!(place_package(root.path(), "1.0.0", &candidate, &move_path)?);
        assert!(root.path().join("versions/1.0.0.lock").is_file());
        let target = root.path().join("versions/1.0.0");
        manifest::validate(&target)?;

        std::fs::write(target.join("skills/cache"), "written by a script")?;
        std::fs::create_dir_all(&candidate)?;
        manifest::tests::fixture(&candidate)?;
        assert!(!place_package(
            root.path(),
            "1.0.0",
            &candidate,
            &move_path
        )?);
        assert!(target.join("skills/cache").is_file());
        Ok(())
    }

    #[test]
    fn an_intact_package_with_different_content_is_refused() -> TestResult {
        let (root, candidate) = root_with_candidate()?;
        let target = install_fixture(root.path())?;
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(candidate.join("manifest.json"))?)?;
        manifest["build"] = "another".into();
        std::fs::write(
            candidate.join("manifest.json"),
            serde_json::to_vec(&manifest)?,
        )?;
        let error = place_package(root.path(), "1.0.0", &candidate, &move_path)
            .err()
            .ok_or("must be refused")?;
        assert!(error.contains("different content"), "{error}");
        manifest::validate(&target)?;
        Ok(())
    }

    #[test]
    fn a_damaged_package_is_repaired_file_by_file() -> TestResult {
        let (root, candidate) = root_with_candidate()?;
        let target = install_fixture(root.path())?;
        std::fs::write(target.join("skills/browser/SKILL.md"), "cut")?;
        std::fs::remove_file(target.join("licenses/LICENSE"))?;
        std::fs::write(target.join("manifest.json"), "{")?;
        std::fs::write(target.join("cache"), "written by a script")?;
        let moved = std::cell::RefCell::new(Vec::new());
        let rename = |from: &Path, to: &Path| {
            if to.starts_with(&target) {
                moved.borrow_mut().push(to.to_path_buf());
            }
            move_path(from, to)
        };
        assert!(place_package(root.path(), "1.0.0", &candidate, &rename)?);
        manifest::validate_listed(&target)?;
        assert_eq!(
            *moved.borrow(),
            [
                target.join("licenses/LICENSE"),
                target.join("skills/browser/SKILL.md"),
                target.join("manifest.json"),
            ],
            "only damaged files move, the manifest last"
        );
        assert!(target.join("cache").is_file());
        assert_eq!(names(root.path())?, [".staging-x", "versions"]);
        Ok(())
    }

    /// Whichever rename fails, the package is as it was before the repair.
    #[test]
    fn a_failed_repair_puts_every_file_back() -> TestResult {
        for failing in 0..5 {
            let (root, candidate) = root_with_candidate()?;
            let target = install_fixture(root.path())?;
            std::fs::write(target.join("skills/browser/SKILL.md"), "cut")?;
            std::fs::remove_file(target.join("licenses/LICENSE"))?;
            std::fs::write(target.join("manifest.json"), "{")?;
            let step = std::cell::Cell::new(0);
            let rename = |from: &Path, to: &Path| {
                step.set(step.get() + 1);
                if step.get() == failing + 1 {
                    return Err(io::Error::other("injected"));
                }
                move_path(from, to)
            };
            let error = place_package(root.path(), "1.0.0", &candidate, &rename)
                .err()
                .ok_or("must fail")?;
            assert!(error.contains("injected"), "{failing}: {error}");
            assert_eq!(
                std::fs::read(target.join("skills/browser/SKILL.md"))?,
                b"cut",
                "{failing}"
            );
            assert_eq!(
                std::fs::read(target.join("manifest.json"))?,
                b"{",
                "{failing}"
            );
            assert!(!target.join("licenses/LICENSE").exists(), "{failing}");
            assert_eq!(names(root.path())?, [".staging-x", "versions"], "{failing}");
        }
        Ok(())
    }

    #[test]
    fn a_damaged_package_in_use_is_left_alone() -> TestResult {
        let (root, candidate) = root_with_candidate()?;
        let target = install_fixture(root.path())?;
        std::fs::write(target.join("licenses/LICENSE"), "cut")?;
        let session = SessionLease::acquire(root.path(), "1.0.0")?;
        assert!(session.is_some());
        let error = place_package(root.path(), "1.0.0", &candidate, &move_path)
            .err()
            .ok_or("must be refused")?;
        assert!(error.contains("damaged but in use"), "{error}");
        assert_eq!(std::fs::read(target.join("licenses/LICENSE"))?, b"cut");
        drop(session);
        assert!(place_package(root.path(), "1.0.0", &candidate, &move_path)?);
        manifest::validate(&target)?;
        Ok(())
    }

    /// Both ways to swap, because the Windows one is plain renames and runs anywhere.
    #[test]
    fn a_swapped_launcher_can_be_put_back() -> TestResult {
        for aside in [false, true] {
            let root = tempfile::tempdir()?;
            let launcher = exe(root.path(), "mhc");
            let staged = root.path().join(".mhc.new-x");
            for had_launcher in [false, true] {
                std::fs::write(&staged, "new")?;
                if had_launcher {
                    std::fs::write(&launcher, "old")?;
                }
                let swap = swap_launcher(root.path(), &staged, aside, &move_path)?;
                assert_eq!(std::fs::read(&launcher)?, b"new");
                assert_eq!(swap.previous.is_some(), had_launcher);
                swap.undo()?;
                if had_launcher {
                    assert_eq!(std::fs::read(&launcher)?, b"old");
                    assert_eq!(names(root.path())?.len(), 1, "nothing is left behind");
                } else {
                    assert!(names(root.path())?.is_empty());
                }
            }
        }
        Ok(())
    }

    #[test]
    fn a_failed_second_rename_restores_the_old_launcher() -> TestResult {
        for (aside, failing) in [(false, 1), (true, 1), (true, 2)] {
            let root = tempfile::tempdir()?;
            let launcher = exe(root.path(), "mhc");
            let staged = root.path().join(".mhc.new-x");
            std::fs::write(&launcher, "old")?;
            std::fs::write(&staged, "new")?;
            let step = std::cell::Cell::new(0);
            let rename = |from: &Path, to: &Path| {
                step.set(step.get() + 1);
                if step.get() == failing {
                    return Err(io::Error::other("injected"));
                }
                move_path(from, to)
            };
            let error = swap_launcher(root.path(), &staged, aside, &rename)
                .err()
                .ok_or("must fail")?;
            assert_eq!(error.to_string(), "injected");
            assert_eq!(std::fs::read(&launcher)?, b"old");
            assert_eq!(names(root.path())?.len(), 2, "launcher and staged copy");
        }
        Ok(())
    }

    /// When even the way back fails, the old launcher still exists and the error says where.
    #[test]
    fn a_launcher_that_cannot_be_moved_back_is_named() -> TestResult {
        let root = tempfile::tempdir()?;
        let launcher = exe(root.path(), "mhc");
        let staged = root.path().join(".mhc.new-x");
        std::fs::write(&launcher, "old")?;
        std::fs::write(&staged, "new")?;
        let rename = |from: &Path, to: &Path| {
            if to == launcher {
                return Err(io::Error::other("injected"));
            }
            move_path(from, to)
        };
        let error = swap_launcher(root.path(), &staged, true, &rename)
            .err()
            .ok_or("must fail")?
            .to_string();
        assert!(error.contains("run the release installer again"), "{error}");
        let old = names(root.path())?
            .into_iter()
            .find(|name| name.starts_with(".mhc.old-"))
            .ok_or("old launcher")?;
        assert_eq!(std::fs::read(root.path().join(&old))?, b"old");
        assert!(error.contains(&old), "{error}");
        Ok(())
    }

    #[test]
    fn an_error_that_waiting_cannot_fix_ends_at_once() {
        let mut attempts = 0;
        let result: io::Result<()> = patiently(Path::new("file"), || {
            attempts += 1;
            Err(io::Error::from(io::ErrorKind::NotFound))
        });
        assert!(result.is_err());
        assert_eq!(attempts, 1);
    }

    #[cfg(windows)]
    #[test]
    fn a_scanned_file_is_moved_once_the_scanner_lets_go() -> TestResult {
        use std::os::windows::fs::OpenOptionsExt;
        let root = tempfile::tempdir()?;
        let (from, to) = (root.path().join("from"), root.path().join("to"));
        std::fs::write(&from, "file")?;
        let mut scanner = Some(
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&from)?,
        );
        let mut attempts = 0;
        patiently(&from, || {
            attempts += 1;
            let moved = std::fs::rename(&from, &to);
            // The first refusal is the signal to let go.
            drop(scanner.take());
            moved
        })?;
        assert_eq!(attempts, 2);
        assert_eq!(std::fs::read(&to)?, b"file");
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn a_file_that_stays_open_ends_with_the_cause() {
        const ERROR_SHARING_VIOLATION: i32 = 32;
        let mut attempts = 0;
        let result: io::Result<()> = patiently(Path::new("held.exe"), || {
            attempts += 1;
            Err(io::Error::from_raw_os_error(ERROR_SHARING_VIOLATION))
        });
        assert_eq!(attempts, 10);
        let error = result.expect_err("must give up").to_string();
        assert!(
            error.contains("another program (often antivirus) is using held.exe"),
            "{error}"
        );
    }
}
