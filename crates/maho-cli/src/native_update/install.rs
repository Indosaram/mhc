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

/// Like [`patiently`] for an `operation` that does not wait itself.
pub(super) fn wait_for_file<T>(
    path: &Path,
    mut operation: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    patiently(path, || {
        let mut value = None;
        maho_support::rename_over_with(
            cfg!(windows),
            || {
                value = Some(operation()?);
                Ok(())
            },
            std::thread::sleep,
        )?;
        value.ok_or_else(|| io::Error::other("the operation did not run"))
    })
}

/// A rename within the install root. Tests replace it to make a step fail.
type Rename<'a> = &'a dyn Fn(&Path, &Path) -> io::Result<()>;

fn move_path(from: &Path, to: &Path) -> io::Result<()> {
    wait_for_file(from, || std::fs::rename(from, to))
}

/// Runs `work` on a thread where it may block. The runtime of the caller draws the screen of a session.
pub(super) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| error.to_string())?
}

/// Like [`blocking`] for a sequence of blocking steps and version checks. It has a runtime of its own, so
/// it goes on when the caller is cancelled instead of stopping between two steps.
async fn uninterrupted<T, F>(work: impl FnOnce() -> F + Send + 'static) -> Result<T, String>
where
    T: Send + 'static,
    F: std::future::Future<Output = Result<T, String>>,
{
    blocking(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        runtime.block_on(work())
    })
    .await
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
    let mut child = wait_for_file(executable, || command.spawn())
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
    let (pubkey, version) = (pubkey.map(str::to_owned), release.version.clone());
    let extraction = workspace.join("extracted");
    let zipped = release.asset_name.ends_with(".zip");
    uninterrupted(move || async move {
        signature::verify_archive(
            pubkey.as_deref(),
            &archive_path,
            signature_text.as_deref(),
            &version,
            allow_unsigned,
        )
        .map_err(|error| error.to_string())?;
        let candidate = archive::extract(&archive_path, &extraction, zipped)?;
        manifest::validate(&candidate)?;
        check_version(&exe(&candidate, "mhc"), &version).await?;
        Ok(candidate)
    })
    .await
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
fn lock_for_repair(root: &Path, version: &str) -> Result<lease::ExclusiveVersion, String> {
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

/// Whether the root launcher is the one of `package`.
fn has_launcher_of(root: &Path, package: &Path) -> Result<bool, String> {
    let packaged = exe(package, "mhc-launcher");
    wait_for_file(&packaged, || {
        manifest::same_file(&packaged, &exe(root, "mhc"))
    })
    .map_err(|error| {
        format!(
            "cannot compare the launcher with {}: {error}",
            packaged.display()
        )
    })
}

/// Copies the launcher `packaged` into the root and syncs it, so that only renames remain.
fn stage_launcher(
    root: &Path,
    packaged: &Path,
    copy: impl Fn(&Path, &Path) -> io::Result<u64>,
) -> Result<PathBuf, String> {
    let staged = launcher_path(root, ".mhc.new-");
    let copied = wait_for_file(packaged, || {
        copy(packaged, &staged)?;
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
        Ok(()) => Ok(staged),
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

/// Undoes [`swap_launcher`], which returned `previous`.
fn restore_launcher(launcher: &Path, previous: Option<&Path>) -> io::Result<()> {
    match previous {
        Some(previous) => move_path(previous, launcher),
        None => remove_if_present(launcher),
    }
}

/// Puts the launcher `staged` at `R/mhc` and returns where the previous one is now, `None` when there was
/// none. A failure leaves the previous launcher in place.
///
/// Unix replaces it with one rename. Windows (`aside`) cannot replace a running program but can rename it,
/// so the old one steps aside first. A process killed between these two renames leaves no `mhc.exe`; running
/// `install.ps1` again puts it back.
fn swap_launcher(
    root: &Path,
    staged: &Path,
    aside: bool,
    rename: Rename<'_>,
) -> io::Result<Option<PathBuf>> {
    let launcher = exe(root, "mhc");
    if !exists(&launcher)? {
        rename(staged, &launcher)?;
        return Ok(None);
    }
    let previous = launcher_path(root, ".mhc.old-");
    if aside {
        rename(&launcher, &previous)?;
        if let Err(error) = rename(staged, &launcher) {
            return Err(
                match wait_for_file(&previous, || rename(&previous, &launcher)) {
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
    Ok(Some(previous))
}

/// Makes the launcher of the installed package `package` the root launcher when they differ, and checks
/// that it starts `version`. Returns whether it was replaced; on failure the previous one is back.
/// The caller holds the update lease and runs this in [`uninterrupted`].
async fn install_launcher(root: &Path, package: &Path, version: &str) -> Result<bool, String> {
    let launcher = exe(root, "mhc");
    if has_launcher_of(root, package)? {
        check_version(&launcher, version).await?;
        return Ok(false);
    }
    let staged = stage_launcher(root, &exe(package, "mhc-launcher"), |from, to| {
        std::fs::copy(from, to)
    })?;
    // The staged launcher reads the same pointer, so it proves itself before anything is replaced.
    let swapped = match check_version(&staged, version).await {
        // On Windows there is no launcher between the two renames, so neither waits: a refused one undoes
        // the swap, and then the whole swap is tried again.
        Ok(()) => wait_for_file(&launcher, || {
            swap_launcher(root, &staged, cfg!(windows), &|from, to| {
                std::fs::rename(from, to)
            })
        })
        .map_err(|error| format!("cannot replace the launcher: {error}")),
        Err(error) => Err(format!("the new launcher does not work: {error}")),
    };
    let previous = match swapped {
        Ok(previous) => previous,
        Err(error) => {
            return Err(match remove_if_present(&staged) {
                Ok(()) => error,
                Err(cleanup) => format!("{error}; cannot remove {}: {cleanup}", staged.display()),
            });
        }
    };
    let verified = match archive::sync_directory(root) {
        Ok(()) => check_version(&launcher, version).await,
        Err(error) => Err(error),
    };
    if let Err(error) = verified {
        return Err(match restore_launcher(&launcher, previous.as_deref()) {
            Ok(()) => error,
            Err(restore) => format!(
                "{error}; cannot restore the previous launcher: {restore}; run the release installer again"
            ),
        });
    }
    if let Some(previous) = &previous {
        // Windows refuses while a session runs it; the next update removes it.
        let _ = std::fs::remove_file(previous);
    }
    Ok(true)
}

/// Replaces the root launcher when the current package carries a different one. Returns whether it did;
/// `false` as well when another updater is running or this user cannot write the install root.
pub(super) async fn refresh_launcher(root: &Path) -> Result<bool, String> {
    let root = root.to_path_buf();
    uninterrupted(move || async move {
        let current = || -> Result<PathBuf, String> {
            Ok(root.join("versions").join(pointer::read(&root)?.current))
        };
        if has_launcher_of(&root, &current()?)? {
            return Ok(false);
        }
        let _update = match lease::UpdateLease::acquire(&root) {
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
        let package = current()?;
        if has_launcher_of(&root, &package)? {
            return Ok(false);
        }
        manifest::validate_listed(&package).map_err(|error| {
            format!("the installed mhc is damaged: {error}; run `mhc update --force`")
        })?;
        let version = printed_version(&exe(&package, "mhc")).await?;
        install_launcher(&root, &package, &version).await
    })
    .await
}

/// Atomically points new launches at `version`, then runs `activate`; on failure the previous pointer is
/// restored.
async fn switch<T, F, Fut>(
    root: &Path,
    old: &Pointer,
    version: &str,
    publish: impl Fn(&Path, &Pointer) -> Result<(), String>,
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
    let activated = match publish(root, &Pointer::new(version.to_owned(), previous)) {
        Ok(()) => activate().await,
        Err(error) => Err(error),
    };
    activated.map_err(|error| {
        // A pointer that could not be replaced needs no second wait for whoever holds it.
        let restored = if pointer::read(root).as_ref() == Ok(old) {
            Ok(())
        } else {
            publish(root, old)
        };
        match restored {
            Ok(()) => format!("{error}; previous version restored"),
            Err(restore) => {
                format!("{error}; cannot restore previous version pointer: {restore}")
            }
        }
    })
}

pub async fn install(release: &Release, allow_unsigned: bool) -> Result<Installed, String> {
    let root = Layout::current()?.root;
    let update = lease::UpdateLease::acquire(&root).map_err(|error| error.to_string())?;
    install_locked(&root, update, release, allow_unsigned).await
}

/// Startup auto-update into the install root `root`; only signed releases are installed. `None` when
/// another updater holds the root. A pointer already at or past `release` (another session updated
/// first) is reported as installed without downloading.
pub(super) async fn install_unattended(
    root: &Path,
    release: &Release,
) -> Result<Option<Installed>, String> {
    let update = match lease::UpdateLease::acquire(root) {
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
    install_locked(root, update, release, false).await.map(Some)
}

async fn install_locked(
    root: &Path,
    update: lease::UpdateLease,
    release: &Release,
    allow_unsigned: bool,
) -> Result<Installed, String> {
    let version = pointer::version_dir(&release.version)?;
    let (old, staging) = {
        let (root, version) = (root.to_path_buf(), version.clone());
        blocking(move || prepare(&root, &version)).await?
    };
    let candidate = match stage(release, staging.path(), allow_unsigned).await {
        Ok(candidate) => candidate,
        Err(error) => {
            // Nothing is installed yet; the next update removes what this cannot.
            let _ = blocking(move || staging.close().map_err(|error| error.to_string())).await;
            return Err(error);
        }
    };
    activate(
        root.to_path_buf(),
        update,
        staging,
        candidate,
        old,
        version,
        pointer::publish,
    )
    .await
}

/// Reads the pointer, `None` when it was damaged and has been set aside, refuses an older `version` and
/// creates the staging directory.
fn prepare(root: &Path, version: &str) -> Result<(Option<Pointer>, tempfile::TempDir), String> {
    let old = pointer::read_or_set_aside(root)?;
    // The running payload may be older than the current one, so its caller cannot tell. A name that is no
    // release version (a local build) cannot be compared; the user asked for the release.
    let current = match &old {
        Some(pointer) => pointer.current.clone(),
        None => Layout::current()?.version,
    };
    if super::release::compare_versions(version, &current) == Ok(std::cmp::Ordering::Less) {
        return Err(format!(
            "mhc {current} is already installed; refusing to go back to {version}"
        ));
    }
    let staging = tempfile::Builder::new()
        .prefix(".staging-")
        .tempdir_in(root)
        .map_err(|error| format!("cannot create staging directory: {error}"))?;
    Ok((old, staging))
}

/// Installs the verified package `candidate` and makes it current: everything of an update that changes the
/// installation, as one [`uninterrupted`] step that keeps the update lease until it is done.
async fn activate(
    root: PathBuf,
    update: lease::UpdateLease,
    staging: tempfile::TempDir,
    candidate: PathBuf,
    old: Option<Pointer>,
    version: String,
    publish: impl Fn(&Path, &Pointer) -> Result<(), String> + Send + 'static,
) -> Result<Installed, String> {
    uninterrupted(move || async move {
        // The lease is dropped last, after the staging directory is gone.
        let (_update, staging) = (update, staging);
        let mut warnings = Vec::new();
        let damaged_pointer = old.is_none();
        let old = match old {
            Some(pointer) => pointer,
            None => {
                warnings.push(format!(
                    "{} was damaged and has been replaced (copy kept as {})",
                    pointer::FILE_NAME,
                    pointer::DAMAGED_FILE_NAME
                ));
                // The version that runs this update is known to work.
                Pointer::new(Layout::current()?.version, None)
            }
        };
        let placed = place_package(&root, &version, &candidate, &move_path)?;
        let launcher_replaced = switch(&root, &old, &version, publish, || async {
            let package = root.join("versions").join(&version);
            manifest::validate_listed(&package)?;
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
    })
    .await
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
        let error = switch(root.path(), &old, "1.1.0", pointer::publish, || async {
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
        switch(root.path(), &old, "1.1.0", pointer::publish, || async {
            Ok(())
        })
        .await?;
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
        switch(root.path(), &old, "1.1.0", pointer::publish, || async {
            Ok(())
        })
        .await?;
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

    /// A publish that waits until the runtime of the session has run a task and then does its work. The
    /// returned task counts how often that happened and ends with the update.
    fn publish_waiting_for_the_runtime() -> (
        impl Fn(&Path, &Pointer) -> Result<(), String> + Send + 'static,
        tokio::task::JoinHandle<usize>,
    ) {
        let (waiting, mut waits) = tokio::sync::mpsc::unbounded_channel();
        let (drawn, draws) = std::sync::mpsc::channel();
        let session = tokio::spawn(async move {
            let mut count = 0;
            while waits.recv().await.is_some() {
                count += 1;
                if drawn.send(()).is_err() {
                    break;
                }
            }
            count
        });
        let publish = move |root: &Path, pointer: &Pointer| {
            waiting.send(()).map_err(|error| error.to_string())?;
            draws
                .recv_timeout(Duration::from_secs(20))
                .map_err(|_| "the runtime stands still".to_owned())?;
            pointer::publish(root, pointer)
        };
        (publish, session)
    }

    /// The fixture package cannot run, so this update publishes twice: the new version and the old one.
    #[tokio::test]
    async fn a_session_keeps_drawing_while_the_pointer_is_waited_for() -> TestResult {
        let root = installed_root(&["0.9.0"], "0.9.0")?;
        let old = pointer::read(root.path())?;
        let staging = tempfile::tempdir_in(root.path())?;
        let candidate = staging.path().join("package");
        std::fs::create_dir(&candidate)?;
        manifest::tests::fixture(&candidate)?;
        let (publish, session) = publish_waiting_for_the_runtime();
        let error = activate(
            root.path().to_path_buf(),
            lease::UpdateLease::acquire(root.path())?,
            staging,
            candidate,
            Some(old.clone()),
            "1.0.0".into(),
            publish,
        )
        .await
        .err()
        .ok_or("the package cannot run")?;
        assert!(!error.contains("stands still"), "{error}");
        assert!(error.contains("previous version restored"), "{error}");
        assert_eq!(session.await?, 2);
        assert_eq!(pointer::read(root.path())?, old);
        Ok(())
    }

    /// Ending a session drops the update future at its current wait.
    #[tokio::test]
    async fn a_cancelled_activation_still_restores_the_previous_version() -> TestResult {
        let root = installed_root(&["0.9.0"], "0.9.0")?;
        let old = pointer::read(root.path())?;
        let staging = tempfile::tempdir_in(root.path())?;
        let candidate = staging.path().join("package");
        std::fs::create_dir(&candidate)?;
        manifest::tests::fixture(&candidate)?;
        let (published, mut publishes) = tokio::sync::mpsc::unbounded_channel();
        let (resume, resumed) = std::sync::mpsc::channel::<()>();
        let update = tokio::spawn(activate(
            root.path().to_path_buf(),
            lease::UpdateLease::acquire(root.path())?,
            staging,
            candidate,
            Some(old.clone()),
            "1.0.0".into(),
            move |root: &Path, pointer: &Pointer| {
                pointer::publish(root, pointer)?;
                published
                    .send(pointer.current.clone())
                    .map_err(|error| error.to_string())?;
                resumed
                    .recv_timeout(Duration::from_secs(20))
                    .map_err(|error| error.to_string())
            },
        ));
        assert_eq!(publishes.recv().await.as_deref(), Some("1.0.0"));
        update.abort();
        assert!(update.await.is_err_and(|error| error.is_cancelled()));
        resume.send(())?;
        let restored = tokio::time::timeout(Duration::from_secs(20), publishes.recv()).await?;
        assert_eq!(restored.as_deref(), Some("0.9.0"));
        assert_eq!(pointer::read(root.path())?, old);
        resume.send(())?;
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
                let previous = swap_launcher(root.path(), &staged, aside, &move_path)?;
                assert_eq!(std::fs::read(&launcher)?, b"new");
                assert_eq!(previous.is_some(), had_launcher);
                restore_launcher(&launcher, previous.as_deref())?;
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
    fn a_scanned_launcher_is_staged_once_the_scanner_lets_go() -> TestResult {
        use std::os::windows::fs::OpenOptionsExt;
        let root = tempfile::tempdir()?;
        let packaged = root.path().join("mhc-launcher.exe");
        std::fs::write(&packaged, "launcher")?;
        let scanner = std::cell::RefCell::new(Some(
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&packaged)?,
        ));
        let attempts = std::cell::Cell::new(0);
        let staged = stage_launcher(root.path(), &packaged, |from, to| {
            attempts.set(attempts.get() + 1);
            let copied = std::fs::copy(from, to);
            // The first refusal is the signal to let go.
            drop(scanner.take());
            copied
        })?;
        assert_eq!(attempts.get(), 2);
        assert_eq!(std::fs::read(staged)?, b"launcher");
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
