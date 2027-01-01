//! Port of `packages/machine-ops/src/files/identity-access.ts` (senpi#7528), hardened against
//! TOCTOU path swaps by verifying the opened descriptor rather than the requested path.

use crate::errors::{MachineOpError, OpErrorCode};
use crate::files::bounded_realpath::{
    fold_path_for_case_insensitive_filesystem, is_missing_path_error,
};
use crate::files::filesystem_answer::{FILESYSTEM_ANSWER_DEADLINE_MS, filesystem_answer};
use crate::files::identity_walk::mounted_identity_aliases;
use crate::policy::filesystem::canonicalize_filesystem_path;
use crate::policy::gate::normalize_resolve;
use crate::types::{AbortSignal, EntryType, ListEntry, StatAccess};
use regex::Regex;
use std::ffi::OsStr;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// The marker a refused identity file's error message starts with, followed by the protected name, or by the reason when
/// nothing can be opened because the protected names are unknown.
pub const IDENTITY_FILE_REFUSED: &str = "IDENTITY_FILE_REFUSED";

tokio::task_local! {
    static SERVICE_DIRECTORY: PathBuf;
}

/// The authenticated service's state directory adds protection; it never replaces local roots.
pub async fn with_device_identity_directory<F: Future>(dir: Option<PathBuf>, run: F) -> F::Output {
    match dir {
        Some(dir) => SERVICE_DIRECTORY.scope(dir, run).await,
        None => run.await,
    }
}

#[cfg(test)]
type TestHookFn = std::sync::Arc<dyn Fn(&Path) + Send + Sync>;

#[cfg(test)]
#[derive(Clone, Default)]
struct TestHooks {
    before_open: Option<TestHookFn>,
    after_open: Option<TestHookFn>,
    before_create_openat: Option<TestHookFn>,
}

#[cfg(test)]
tokio::task_local! {
    static TEST_HOME: Option<PathBuf>;
    static TEST_HOOKS: TestHooks;
}

#[cfg(test)]
fn current_test_hooks() -> TestHooks {
    TEST_HOOKS.try_with(Clone::clone).unwrap_or_default()
}

fn env_dir(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn resolve(path: &Path) -> PathBuf {
    normalize_resolve(&std::env::current_dir().unwrap_or_default(), path)
}

fn unique(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for path in paths {
        if !out.contains(&path) {
            out.push(path);
        }
    }
    out
}

fn home_dir() -> Option<PathBuf> {
    #[cfg(test)]
    if let Ok(home) = TEST_HOME.try_with(Clone::clone) {
        return home;
    }
    maho_support::home_dir()
}

/// The home that holds the identity files. Without one nobody can tell which files are protected, so every check fails
/// closed instead of protecting names below the working directory.
fn home() -> Result<PathBuf, MachineOpError> {
    home_dir().ok_or_else(|| {
        MachineOpError::new(
            OpErrorCode::PolicyDenied,
            format!(
                "{IDENTITY_FILE_REFUSED} no home directory was found, so the device identity files cannot be told from other files. Set HOME."
            ),
        )
    })
}

/// `~/.omo`: it holds an identity file among the settings, skills, plans and worktrees every session works with.
pub(crate) fn shared_home() -> Result<PathBuf, MachineOpError> {
    Ok(resolve(&home()?.join(".omo")))
}

fn names() -> Result<Vec<PathBuf>, MachineOpError> {
    let home = home()?;
    let mut names = vec![
        home.join(".omo/device-identity.json"),
        home.join(".omo/device-service/device-identity.json"),
        home.join(".config/typevault/identity.json"),
    ];
    if let Some(config) = env_dir("XDG_CONFIG_HOME") {
        names.push(config.join("typevault/identity.json"));
    }
    if let Some(state) = env_dir("OMO_DEVICE_SERVICE_STATE_DIR") {
        names.push(state.join("device-identity.json"));
    }
    if let Ok(service) = SERVICE_DIRECTORY.try_with(Clone::clone) {
        names.push(service.join("device-identity.json"));
    }
    Ok(names.into_iter().map(|name| resolve(&name)).collect())
}

pub fn identity_directories() -> Result<Vec<PathBuf>, MachineOpError> {
    Ok(unique(names()?.into_iter().map(|name| {
        name.parent().map(Path::to_path_buf).unwrap_or(name)
    })))
}

static ROTATION_SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:pending|tmp|bak|backup|old|prev(?:ious)?|rotat(?:e|ed|ion))(?:[.-].*)?$")
        .expect("rotation suffix pattern")
});
static NUMBERED_TMP_SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9]+[.-].*tmp$").expect("numbered tmp pattern"));
static NUMBERED_DOT_TMP_SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9]+\.tmp$").expect("numbered .tmp pattern"));

fn variant(name: &str, base: &str) -> bool {
    let device = base == "device-identity.json";
    let stem = if device {
        "device-identity"
    } else {
        "identity"
    };
    if !name.starts_with(stem) {
        return false;
    }
    if device && name == "device-identity.pending" {
        return true;
    }
    if name.len() == base.len() + 1 && name.starts_with(base) && name.ends_with('~') {
        return true;
    }
    let Some(suffix) = name
        .strip_prefix(base)
        .and_then(|rest| rest.strip_prefix('.'))
        .or_else(|| {
            name.strip_prefix(stem)
                .and_then(|rest| rest.strip_prefix('.'))
        })
    else {
        return false;
    };
    ROTATION_SUFFIX.is_match(suffix)
        || NUMBERED_TMP_SUFFIX.is_match(suffix)
        || NUMBERED_DOT_TMP_SUFFIX.is_match(suffix)
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn refused(name: &Path) -> MachineOpError {
    MachineOpError::new(
        OpErrorCode::PolicyDenied,
        format!("{IDENTITY_FILE_REFUSED} {}", name.display()),
    )
}

fn refused_reason(path: &Path, reason: &str) -> MachineOpError {
    MachineOpError::new(
        OpErrorCode::PolicyDenied,
        format!("{IDENTITY_FILE_REFUSED} {} ({reason})", path.display()),
    )
}

fn fold_path(path: &Path) -> PathBuf {
    fold_path_for_case_insensitive_filesystem(path.to_path_buf())
}

fn canonicalize_sync(path: &Path) -> std::io::Result<PathBuf> {
    let resolved = resolve(path);
    match std::fs::canonicalize(&resolved) {
        Ok(canon) => Ok(canon),
        Err(err) if is_missing_path_error(&err) => {
            let mut missing = Vec::new();
            let mut cursor = resolved.as_path();
            loop {
                match std::fs::canonicalize(cursor) {
                    Ok(mut base) => {
                        for part in missing.into_iter().rev() {
                            base.push(part);
                        }
                        return Ok(base);
                    }
                    Err(e) if is_missing_path_error(&e) => {
                        let (Some(name), Some(parent)) = (cursor.file_name(), cursor.parent())
                        else {
                            return Ok(resolved);
                        };
                        missing.push(name.to_os_string());
                        cursor = parent;
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        Err(err) => Err(err),
    }
}

#[cfg(unix)]
fn errno_io(errno: nix::errno::Errno) -> std::io::Error {
    std::io::Error::from_raw_os_error(errno as i32)
}

#[cfg(unix)]
fn openat_file(
    dirfd: Option<i32>,
    path: &Path,
    flags: nix::fcntl::OFlag,
    mode: nix::sys::stat::Mode,
) -> std::io::Result<std::fs::File> {
    use std::os::fd::FromRawFd;
    let raw_fd = nix::fcntl::openat(dirfd, path, flags, mode).map_err(errno_io)?;
    #[allow(unsafe_code)]
    // SAFETY: `openat` returned a fresh, valid, owned file descriptor.
    Ok(unsafe { std::fs::File::from_raw_fd(raw_fd) })
}

#[cfg(unix)]
fn open_dir_fd_sync(dir: &Path) -> std::io::Result<std::fs::File> {
    use nix::fcntl::OFlag;
    use nix::sys::stat::Mode;
    openat_file(
        None,
        dir,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK,
        Mode::empty(),
    )
}

#[cfg(windows)]
fn open_handle_no_access(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
    std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

/// Open `dir` so that neither it nor a parent can be renamed or deleted while the handle lives.
/// Windows has no `openat` in std, so the operations that follow use the verified path, and this
/// handle keeps that path naming the verified directory. Listing access is requested because share
/// modes are not enforced for a handle opened without data access.
#[cfg(windows)]
fn open_dir_fd_sync(dir: &Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_LIST_DIRECTORY, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    std::fs::OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(dir)
}

#[cfg(not(any(unix, windows)))]
fn open_dir_fd_sync(_dir: &Path) -> std::io::Result<std::fs::File> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(unix)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct FileObject(u64, u64);

#[cfg(windows)]
#[derive(PartialEq, Eq)]
struct FileObject(same_file::Handle);

#[cfg(not(any(unix, windows)))]
#[derive(Clone, Copy, PartialEq, Eq)]
struct FileObject;

impl FileObject {
    #[cfg(unix)]
    fn from_metadata(info: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self(info.dev(), info.ino())
    }

    #[cfg(unix)]
    fn from_open_file(_file: &std::fs::File, info: &std::fs::Metadata) -> std::io::Result<Self> {
        Ok(Self::from_metadata(info))
    }

    #[cfg(unix)]
    fn from_path(path: &Path) -> std::io::Result<Option<Self>> {
        match std::fs::metadata(path) {
            Ok(info) => Ok(Some(Self::from_metadata(&info))),
            Err(err) if is_missing_path_error(&err) => Ok(None),
            Err(err) => Err(err),
        }
    }

    #[cfg(windows)]
    fn from_open_file(file: &std::fs::File, _info: &std::fs::Metadata) -> std::io::Result<Self> {
        Ok(Self(same_file::Handle::from_file(file.try_clone()?)?))
    }

    #[cfg(windows)]
    fn from_path(path: &Path) -> std::io::Result<Option<Self>> {
        match open_handle_no_access(path) {
            Ok(file) => Ok(Some(Self(same_file::Handle::from_file(file)?))),
            Err(err) if is_missing_path_error(&err) => Ok(None),
            Err(err) => Err(err),
        }
    }

    #[cfg(not(any(unix, windows)))]
    fn from_open_file(_file: &std::fs::File, _info: &std::fs::Metadata) -> std::io::Result<Self> {
        Err(std::io::ErrorKind::Unsupported.into())
    }

    #[cfg(not(any(unix, windows)))]
    fn from_path(_path: &Path) -> std::io::Result<Option<Self>> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

fn file_has_multiple_links(file: &std::fs::File, info: &std::fs::Metadata) -> bool {
    if !info.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        let _ = file;
        use std::os::unix::fs::MetadataExt;
        info.nlink() > 1
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };
        let mut by_handle = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::zeroed();
        #[allow(unsafe_code)]
        // SAFETY: `file` is a live handle and `by_handle` is a valid writable struct pointer.
        let ok =
            unsafe { GetFileInformationByHandle(file.as_raw_handle(), by_handle.as_mut_ptr()) };
        if ok == 0 {
            return true;
        }
        #[allow(unsafe_code)]
        // SAFETY: `GetFileInformationByHandle` succeeded and initialized `by_handle`.
        let by_handle = unsafe { by_handle.assume_init() };
        by_handle.nNumberOfLinks > 1
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        true
    }
}

#[cfg(target_os = "linux")]
fn real_path_of_file(file: &std::fs::File) -> std::io::Result<PathBuf> {
    use std::os::fd::AsRawFd;
    let path = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
    if path.as_os_str().as_encoded_bytes().ends_with(b" (deleted)") {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "descriptor refers to an unlinked file",
        ));
    }
    Ok(path)
}

#[cfg(target_os = "macos")]
fn real_path_of_file(file: &std::fs::File) -> std::io::Result<PathBuf> {
    use nix::fcntl::{FcntlArg, fcntl};
    use std::os::fd::AsRawFd;
    let mut path = PathBuf::new();
    fcntl(file.as_raw_fd(), FcntlArg::F_GETPATH(&mut path)).map_err(errno_io)?;
    Ok(path)
}

#[cfg(windows)]
fn real_path_of_file(file: &std::fs::File) -> std::io::Result<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_NAME_NORMALIZED, GetFinalPathNameByHandleW, VOLUME_NAME_DOS,
    };

    let handle = file.as_raw_handle();
    let flags = FILE_NAME_NORMALIZED | VOLUME_NAME_DOS;
    let mut buf = vec![0u16; 260];
    loop {
        #[allow(unsafe_code)]
        // SAFETY: `handle` is borrowed from a live `std::fs::File`; `buf` is a writable UTF-16
        // buffer of `buf.len()` code units.
        let len =
            unsafe { GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), buf.len() as u32, flags) };
        if len == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let len = len as usize;
        if len < buf.len() {
            return Ok(PathBuf::from(std::ffi::OsString::from_wide(&buf[..len])));
        }
        buf.resize(len + 1, 0);
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn real_path_of_file(_file: &std::fs::File) -> std::io::Result<PathBuf> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "descriptor realpath is unsupported on this target",
    ))
}

struct IdentityContext {
    base_names: Vec<PathBuf>,
    shared_home: PathBuf,
}

impl IdentityContext {
    fn capture() -> Result<Self, MachineOpError> {
        Ok(Self {
            base_names: unique(names()?),
            shared_home: shared_home()?,
        })
    }
}

struct ProtectedEntry {
    display_name: PathBuf,
    folded_paths: Vec<PathBuf>,
    object: Option<FileObject>,
}

struct ProtectedDirMeta {
    display_name: PathBuf,
    canon_dir: PathBuf,
    dir_folded: PathBuf,
    base_name: String,
    is_protected_dir: bool,
    #[cfg(unix)]
    dir_dev: Option<u64>,
}

struct ProtectedSnapshot {
    files: Vec<ProtectedEntry>,
    dirs: Vec<ProtectedEntry>,
    dir_metas: Vec<ProtectedDirMeta>,
}

impl ProtectedSnapshot {
    /// Collect fixed identity files and protected directories without enumerating directory contents.
    /// Hardlinks to arbitrary files in a protected directory are checked lazily in `check_hardlinks`
    /// only when the opened file has `nlink > 1`.
    fn collect(
        ctx: &IdentityContext,
        extra_file_name: Option<&str>,
        include_mount_aliases: bool,
    ) -> Result<Self, MachineOpError> {
        let shared_canon = canonicalize_sync(&ctx.shared_home).map_err(|err| {
            refused_reason(
                &ctx.shared_home,
                &format!("canonicalize shared home: {err}"),
            )
        })?;
        let shared_folded = fold_path(&shared_canon);

        let mut files = Vec::new();
        let mut dirs = Vec::new();
        let mut dir_metas = Vec::new();
        let mut canonical_protected_dirs: Vec<(usize, PathBuf)> = Vec::new();
        let mut seen_dir_display: Vec<PathBuf> = Vec::new();

        for base in &ctx.base_names {
            let dir = base.parent().map(Path::to_path_buf).unwrap_or_default();
            let base_name = file_name(base);
            let dir_canon = canonicalize_sync(&dir).map_err(|err| {
                refused_reason(&dir, &format!("canonicalize identity dir: {err}"))
            })?;
            let dir_folded = fold_path(&dir_canon);
            let is_protected_dir = dir_folded != shared_folded;

            let dir_object = FileObject::from_path(&dir_canon)
                .map_err(|err| refused_reason(&dir, &format!("stat identity dir: {err}")))?;
            #[cfg(unix)]
            let dir_dev = dir_object.map(|o| o.0);

            dir_metas.push(ProtectedDirMeta {
                display_name: dir.clone(),
                canon_dir: dir_canon.clone(),
                dir_folded: dir_folded.clone(),
                base_name: base_name.clone(),
                is_protected_dir,
                #[cfg(unix)]
                dir_dev,
            });

            if is_protected_dir && !seen_dir_display.contains(&dir) {
                seen_dir_display.push(dir.clone());
                let idx = dirs.len();
                dirs.push(ProtectedEntry {
                    display_name: dir.clone(),
                    folded_paths: unique([fold_path(&dir), dir_folded.clone()]),
                    object: dir_object,
                });
                canonical_protected_dirs.push((idx, dir_canon.clone()));
            }

            let mut candidate_names = vec![base_name.clone()];
            if base_name == "device-identity.json" {
                candidate_names.push("device-identity.pending".to_owned());
            }
            if let Some(extra) = extra_file_name
                && !extra.is_empty()
                && variant(extra, &base_name)
                && !candidate_names.iter().any(|n| n == extra)
            {
                candidate_names.push(extra.to_owned());
            }

            for entry_name in candidate_names {
                let display_name = dir.join(&entry_name);
                let canon_path = dir_canon.join(&entry_name);
                let object = FileObject::from_path(&canon_path).map_err(|err| {
                    refused_reason(&display_name, &format!("stat identity file: {err}"))
                })?;
                files.push(ProtectedEntry {
                    folded_paths: unique([fold_path(&display_name), fold_path(&canon_path)]),
                    display_name,
                    object,
                });
            }
        }

        if include_mount_aliases
            && cfg!(target_os = "linux")
            && !canonical_protected_dirs.is_empty()
        {
            let mountinfo_path = Path::new("/proc/self/mountinfo");
            let mountinfo = std::fs::read_to_string(mountinfo_path)
                .map_err(|err| refused_reason(mountinfo_path, &format!("read mountinfo: {err}")))?;
            for (idx, canon_dir) in canonical_protected_dirs {
                for alias in mounted_identity_aliases(&[canon_dir], &mountinfo) {
                    let alias_folded = fold_path(&alias);
                    if !dirs[idx].folded_paths.contains(&alias_folded) {
                        dirs[idx].folded_paths.push(alias_folded);
                    }
                }
            }
        }

        Ok(Self {
            files,
            dirs,
            dir_metas,
        })
    }

    fn check_path_and_object(
        &self,
        real_path: &Path,
        object: Option<&FileObject>,
    ) -> Result<(), MachineOpError> {
        let folded = fold_path(real_path);

        for pf in &self.files {
            if pf.folded_paths.iter().any(|p| p == &folded) {
                return Err(refused(&pf.display_name));
            }
            if let (Some(obj), Some(pf_obj)) = (object, pf.object.as_ref())
                && obj == pf_obj
            {
                return Err(refused(&pf.display_name));
            }
        }

        if let (Some(parent), Some(name)) = (real_path.parent(), real_path.file_name()) {
            let parent_folded = fold_path(parent);
            let name_str = name.to_string_lossy();
            for dm in &self.dir_metas {
                if parent_folded == dm.dir_folded && variant(&name_str, &dm.base_name) {
                    return Err(refused(&dm.display_name.join(name)));
                }
            }
        }

        for pd in &self.dirs {
            if pd.folded_paths.iter().any(|dir| folded.starts_with(dir)) {
                return Err(refused(&pd.display_name));
            }
            if let (Some(obj), Some(pd_obj)) = (object, pd.object.as_ref())
                && obj == pd_obj
            {
                return Err(refused(&pd.display_name));
            }
        }

        Ok(())
    }

    fn check_object_only(&self, object: &FileObject) -> Result<(), MachineOpError> {
        for pf in &self.files {
            if pf.object.as_ref() == Some(object) {
                return Err(refused(&pf.display_name));
            }
        }
        for pd in &self.dirs {
            if pd.object.as_ref() == Some(object) {
                return Err(refused(&pd.display_name));
            }
        }
        Ok(())
    }

    /// Scan protected directories for hardlinks matching `object`. Called only when `nlink > 1`.
    fn check_hardlinks(&self, object: &FileObject) -> Result<(), MachineOpError> {
        for dm in &self.dir_metas {
            #[cfg(unix)]
            if dm.dir_dev.is_some_and(|dev| dev != object.0) {
                continue;
            }
            let entries = match std::fs::read_dir(&dm.canon_dir) {
                Ok(entries) => entries,
                Err(err) if is_missing_path_error(&err) => continue,
                Err(err) => {
                    return Err(refused_reason(
                        &dm.display_name,
                        &format!("scandir identity dir: {err}"),
                    ));
                }
            };
            for entry in entries {
                let entry = entry.map_err(|err| {
                    refused_reason(&dm.display_name, &format!("read identity dir: {err}"))
                })?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirEntryExt;
                    if entry.ino() != object.1 {
                        continue;
                    }
                    let entry_name = entry.file_name().to_string_lossy().into_owned();
                    if variant(&entry_name, &dm.base_name) {
                        return Err(refused(&dm.display_name.join(&entry_name)));
                    }
                    if dm.is_protected_dir {
                        return Err(refused(&dm.display_name));
                    }
                }
                #[cfg(not(unix))]
                {
                    let entry_name = entry.file_name().to_string_lossy().into_owned();
                    let is_variant = variant(&entry_name, &dm.base_name);
                    if !dm.is_protected_dir && !is_variant {
                        continue;
                    }
                    let entry_obj = FileObject::from_path(&entry.path()).map_err(|err| {
                        refused_reason(&dm.display_name, &format!("stat protected entry: {err}"))
                    })?;
                    if entry_obj.as_ref() == Some(object) {
                        let refused_path = if is_variant {
                            dm.display_name.join(&entry_name)
                        } else {
                            dm.display_name.clone()
                        };
                        return Err(refused(&refused_path));
                    }
                }
            }
        }
        Ok(())
    }
}

fn verify_opened_descriptor_with_snapshot(
    file: &std::fs::File,
    info: &std::fs::Metadata,
    requested_path: &Path,
    ctx: &IdentityContext,
    pre_snapshot: Option<&ProtectedSnapshot>,
    extra_variant_name: Option<&str>,
) -> Result<(PathBuf, ProtectedSnapshot), MachineOpError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // A regular file with link count 0 was unlinked concurrently (e.g. rotated identity).
        if info.is_file() && info.nlink() == 0 {
            return Err(refused_reason(
                requested_path,
                "opened descriptor has no remaining directory link",
            ));
        }
    }

    let fd_real_path = real_path_of_file(file).map_err(|err| {
        refused_reason(
            requested_path,
            &format!("descriptor path check failed: {err}"),
        )
    })?;
    if !fd_real_path.is_absolute() {
        return Err(refused_reason(
            requested_path,
            "descriptor path is not absolute",
        ));
    }
    let fd_object = FileObject::from_open_file(file, info).map_err(|err| {
        refused_reason(
            requested_path,
            &format!("descriptor identity check failed: {err}"),
        )
    })?;

    let fd_name = file_name(&fd_real_path);
    let post_snapshot =
        ProtectedSnapshot::collect(ctx, Some(extra_variant_name.unwrap_or(&fd_name)), true)?;
    post_snapshot.check_path_and_object(&fd_real_path, Some(&fd_object))?;
    if file_has_multiple_links(file, info) {
        post_snapshot.check_hardlinks(&fd_object)?;
    }
    if let Some(pre) = pre_snapshot {
        pre.check_object_only(&fd_object)?;
    }

    Ok((fd_real_path, post_snapshot))
}

fn verify_opened_descriptor(
    file: &std::fs::File,
    info: &std::fs::Metadata,
    requested_path: &Path,
    ctx: &IdentityContext,
    pre_snapshot: Option<&ProtectedSnapshot>,
) -> Result<PathBuf, MachineOpError> {
    verify_opened_descriptor_with_snapshot(file, info, requested_path, ctx, pre_snapshot, None)
        .map(|(real_path, _)| real_path)
}

/// Typed open options for [`open_tool_file`] and [`open_tool_file_ms`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolOpenOptions {
    pub read: bool,
    pub write: bool,
    pub append: bool,
    pub truncate: bool,
    pub create: bool,
    pub create_new: bool,
    #[cfg(unix)]
    pub mode: u32,
    #[cfg(unix)]
    pub custom_flags: i32,
}

#[cfg_attr(not(unix), allow(clippy::derivable_impls))]
impl Default for ToolOpenOptions {
    fn default() -> Self {
        Self {
            read: false,
            write: false,
            append: false,
            truncate: false,
            create: false,
            create_new: false,
            #[cfg(unix)]
            mode: 0o666,
            #[cfg(unix)]
            custom_flags: 0,
        }
    }
}

impl ToolOpenOptions {
    pub fn read_only() -> Self {
        Self {
            read: true,
            ..Self::default()
        }
    }

    #[cfg(unix)]
    fn normalize_custom_flags(mut self) -> Self {
        use nix::fcntl::OFlag;
        let cf = OFlag::from_bits_truncate(self.custom_flags);
        self.truncate |= cf.contains(OFlag::O_TRUNC);
        self.append |= cf.contains(OFlag::O_APPEND);
        if cf.contains(OFlag::O_CREAT) {
            self.create = true;
            self.create_new |= cf.contains(OFlag::O_EXCL);
        }
        self
    }

    #[cfg(not(unix))]
    fn normalize_custom_flags(self) -> Self {
        self
    }

    /// Open an existing file without truncation or creation, preserving caller blocking semantics
    /// so `run_blocking_bounded` enforces `FILESYSTEM_ANSWER_DEADLINE_MS` on held opens.
    fn existing_open_options(&self) -> std::fs::OpenOptions {
        let mut opts = std::fs::OpenOptions::new();
        opts.read(self.read)
            .write(self.write)
            .append(self.append)
            .truncate(false)
            .create(false)
            .create_new(false);
        #[cfg(unix)]
        {
            use nix::fcntl::OFlag;
            use std::os::unix::fs::OpenOptionsExt;
            let stripped = self.custom_flags
                & !(OFlag::O_CREAT.bits() | OFlag::O_TRUNC.bits() | OFlag::O_EXCL.bits());
            opts.mode(self.mode);
            opts.custom_flags(stripped | OFlag::O_NOCTTY.bits() | OFlag::O_CLOEXEC.bits());
        }
        opts
    }

    #[cfg(unix)]
    fn unix_access_oflags(&self) -> Result<nix::fcntl::OFlag, std::io::Error> {
        use nix::fcntl::OFlag;
        let access = match (self.read, self.write || self.append) {
            (true, true) => OFlag::O_RDWR,
            (false, true) => OFlag::O_WRONLY,
            (true, false) => OFlag::O_RDONLY,
            (false, false) => return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput)),
        };
        let mut flags = access | OFlag::O_CLOEXEC | OFlag::O_NOCTTY;
        if self.append {
            flags |= OFlag::O_APPEND;
        }
        let extra = OFlag::from_bits_truncate(self.custom_flags)
            & !(OFlag::O_CREAT | OFlag::O_TRUNC | OFlag::O_EXCL);
        Ok(flags | extra)
    }
}

fn split_parent_and_leaf(path: &Path) -> Result<(PathBuf, &OsStr), MachineOpError> {
    let leaf = path.file_name().ok_or_else(|| {
        MachineOpError::new(
            OpErrorCode::InvalidArgument,
            format!("path has no file name: {}", path.display()),
        )
    })?;
    if leaf == "." || leaf == ".." {
        return Err(MachineOpError::new(
            OpErrorCode::InvalidArgument,
            format!("path leaf must not be '.' or '..': {}", path.display()),
        ));
    }
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    Ok((parent, leaf))
}

fn maybe_policy_denied_on_error(path: &Path, ctx: &IdentityContext) -> Result<(), MachineOpError> {
    let Ok(canon) = canonicalize_sync(path) else {
        return Ok(());
    };
    let name = file_name(&canon);
    let snap = ProtectedSnapshot::collect(ctx, Some(&name), true)?;
    snap.check_path_and_object(&canon, None)
}

fn io_or_denied(
    err: std::io::Error,
    syscall: &str,
    path: &Path,
    ctx: &IdentityContext,
) -> MachineOpError {
    maybe_policy_denied_on_error(path, ctx)
        .err()
        .unwrap_or_else(|| MachineOpError::from_io(&err, Some(syscall), Some(path)))
}

fn open_verified_parent(
    parent: &Path,
    leaf: &OsStr,
    ctx: &IdentityContext,
) -> Result<(std::fs::File, PathBuf), MachineOpError> {
    let parent_file =
        open_dir_fd_sync(parent).map_err(|err| io_or_denied(err, "open", parent, ctx))?;

    let parent_info = parent_file
        .metadata()
        .map_err(|err| MachineOpError::from_io(&err, Some("fstat"), Some(parent)))?;
    let leaf_str = leaf.to_string_lossy();
    let (parent_real, snap) = verify_opened_descriptor_with_snapshot(
        &parent_file,
        &parent_info,
        parent,
        ctx,
        None,
        Some(&leaf_str),
    )?;
    snap.check_path_and_object(&parent_real.join(leaf), None)?;
    Ok((parent_file, parent_real))
}

enum CreateAttemptError {
    AlreadyExists,
    #[cfg(unix)]
    DanglingSymlink(PathBuf),
    Fatal(MachineOpError),
}

fn create_in_verified_parent(
    path: &Path,
    options: &ToolOpenOptions,
    ctx: &IdentityContext,
    #[cfg(test)] hooks: &TestHooks,
) -> Result<std::fs::File, CreateAttemptError> {
    let (parent, leaf) = split_parent_and_leaf(path).map_err(CreateAttemptError::Fatal)?;
    let (parent_file, parent_real) =
        open_verified_parent(&parent, leaf, ctx).map_err(CreateAttemptError::Fatal)?;

    #[cfg(test)]
    if let Some(hook) = &hooks.before_create_openat {
        hook(path);
    }

    #[cfg(unix)]
    {
        use nix::fcntl::{AtFlags, OFlag, readlinkat};
        use nix::sys::stat::{Mode, SFlag, fstatat};
        use std::os::fd::AsRawFd;
        let base_flags = options.unix_access_oflags().map_err(|err| {
            CreateAttemptError::Fatal(MachineOpError::from_io(&err, Some("open"), Some(path)))
        })?;
        let flags = base_flags | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW;
        let mode = Mode::from_bits_truncate(options.mode as _);
        match openat_file(Some(parent_file.as_raw_fd()), Path::new(leaf), flags, mode) {
            Ok(file) => Ok(file),
            Err(err) if err.raw_os_error() == Some(nix::errno::Errno::EEXIST as i32) => {
                // On `create(true)`, resolve dangling symlinks hop-by-hop so allowed targets still
                // create while dangling symlinks into protected directories are refused.
                if !options.create_new
                    && let Ok(st) = fstatat(
                        Some(parent_file.as_raw_fd()),
                        leaf,
                        AtFlags::AT_SYMLINK_NOFOLLOW,
                    )
                    && SFlag::from_bits_truncate(st.st_mode).contains(SFlag::S_IFLNK)
                    && let Ok(link_target) = readlinkat(Some(parent_file.as_raw_fd()), leaf)
                {
                    let target_path = PathBuf::from(link_target);
                    let resolved = if target_path.is_absolute() {
                        target_path
                    } else {
                        parent_real.join(target_path)
                    };
                    return Err(CreateAttemptError::DanglingSymlink(resolved));
                }
                Err(CreateAttemptError::AlreadyExists)
            }
            Err(err) => Err(CreateAttemptError::Fatal(MachineOpError::from_io(
                &err,
                Some("open"),
                Some(path),
            ))),
        }
    }

    #[cfg(windows)]
    {
        let target = parent_real.join(leaf);
        let mut opts = std::fs::OpenOptions::new();
        opts.read(options.read)
            .write(options.write)
            .append(options.append)
            .create_new(true);
        let created = opts.open(&target);
        drop(parent_file);
        match created {
            Ok(file) => Ok(file),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(CreateAttemptError::AlreadyExists)
            }
            Err(err) => Err(CreateAttemptError::Fatal(MachineOpError::from_io(
                &err,
                Some("open"),
                Some(path),
            ))),
        }
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = (parent_file, parent_real, options);
        Err(CreateAttemptError::Fatal(refused_reason(
            path,
            "unsupported platform",
        )))
    }
}

fn open_tool_file_sync(
    path: &Path,
    options: ToolOpenOptions,
    ctx: IdentityContext,
    #[cfg(test)] hooks: TestHooks,
) -> Result<std::fs::File, MachineOpError> {
    let options = options.normalize_custom_flags();
    let target_name = file_name(path);
    let pre_snapshot = ProtectedSnapshot::collect(&ctx, Some(&target_name), false)?;

    #[cfg(test)]
    if let Some(hook) = &hooks.before_open {
        hook(path);
    }

    let file = if options.create_new {
        match create_in_verified_parent(
            path,
            &options,
            &ctx,
            #[cfg(test)]
            &hooks,
        ) {
            Ok(file) => file,
            Err(CreateAttemptError::Fatal(err)) => return Err(err),
            Err(_) => {
                return Err(io_or_denied(
                    std::io::ErrorKind::AlreadyExists.into(),
                    "open",
                    path,
                    &ctx,
                ));
            }
        }
    } else if options.create {
        let existing_opts = options.existing_open_options();
        #[allow(unused_mut)]
        let mut current_path = path.to_path_buf();
        let mut attempts = 0usize;
        #[cfg(unix)]
        let mut symlink_hops = 0usize;
        loop {
            match existing_opts.open(&current_path) {
                Ok(file) => break file,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    match create_in_verified_parent(
                        &current_path,
                        &options,
                        &ctx,
                        #[cfg(test)]
                        &hooks,
                    ) {
                        Ok(file) => break file,
                        #[cfg(unix)]
                        Err(CreateAttemptError::DanglingSymlink(target)) if symlink_hops < 16 => {
                            symlink_hops += 1;
                            current_path = target;
                            continue;
                        }
                        #[cfg(unix)]
                        Err(CreateAttemptError::DanglingSymlink(_)) => {
                            let err = errno_io(nix::errno::Errno::ELOOP);
                            return Err(MachineOpError::from_io(&err, Some("open"), Some(path)));
                        }
                        Err(CreateAttemptError::AlreadyExists) if attempts < 4 => {
                            attempts += 1;
                            continue;
                        }
                        Err(CreateAttemptError::AlreadyExists) => {
                            return Err(refused_reason(path, "concurrent creation race"));
                        }
                        Err(CreateAttemptError::Fatal(err)) => return Err(err),
                    }
                }
                Err(err) => return Err(io_or_denied(err, "open", &current_path, &ctx)),
            }
        }
    } else {
        options
            .existing_open_options()
            .open(path)
            .map_err(|err| io_or_denied(err, "open", path, &ctx))?
    };

    #[cfg(test)]
    if let Some(hook) = &hooks.after_open {
        hook(path);
    }

    let info = file
        .metadata()
        .map_err(|err| MachineOpError::from_io(&err, Some("fstat"), Some(path)))?;
    verify_opened_descriptor(&file, &info, path, &ctx, Some(&pre_snapshot))?;

    // Truncate only after descriptor authorization, and only on regular files (matching POSIX O_TRUNC).
    if options.truncate && info.is_file() {
        file.set_len(0)
            .map_err(|err| MachineOpError::from_io(&err, Some("ftruncate"), Some(path)))?;
    }

    Ok(file)
}

async fn run_blocking_bounded<T: Send + 'static>(
    path: &Path,
    signal: Option<&AbortSignal>,
    deadline_ms: u64,
    f: impl FnOnce() -> Result<T, MachineOpError> + Send + 'static,
) -> Result<T, MachineOpError> {
    if signal.is_some_and(AbortSignal::is_aborted) {
        return Err(MachineOpError::new(
            OpErrorCode::Aborted,
            "Operation aborted",
        ));
    }
    let cancelled = async {
        match signal {
            Some(signal) => signal.cancelled().await,
            None => std::future::pending::<()>().await,
        }
    };
    let task = async move {
        tokio::task::spawn_blocking(f)
            .await
            .unwrap_or_else(|err| Err(MachineOpError::new(OpErrorCode::IoError, err.to_string())))
    };
    tokio::select! {
        answer = tokio::time::timeout(std::time::Duration::from_millis(deadline_ms), task) => match answer {
            Ok(result) => result,
            Err(_elapsed) => Err(crate::files::filesystem_answer::FilesystemNotAnsweringError {
                path: path.to_path_buf(),
                deadline_ms,
            }
            .into()),
        },
        () = cancelled => Err(MachineOpError::new(
            OpErrorCode::Aborted,
            "Operation aborted",
        )),
    }
}

/// Every protected identity file and its existing rotation siblings, for a search engine that walks on its own: each as
/// written and by its canonical directory, the spelling a walk meets when the home is reached through a link.
pub async fn identity_files_for_native_search() -> Result<Vec<PathBuf>, MachineOpError> {
    let ctx = IdentityContext::capture()?;
    tokio::task::spawn_blocking(move || -> Result<Vec<PathBuf>, MachineOpError> {
        let mut out = Vec::new();
        for base in &ctx.base_names {
            let dir = base.parent().map(Path::to_path_buf).unwrap_or_default();
            let name = file_name(base);
            let canon_dir = canonicalize_sync(&dir)
                .map_err(|err| MachineOpError::from_io(&err, Some("realpath"), Some(&dir)))?;
            let mut names_in_dir = vec![name.clone()];
            if name == "device-identity.json" {
                names_in_dir.push("device-identity.pending".to_owned());
            }
            match std::fs::read_dir(&dir) {
                Ok(entries) => {
                    for entry in entries {
                        let entry = entry.map_err(|err| {
                            MachineOpError::from_io(&err, Some("scandir"), Some(&dir))
                        })?;
                        let entry_name = entry.file_name().to_string_lossy().into_owned();
                        if variant(&entry_name, &name)
                            && !names_in_dir.iter().any(|n| n == &entry_name)
                        {
                            names_in_dir.push(entry_name);
                        }
                    }
                }
                Err(err) if is_missing_path_error(&err) => {}
                Err(err) => return Err(MachineOpError::from_io(&err, Some("scandir"), Some(&dir))),
            }
            for entry_name in names_in_dir {
                out.push(dir.join(&entry_name));
                out.push(canon_dir.join(&entry_name));
            }
        }
        Ok(unique(out))
    })
    .await
    .unwrap_or_else(|err| Err(MachineOpError::new(OpErrorCode::IoError, err.to_string())))
}

async fn metadata(path: &Path) -> Result<Option<std::fs::Metadata>, MachineOpError> {
    match filesystem_answer(tokio::fs::metadata(path), "stat", path, None).await {
        Ok(info) => Ok(Some(info)),
        Err(error) if error.code == OpErrorCode::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

async fn is_same_object(
    canonical: &Path,
    info: &std::fs::Metadata,
    name: &Path,
) -> Result<bool, MachineOpError> {
    let (canonical, info, probe) = (canonical.to_path_buf(), info.clone(), name.to_path_buf());
    let lookup = async move {
        tokio::task::spawn_blocking(move || maho_grep::same_object(&canonical, &info, &probe))
            .await
            .unwrap_or_else(|err| Err(std::io::Error::other(err)))
    };
    match filesystem_answer(lookup, "stat", name, None).await {
        Ok(same) => Ok(same),
        Err(error) if error.code == OpErrorCode::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Whether `path` and `other` name one existing file: other spellings of one name, or links to it.
pub async fn is_same_file(path: &Path, other: &Path) -> Result<bool, MachineOpError> {
    match metadata(path).await? {
        Some(info) => is_same_object(path, &info, other).await,
        None => Ok(false),
    }
}

/// Metadata only. Volume semantics, not the platform name, determine case and aliases.
pub async fn check_identity_access(
    path: &Path,
    opened: Option<&std::fs::Metadata>,
) -> Result<(), MachineOpError> {
    check_canonical_identity(&canonicalize_filesystem_path(path).await?, opened).await
}

/// Whether `canonical`, an entry met while enumerating a directory, is a protected identity file, by any of its names.
pub(crate) async fn is_identity(canonical: &Path) -> Result<bool, MachineOpError> {
    match check_canonical_identity(canonical, None).await {
        Ok(()) => Ok(false),
        Err(error) if error.code == OpErrorCode::PolicyDenied => Ok(true),
        Err(error) => Err(error),
    }
}

async fn check_canonical_identity(
    canonical: &Path,
    opened: Option<&std::fs::Metadata>,
) -> Result<(), MachineOpError> {
    let ctx = IdentityContext::capture()?;
    let canonical_owned = canonical.to_path_buf();
    let opened = opened.cloned();
    run_blocking_bounded(canonical, None, FILESYSTEM_ANSWER_DEADLINE_MS, move || {
        let name = file_name(&canonical_owned);
        let snap = ProtectedSnapshot::collect(&ctx, Some(&name), true)?;
        #[cfg(unix)]
        let (object, multi_link) = {
            use std::os::unix::fs::MetadataExt;
            let info = match opened.as_ref() {
                Some(info) => Some(info.clone()),
                None => match std::fs::metadata(&canonical_owned) {
                    Ok(info) => Some(info),
                    Err(err) if is_missing_path_error(&err) => None,
                    Err(err) => {
                        return Err(MachineOpError::from_io(
                            &err,
                            Some("stat"),
                            Some(&canonical_owned),
                        ));
                    }
                },
            };
            let multi = info.as_ref().is_some_and(|i| i.is_file() && i.nlink() > 1);
            (info.as_ref().map(FileObject::from_metadata), multi)
        };
        #[cfg(not(unix))]
        let (object, multi_link) = {
            let _ = &opened;
            let obj = FileObject::from_path(&canonical_owned).map_err(|err| {
                MachineOpError::from_io(&err, Some("stat"), Some(&canonical_owned))
            })?;
            let multi = obj.is_some();
            (obj, multi)
        };
        snap.check_path_and_object(&canonical_owned, object.as_ref())?;
        if multi_link && let Some(obj) = object.as_ref() {
            snap.check_hardlinks(obj)?;
        }
        Ok(())
    })
    .await
}

/// Never open with truncation: the descriptor must be authorized before even a destructive write. The open is
/// bounded by the filesystem answer deadline (senpi#6736).
pub async fn open_tool_file(
    path: &Path,
    options: ToolOpenOptions,
    signal: Option<&AbortSignal>,
) -> Result<tokio::fs::File, MachineOpError> {
    open_tool_file_ms(path, options, signal, FILESYSTEM_ANSWER_DEADLINE_MS).await
}

/// [`open_tool_file`] with an explicit answer deadline for the open.
pub async fn open_tool_file_ms(
    path: &Path,
    options: ToolOpenOptions,
    signal: Option<&AbortSignal>,
    deadline_ms: u64,
) -> Result<tokio::fs::File, MachineOpError> {
    let ctx = IdentityContext::capture()?;
    let path_owned = path.to_path_buf();
    #[cfg(test)]
    let hooks = current_test_hooks();
    run_blocking_bounded(path, signal, deadline_ms, move || {
        open_tool_file_sync(
            &path_owned,
            options,
            ctx,
            #[cfg(test)]
            hooks,
        )
        .map(tokio::fs::File::from_std)
    })
    .await
}

#[cfg(unix)]
fn open_for_stat_sync(path: &Path) -> std::io::Result<std::fs::File> {
    use nix::fcntl::OFlag;
    use nix::sys::stat::Mode;

    #[cfg(target_os = "linux")]
    let flags = OFlag::O_PATH | OFlag::O_CLOEXEC;
    // `O_EVTONLY` (0x8000) + `O_NONBLOCK` on macOS opens files, directories, and FIFOs for
    // `fstat`/`F_GETPATH` without blocking on FIFOs or requiring read permission.
    #[cfg(target_os = "macos")]
    let flags = OFlag::from_bits_retain(0x8000) | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let flags = OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_NOCTTY | OFlag::O_CLOEXEC;

    match openat_file(None, path, flags, Mode::empty()) {
        Ok(file) => Ok(file),
        #[cfg(target_os = "macos")]
        Err(err) if err.raw_os_error() == Some(nix::errno::Errno::EINVAL as i32) => openat_file(
            None,
            path,
            OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_NOCTTY | OFlag::O_CLOEXEC,
            Mode::empty(),
        ),
        Err(err) => Err(err),
    }
}

#[cfg(windows)]
fn open_for_stat_sync(path: &Path) -> std::io::Result<std::fs::File> {
    open_handle_no_access(path)
}

#[cfg(not(any(unix, windows)))]
fn open_for_stat_sync(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::File::open(path)
}

fn check_access_verified_sync(
    real_path: &Path,
    info: &std::fs::Metadata,
    access_mode: StatAccess,
) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let _ = info;
        use nix::unistd::{AccessFlags, access};
        let flags = match access_mode {
            StatAccess::Read => AccessFlags::R_OK,
            StatAccess::Write => AccessFlags::W_OK,
            StatAccess::ReadWrite => AccessFlags::R_OK | AccessFlags::W_OK,
        };
        access(real_path, flags).map_err(errno_io)
    }
    #[cfg(not(unix))]
    {
        let _ = real_path;
        if matches!(access_mode, StatAccess::Write | StatAccess::ReadWrite)
            && info.permissions().readonly()
        {
            return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        }
        Ok(())
    }
}

pub(crate) async fn stat_tool_path_ms(
    path: &Path,
    access_mode: Option<StatAccess>,
    signal: Option<&AbortSignal>,
    deadline_ms: u64,
) -> Result<std::fs::Metadata, MachineOpError> {
    let ctx = IdentityContext::capture()?;
    let path_owned = path.to_path_buf();
    run_blocking_bounded(path, signal, deadline_ms, move || {
        let target_name = file_name(&path_owned);
        let pre_snapshot = ProtectedSnapshot::collect(&ctx, Some(&target_name), false)?;
        let (info, real_path) = match open_for_stat_sync(&path_owned) {
            Ok(file) => {
                let info = file.metadata().map_err(|err| {
                    MachineOpError::from_io(&err, Some("fstat"), Some(&path_owned))
                })?;
                let real_path =
                    verify_opened_descriptor(&file, &info, &path_owned, &ctx, Some(&pre_snapshot))?;
                (info, real_path)
            }
            #[cfg(target_os = "macos")]
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                // macOS `O_EVTONLY` returns EACCES on `0o000` files, while `stat(2)` succeeds.
                use std::os::unix::fs::MetadataExt;
                let canon = canonicalize_sync(&path_owned)
                    .map_err(|e| io_or_denied(e, "stat", &path_owned, &ctx))?;
                let info = std::fs::metadata(&canon)
                    .map_err(|e| io_or_denied(e, "stat", &path_owned, &ctx))?;
                let obj = FileObject::from_metadata(&info);
                let snap = ProtectedSnapshot::collect(&ctx, Some(&file_name(&canon)), true)?;
                snap.check_path_and_object(&canon, Some(&obj))?;
                if info.is_file() && info.nlink() > 1 {
                    snap.check_hardlinks(&obj)?;
                }
                pre_snapshot.check_object_only(&obj)?;
                (info, canon)
            }
            Err(err) => return Err(io_or_denied(err, "stat", &path_owned, &ctx)),
        };
        if let Some(mode) = access_mode {
            check_access_verified_sync(&real_path, &info, mode)
                .map_err(|err| MachineOpError::from_io(&err, Some("access"), Some(&path_owned)))?;
        }
        Ok(info)
    })
    .await
}

pub(crate) async fn read_tool_dir_entries_ms(
    path: &Path,
    signal: Option<&AbortSignal>,
    deadline_ms: u64,
) -> Result<(PathBuf, Vec<ListEntry>), MachineOpError> {
    let ctx = IdentityContext::capture()?;
    let path_owned = path.to_path_buf();
    run_blocking_bounded(path, signal, deadline_ms, move || {
        let dir_file = open_dir_fd_sync(&path_owned)
            .map_err(|err| io_or_denied(err, "scandir", &path_owned, &ctx))?;

        let info = dir_file
            .metadata()
            .map_err(|err| MachineOpError::from_io(&err, Some("fstat"), Some(&path_owned)))?;
        let real_path = verify_opened_descriptor(&dir_file, &info, &path_owned, &ctx, None)?;

        #[cfg(unix)]
        {
            use nix::dir::Dir;
            use nix::fcntl::AtFlags;
            use nix::sys::stat::{SFlag, fstatat};
            use std::os::fd::{AsRawFd, IntoRawFd};

            let mut dir = Dir::from_fd(dir_file.into_raw_fd()).map_err(|e| {
                MachineOpError::from_io(&errno_io(e), Some("scandir"), Some(&path_owned))
            })?;
            let dir_fd = dir.as_raw_fd();
            let mut entries = Vec::new();
            for item in dir.iter() {
                let entry = item.map_err(|e| {
                    MachineOpError::from_io(&errno_io(e), Some("scandir"), Some(&path_owned))
                })?;
                let name_cstr = entry.file_name();
                if matches!(name_cstr.to_bytes(), b"." | b"..") {
                    continue;
                }
                let entry_type = match entry.file_type() {
                    Some(nix::dir::Type::File) => EntryType::File,
                    Some(nix::dir::Type::Directory) => EntryType::Directory,
                    Some(nix::dir::Type::Symlink) => EntryType::Symlink,
                    Some(_) => EntryType::Other,
                    None => match fstatat(Some(dir_fd), name_cstr, AtFlags::AT_SYMLINK_NOFOLLOW) {
                        Ok(st) => {
                            let kind = SFlag::from_bits_truncate(st.st_mode);
                            if kind.contains(SFlag::S_IFREG) {
                                EntryType::File
                            } else if kind.contains(SFlag::S_IFDIR) {
                                EntryType::Directory
                            } else if kind.contains(SFlag::S_IFLNK) {
                                EntryType::Symlink
                            } else {
                                EntryType::Other
                            }
                        }
                        Err(_) => EntryType::Other,
                    },
                };
                entries.push(ListEntry {
                    name: name_cstr.to_string_lossy().into_owned(),
                    entry_type,
                });
            }
            Ok((real_path, entries))
        }

        #[cfg(not(unix))]
        {
            let mut entries = Vec::new();
            for item in std::fs::read_dir(&real_path)
                .map_err(|err| MachineOpError::from_io(&err, Some("scandir"), Some(&path_owned)))?
            {
                let entry = item.map_err(|err| {
                    MachineOpError::from_io(&err, Some("scandir"), Some(&path_owned))
                })?;
                let ft = entry.file_type().map_err(|err| {
                    MachineOpError::from_io(&err, Some("scandir"), Some(&path_owned))
                })?;
                let entry_type = if ft.is_file() {
                    EntryType::File
                } else if ft.is_dir() {
                    EntryType::Directory
                } else if ft.is_symlink() {
                    EntryType::Symlink
                } else {
                    EntryType::Other
                };
                entries.push(ListEntry {
                    name: entry.file_name().to_string_lossy().into_owned(),
                    entry_type,
                });
            }
            Ok((real_path, entries))
        }
    })
    .await
}

/// Create `dir` and any missing parent directories without following a swapped parent into a
/// protected identity directory.
pub async fn create_tool_dir_all_ms(
    dir: &Path,
    signal: Option<&AbortSignal>,
    deadline_ms: u64,
) -> Result<(), MachineOpError> {
    let ctx = IdentityContext::capture()?;
    let dir_owned = resolve(dir);
    run_blocking_bounded(dir, signal, deadline_ms, move || {
        create_tool_dir_all_sync(&dir_owned, &ctx)
    })
    .await
}

fn create_tool_dir_all_sync(dir: &Path, ctx: &IdentityContext) -> Result<(), MachineOpError> {
    let mut missing = Vec::new();
    let mut cursor = dir;
    let mut cur_fd = loop {
        match open_dir_fd_sync(cursor) {
            Ok(fd) => break fd,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let (Some(name), Some(parent)) = (cursor.file_name(), cursor.parent()) else {
                    return Err(MachineOpError::from_io(&err, Some("mkdir"), Some(dir)));
                };
                missing.push(name.to_os_string());
                cursor = parent;
            }
            Err(err) => return Err(io_or_denied(err, "mkdir", cursor, ctx)),
        }
    };

    let info = cur_fd
        .metadata()
        .map_err(|err| MachineOpError::from_io(&err, Some("fstat"), Some(cursor)))?;
    let mut cur_real = verify_opened_descriptor(&cur_fd, &info, cursor, ctx, None)?;

    for comp in missing.into_iter().rev() {
        let next_real = cur_real.join(&comp);
        let snap = ProtectedSnapshot::collect(ctx, Some(&comp.to_string_lossy()), true)?;
        snap.check_path_and_object(&next_real, None)?;

        #[cfg(unix)]
        let next_fd = {
            use nix::fcntl::OFlag;
            use nix::sys::stat::{Mode, mkdirat};
            use std::os::fd::AsRawFd;

            match mkdirat(
                Some(cur_fd.as_raw_fd()),
                comp.as_os_str(),
                Mode::from_bits_truncate(0o777),
            ) {
                Ok(()) | Err(nix::errno::Errno::EEXIST) => {}
                Err(e) => {
                    return Err(MachineOpError::from_io(
                        &errno_io(e),
                        Some("mkdir"),
                        Some(&next_real),
                    ));
                }
            }
            openat_file(
                Some(cur_fd.as_raw_fd()),
                Path::new(&comp),
                OFlag::O_RDONLY
                    | OFlag::O_DIRECTORY
                    | OFlag::O_NOFOLLOW
                    | OFlag::O_CLOEXEC
                    | OFlag::O_NONBLOCK,
                Mode::empty(),
            )
            .map_err(|err| MachineOpError::from_io(&err, Some("mkdir"), Some(&next_real)))?
        };

        #[cfg(not(unix))]
        let next_fd = {
            match std::fs::create_dir(&next_real) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => {
                    return Err(MachineOpError::from_io(
                        &err,
                        Some("mkdir"),
                        Some(&next_real),
                    ));
                }
            }
            open_dir_fd_sync(&next_real)
                .map_err(|err| MachineOpError::from_io(&err, Some("mkdir"), Some(&next_real)))?
        };

        let next_info = next_fd
            .metadata()
            .map_err(|err| MachineOpError::from_io(&err, Some("fstat"), Some(&next_real)))?;
        cur_real = verify_opened_descriptor(&next_fd, &next_info, &next_real, ctx, None)?;
        // The parent is released only once the verified child is held.
        drop(std::mem::replace(&mut cur_fd, next_fd));
    }
    Ok(())
}

#[cfg(unix)]
fn verify_dir_entry_not_protected(
    dir_fd: i32,
    dir_real: &Path,
    leaf: &OsStr,
    display: &Path,
    required: bool,
    ctx: &IdentityContext,
) -> Result<(), MachineOpError> {
    use nix::fcntl::AtFlags;
    use nix::sys::stat::{SFlag, fstatat};

    match fstatat(Some(dir_fd), leaf, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(st) => {
            // Unlinking/renaming a symlink affects only the link itself, not its target.
            if !SFlag::from_bits_truncate(st.st_mode).contains(SFlag::S_IFLNK) {
                #[allow(clippy::unnecessary_cast)]
                let obj = FileObject(st.st_dev as u64, st.st_ino as u64);
                let snap = ProtectedSnapshot::collect(ctx, Some(&leaf.to_string_lossy()), true)?;
                snap.check_path_and_object(&dir_real.join(leaf), Some(&obj))?;
                #[allow(clippy::unnecessary_cast)]
                if SFlag::from_bits_truncate(st.st_mode).contains(SFlag::S_IFREG)
                    && (st.st_nlink as u64) > 1
                {
                    snap.check_hardlinks(&obj)?;
                }
            }
            Ok(())
        }
        Err(nix::errno::Errno::ENOENT) if !required => Ok(()),
        Err(e) => Err(MachineOpError::from_io(
            &errno_io(e),
            Some("lstat"),
            Some(display),
        )),
    }
}

/// Remove a file through a pinned, verified parent directory descriptor on Unix (`unlinkat`).
pub async fn remove_tool_file(path: &Path) -> Result<(), MachineOpError> {
    let ctx = IdentityContext::capture()?;
    let path_owned = path.to_path_buf();
    run_blocking_bounded(path, None, FILESYSTEM_ANSWER_DEADLINE_MS, move || {
        remove_tool_file_sync(&path_owned, &ctx)
    })
    .await
}

fn remove_tool_file_sync(path: &Path, ctx: &IdentityContext) -> Result<(), MachineOpError> {
    let (parent, leaf) = split_parent_and_leaf(path)?;
    let (parent_file, parent_real) = open_verified_parent(&parent, leaf, ctx)?;

    #[cfg(unix)]
    {
        use nix::unistd::{UnlinkatFlags, unlinkat};
        use std::os::fd::AsRawFd;

        verify_dir_entry_not_protected(
            parent_file.as_raw_fd(),
            &parent_real,
            leaf,
            path,
            true,
            ctx,
        )?;
        unlinkat(
            Some(parent_file.as_raw_fd()),
            leaf,
            UnlinkatFlags::NoRemoveDir,
        )
        .map_err(|e| MachineOpError::from_io(&errno_io(e), Some("unlink"), Some(path)))
    }

    #[cfg(not(unix))]
    {
        let target = parent_real.join(leaf);
        verify_path_not_protected_non_unix(&target, leaf, path, ctx)?;
        let removed = std::fs::remove_file(&target)
            .map_err(|err| MachineOpError::from_io(&err, Some("unlink"), Some(path)));
        drop(parent_file);
        removed
    }
}

#[cfg(not(unix))]
fn verify_path_not_protected_non_unix(
    target: &Path,
    leaf: &OsStr,
    display: &Path,
    ctx: &IdentityContext,
) -> Result<(), MachineOpError> {
    let snap = ProtectedSnapshot::collect(ctx, Some(&leaf.to_string_lossy()), true)?;
    let obj = FileObject::from_path(target)
        .map_err(|err| MachineOpError::from_io(&err, Some("stat"), Some(display)))?;
    snap.check_path_and_object(target, obj.as_ref())?;
    if let Some(obj) = obj.as_ref() {
        snap.check_hardlinks(obj)?;
    }
    // `obj` (holding a Windows file HANDLE) is dropped before returning so remove/rename can proceed.
    Ok(())
}

/// Rename `from` to `to` through pinned, verified parent directory descriptors on Unix (`renameat`).
pub async fn rename_tool_file(from: &Path, to: &Path) -> Result<(), MachineOpError> {
    let ctx = IdentityContext::capture()?;
    let (from_owned, to_owned) = (from.to_path_buf(), to.to_path_buf());
    run_blocking_bounded(to, None, FILESYSTEM_ANSWER_DEADLINE_MS, move || {
        rename_tool_file_sync(&from_owned, &to_owned, &ctx)
    })
    .await
}

fn rename_tool_file_sync(
    from: &Path,
    to: &Path,
    ctx: &IdentityContext,
) -> Result<(), MachineOpError> {
    let (from_parent, from_leaf) = split_parent_and_leaf(from)?;
    let (to_parent, to_leaf) = split_parent_and_leaf(to)?;
    let (from_parent_file, from_parent_real) = open_verified_parent(&from_parent, from_leaf, ctx)?;
    let (to_parent_file, to_parent_real) = open_verified_parent(&to_parent, to_leaf, ctx)?;

    #[cfg(unix)]
    {
        use nix::fcntl::renameat;
        use std::os::fd::AsRawFd;

        verify_dir_entry_not_protected(
            from_parent_file.as_raw_fd(),
            &from_parent_real,
            from_leaf,
            from,
            true,
            ctx,
        )?;
        verify_dir_entry_not_protected(
            to_parent_file.as_raw_fd(),
            &to_parent_real,
            to_leaf,
            to,
            false,
            ctx,
        )?;
        renameat(
            Some(from_parent_file.as_raw_fd()),
            from_leaf,
            Some(to_parent_file.as_raw_fd()),
            to_leaf,
        )
        .map_err(|e| MachineOpError::from_io(&errno_io(e), Some("rename"), Some(to)))
    }

    #[cfg(not(unix))]
    {
        let from_target = from_parent_real.join(from_leaf);
        let to_target = to_parent_real.join(to_leaf);
        verify_path_not_protected_non_unix(&from_target, from_leaf, from, ctx)?;
        verify_path_not_protected_non_unix(&to_target, to_leaf, to, ctx)?;
        let renamed = std::fs::rename(&from_target, &to_target)
            .map_err(|err| MachineOpError::from_io(&err, Some("rename"), Some(to)));
        drop((from_parent_file, to_parent_file));
        renamed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn a_verified_parent_cannot_be_swapped_while_it_is_held() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = std::fs::canonicalize(temp.path()).expect("canon");
        let outer = root.join("outer");
        let parent = outer.join("inner");
        std::fs::create_dir_all(&parent).expect("mkdir parent");
        std::fs::write(parent.join("a.txt"), "a").expect("seed");
        let ctx = IdentityContext::capture().expect("context");

        let (held, real) =
            open_verified_parent(&parent, OsStr::new("a.txt"), &ctx).expect("verified parent");
        std::fs::rename(&parent, outer.join("moved")).expect_err("held directory was renamed");
        std::fs::rename(&outer, root.join("moved")).expect_err("parent of it was renamed");
        std::fs::rename(real.join("a.txt"), real.join("b.txt")).expect("rename inside");
        std::fs::remove_file(real.join("b.txt")).expect("remove inside");
        drop(held);
        std::fs::rename(&parent, outer.join("moved")).expect("released directory");
    }

    #[test]
    fn tool_open_options_defaults_and_custom_flags_normalization() {
        let default = ToolOpenOptions::default();
        assert!(
            !default.read
                && !default.write
                && !default.append
                && !default.truncate
                && !default.create
                && !default.create_new
        );
        let ro = ToolOpenOptions::read_only();
        assert!(ro.read && !ro.write && !ro.create && !ro.truncate);

        #[cfg(unix)]
        {
            use nix::fcntl::OFlag;
            assert_eq!(default.mode, 0o666);
            assert_eq!(default.custom_flags, 0);
            let normalized = ToolOpenOptions {
                write: true,
                custom_flags: (OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_TRUNC | OFlag::O_APPEND)
                    .bits(),
                ..Default::default()
            }
            .normalize_custom_flags();
            assert!(
                normalized.create
                    && normalized.create_new
                    && normalized.truncate
                    && normalized.append
            );
        }
    }

    #[tokio::test]
    async fn edge_cases_permissions_append_exclusive_symlinks_long_paths() {
        use tokio::io::AsyncWriteExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let root = tokio::fs::canonicalize(temp.path()).await.expect("canon");
        let svc = root.join("svc");
        tokio::fs::create_dir(&svc).await.expect("mkdir svc");

        with_device_identity_directory(Some(svc.clone()), async {
            let default_file = root.join("default.txt");
            let opts = ToolOpenOptions {
                write: true,
                create: true,
                truncate: true,
                ..Default::default()
            };
            let mut f = open_tool_file(&default_file, opts, None)
                .await
                .expect("create default");
            f.write_all(b"first").await.expect("write");
            f.flush().await.expect("flush");
            drop(f);
            assert_eq!(
                tokio::fs::read_to_string(&default_file)
                    .await
                    .expect("read"),
                "first"
            );

            let append_opts = ToolOpenOptions {
                append: true,
                ..Default::default()
            };
            let mut f = open_tool_file(&default_file, append_opts, None)
                .await
                .expect("append");
            f.write_all(b"-second").await.expect("append write");
            f.flush().await.expect("flush append");
            drop(f);
            assert_eq!(
                tokio::fs::read_to_string(&default_file)
                    .await
                    .expect("read appended"),
                "first-second"
            );

            let excl_opts = ToolOpenOptions {
                write: true,
                create_new: true,
                ..Default::default()
            };
            let err = open_tool_file(&default_file, excl_opts, None)
                .await
                .expect_err("create_new on existing must fail");
            assert_eq!(err.fs_code.as_deref(), Some("EEXIST"));

            let mut deep = root.clone();
            for i in 0..8 {
                deep.push(format!("segment_{i:02}_aaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
            }
            create_tool_dir_all_ms(&deep, None, FILESYSTEM_ANSWER_DEADLINE_MS)
                .await
                .expect("mkdir deep");
            let deep_file = deep.join("deep.txt");
            let mut f = open_tool_file(&deep_file, opts, None)
                .await
                .expect("open deep");
            f.write_all(b"deep").await.expect("write deep");
            f.flush().await.expect("flush deep");
            drop(f);
            assert_eq!(
                tokio::fs::read_to_string(&deep_file)
                    .await
                    .expect("read deep"),
                "deep"
            );

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;

                let secret_mode_file = root.join("mode600.txt");
                let m600 = ToolOpenOptions {
                    write: true,
                    create_new: true,
                    mode: 0o600,
                    ..Default::default()
                };
                let _f = open_tool_file(&secret_mode_file, m600, None)
                    .await
                    .expect("create 0600");
                let mode = std::fs::metadata(&secret_mode_file)
                    .expect("stat 0600")
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(mode, 0o600);

                let allowed_target = root.join("dangling_allowed_target.txt");
                let allowed_link = root.join("dangling_allowed_link.txt");
                std::os::unix::fs::symlink(&allowed_target, &allowed_link)
                    .expect("symlink allowed");
                let mut f = open_tool_file(&allowed_link, opts, None)
                    .await
                    .expect("create through allowed dangling symlink");
                f.write_all(b"via-link").await.expect("write");
                f.flush().await.expect("flush via-link");
                drop(f);
                assert_eq!(
                    tokio::fs::read_to_string(&allowed_target)
                        .await
                        .expect("read target"),
                    "via-link"
                );

                let blocked_target = svc.join("dangling_blocked.txt");
                let blocked_link = root.join("dangling_blocked_link.txt");
                std::os::unix::fs::symlink(&blocked_target, &blocked_link)
                    .expect("symlink blocked");
                let err = open_tool_file(&blocked_link, opts, None)
                    .await
                    .expect_err("dangling symlink into svc must be refused");
                assert_eq!(err.code, OpErrorCode::PolicyDenied);
                assert!(!blocked_target.exists());

                let _dev_null = open_tool_file(Path::new("/dev/null"), opts, None)
                    .await
                    .expect("open /dev/null with truncate");

                let fifo_path = root.join("test.fifo");
                nix::unistd::mkfifo(&fifo_path, nix::sys::stat::Mode::from_bits_truncate(0o600))
                    .expect("mkfifo");
                let rd = ToolOpenOptions::read_only();
                let rd_nb = ToolOpenOptions {
                    read: true,
                    custom_flags: nix::fcntl::OFlag::O_NONBLOCK.bits(),
                    ..Default::default()
                };
                drop(
                    open_tool_file(&fifo_path, rd_nb, None)
                        .await
                        .expect("open fifo O_RDONLY|O_NONBLOCK"),
                );
                let wr_nb = ToolOpenOptions {
                    write: true,
                    custom_flags: nix::fcntl::OFlag::O_NONBLOCK.bits(),
                    ..Default::default()
                };
                assert_eq!(
                    open_tool_file(&fifo_path, wr_nb, None)
                        .await
                        .expect_err("open fifo O_WRONLY|O_NONBLOCK")
                        .code,
                    OpErrorCode::IoError
                );

                let unreadable = root.join("unreadable.txt");
                tokio::fs::write(&unreadable, "x").await.expect("write");
                std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000))
                    .expect("chmod 000");
                assert!(
                    stat_tool_path_ms(&unreadable, None, None, FILESYSTEM_ANSWER_DEADLINE_MS)
                        .await
                        .expect("stat 0o000")
                        .is_file()
                );
                assert_ne!(
                    open_tool_file(&unreadable, rd, None)
                        .await
                        .expect_err("open 0o000")
                        .code,
                    OpErrorCode::PolicyDenied
                );
                let _ =
                    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o600));
            }
        })
        .await;
    }

    #[test]
    fn rotation_siblings_of_an_identity_are_variants() {
        for name in [
            "device-identity.pending",
            "device-identity.json.bak",
            "device-identity.json.tmp",
            "device-identity.json.12.tmp",
            "device-identity.3.tmp",
            "device-identity.rotated-2026",
            "device-identity.json~",
        ] {
            assert!(variant(name, "device-identity.json"), "{name}");
        }
        for name in ["identity.json.old", "identity.previous", "identity.json~"] {
            assert!(variant(name, "identity.json"), "{name}");
        }
        for name in [
            "device-identity.json",
            "device-identity.jsonbak",
            "device-identity.json.notes",
            "notes.txt",
            "identity.pending",
        ] {
            assert!(!variant(name, "device-identity.json"), "{name}");
        }
    }

    #[tokio::test]
    async fn without_a_home_nothing_is_opened_or_searched() {
        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("notes.txt");
        tokio::fs::write(&file, "text").await.expect("write notes");
        let read = ToolOpenOptions::read_only();

        TEST_HOME
            .scope(None, async {
                let refusals = [
                    open_tool_file(&file, read, None).await.err(),
                    crate::files::identity_walk::identity_walk(temp.path())
                        .await
                        .err(),
                    identity_files_for_native_search().await.err(),
                ];
                for error in refusals {
                    let error = error.expect("refused without a home");
                    assert_eq!(error.code, OpErrorCode::PolicyDenied);
                    assert!(error.message.starts_with(IDENTITY_FILE_REFUSED));
                }
            })
            .await;

        let home = temp.path().join("home");
        TEST_HOME
            .scope(Some(home.clone()), async {
                let names = names().expect("a home is known");
                assert!(names.contains(&home.join(".omo/device-identity.json")));
                open_tool_file(&file, read, None)
                    .await
                    .expect("another file");
            })
            .await;
    }

    #[tokio::test]
    async fn a_hard_link_to_an_identity_file_is_refused_and_a_look_alike_is_not() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = tokio::fs::canonicalize(temp.path())
            .await
            .expect("canonicalize");
        let service = root.join("svc");
        tokio::fs::create_dir(&service).await.expect("mkdir svc");
        let identity = service.join("device-identity.json");
        let other = service.join("other.txt");
        tokio::fs::write(&identity, "{}\n")
            .await
            .expect("write identity");
        tokio::fs::write(&other, "secret\n")
            .await
            .expect("write other");
        let alias = root.join("alias.txt");
        let other_alias = root.join("other_alias.txt");
        std::fs::hard_link(&identity, &alias).expect("hard link");
        std::fs::hard_link(&other, &other_alias).expect("hard link other");
        let look_alike = root.join("look-alike.txt");
        tokio::fs::write(&look_alike, "{}\n")
            .await
            .expect("write look-alike");

        with_device_identity_directory(Some(service), async {
            let error = check_identity_access(&alias, None)
                .await
                .expect_err("a hard link to an identity is refused");
            assert_eq!(error.code, OpErrorCode::PolicyDenied);
            assert!(error.message.starts_with(IDENTITY_FILE_REFUSED));
            let other_err = open_tool_file(&other_alias, ToolOpenOptions::read_only(), None)
                .await
                .expect_err("a hard link to another file in a protected dir is refused");
            assert_eq!(other_err.code, OpErrorCode::PolicyDenied);
            check_identity_access(&look_alike, None)
                .await
                .expect("a file of the same size is not an identity");
        })
        .await;
    }

    #[cfg(unix)]
    fn swap_symlink_hook(dest: PathBuf, target: PathBuf, tmp: PathBuf) -> TestHookFn {
        std::sync::Arc::new(move |_p: &Path| {
            let _ = std::fs::remove_file(&tmp);
            std::os::unix::fs::symlink(&dest, &tmp).expect("symlink");
            std::fs::rename(&tmp, &target).expect("rename");
        })
    }

    #[cfg(unix)]
    fn swap_dir_hook(work: PathBuf, work_aside: PathBuf, svc: PathBuf) -> TestHookFn {
        std::sync::Arc::new(move |_p: &Path| {
            std::fs::rename(&work, &work_aside).expect("move work aside");
            std::os::unix::fs::symlink(&svc, &work).expect("symlink work -> svc");
        })
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hook_leaf_symlink_swap_to_identity_and_protected_dir_is_refused() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = tokio::fs::canonicalize(temp.path()).await.expect("canon");
        let svc = root.join("svc");
        tokio::fs::create_dir(&svc).await.expect("mkdir svc");
        let identity = svc.join("device-identity.json");
        let other = svc.join("other-secret.txt");
        let safe = root.join("safe.txt");
        let target = root.join("target.txt");
        let tmp = root.join("swap.tmp");
        tokio::fs::write(&identity, "SECRET_ID")
            .await
            .expect("write id");
        tokio::fs::write(&other, "SECRET_OTHER")
            .await
            .expect("write other");
        tokio::fs::write(&safe, "SAFE").await.expect("write safe");

        let read = ToolOpenOptions::read_only();
        let trunc_write = ToolOpenOptions {
            write: true,
            truncate: true,
            ..Default::default()
        };

        for (dest, opts, label) in [
            (&identity, read, "leaf swap to identity"),
            (&other, read, "leaf swap to protected dir file"),
            (&identity, trunc_write, "truncate on swapped identity"),
        ] {
            let _ = std::fs::remove_file(&target);
            std::os::unix::fs::symlink(&safe, &target).expect("symlink safe");
            let err = with_device_identity_directory(
                Some(svc.clone()),
                TEST_HOOKS.scope(
                    TestHooks {
                        before_open: Some(swap_symlink_hook(
                            dest.clone(),
                            target.clone(),
                            tmp.clone(),
                        )),
                        ..Default::default()
                    },
                    open_tool_file(&target, opts, None),
                ),
            )
            .await
            .expect_err(label);
            assert_eq!(err.code, OpErrorCode::PolicyDenied, "{label}");
            assert!(err.message.starts_with(IDENTITY_FILE_REFUSED), "{label}");
        }
        assert_eq!(
            std::fs::read_to_string(&identity).expect("read id"),
            "SECRET_ID"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hook_parent_swap_before_create_does_not_create_in_protected_dir() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = tokio::fs::canonicalize(temp.path()).await.expect("canon");
        let svc = root.join("svc");
        let work = root.join("work");
        let work_aside = root.join("work_aside");
        tokio::fs::create_dir(&svc).await.expect("mkdir svc");
        tokio::fs::create_dir(&work).await.expect("mkdir work");

        let target = work.join("created.txt");
        let create_opts = ToolOpenOptions {
            write: true,
            create: true,
            ..Default::default()
        };

        let err = with_device_identity_directory(
            Some(svc.clone()),
            TEST_HOOKS.scope(
                TestHooks {
                    before_open: Some(swap_dir_hook(work.clone(), work_aside.clone(), svc.clone())),
                    ..Default::default()
                },
                open_tool_file(&target, create_opts, None),
            ),
        )
        .await
        .expect_err("parent swap before open must refuse creation");
        assert_eq!(err.code, OpErrorCode::PolicyDenied);
        assert!(!svc.join("created.txt").exists());

        std::fs::remove_file(&work).expect("rm symlink");
        std::fs::rename(&work_aside, &work).expect("restore work");

        let _ = with_device_identity_directory(
            Some(svc.clone()),
            TEST_HOOKS.scope(
                TestHooks {
                    before_create_openat: Some(swap_dir_hook(
                        work.clone(),
                        work_aside.clone(),
                        svc.clone(),
                    )),
                    ..Default::default()
                },
                open_tool_file(&target, create_opts, None),
            ),
        )
        .await;
        assert!(!svc.join("created.txt").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hook_hardlink_with_identity_rotation_between_open_and_check_is_refused() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = tokio::fs::canonicalize(temp.path()).await.expect("canon");
        let svc = root.join("svc");
        tokio::fs::create_dir(&svc).await.expect("mkdir svc");
        let identity = svc.join("device-identity.json");
        tokio::fs::write(&identity, "OLD_SECRET")
            .await
            .expect("write id");
        let hardlink = root.join("alias.txt");
        std::fs::hard_link(&identity, &hardlink).expect("hardlink");

        let rotate_after_open = {
            let svc = svc.clone();
            let identity = identity.clone();
            std::sync::Arc::new(move |_p: &Path| {
                let tmp = svc.join("device-identity.json.new");
                std::fs::write(&tmp, "NEW_SECRET").expect("write new id");
                std::fs::rename(&tmp, &identity).expect("rotate id");
            })
        };

        let err = with_device_identity_directory(
            Some(svc.clone()),
            TEST_HOOKS.scope(
                TestHooks {
                    after_open: Some(rotate_after_open),
                    ..Default::default()
                },
                open_tool_file(&hardlink, ToolOpenOptions::read_only(), None),
            ),
        )
        .await
        .expect_err("hardlink to rotated identity must be refused");
        assert_eq!(err.code, OpErrorCode::PolicyDenied);
        assert!(err.message.starts_with(IDENTITY_FILE_REFUSED));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn remove_and_rename_tool_file_refuse_protected_targets() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = tokio::fs::canonicalize(temp.path()).await.expect("canon");
        let svc = root.join("svc");
        tokio::fs::create_dir(&svc).await.expect("mkdir svc");
        let identity = svc.join("device-identity.json");
        let other = svc.join("other.txt");
        let normal = root.join("normal.txt");
        tokio::fs::write(&identity, "SECRET")
            .await
            .expect("write id");
        tokio::fs::write(&other, "OTHER")
            .await
            .expect("write other");
        tokio::fs::write(&normal, "NORMAL")
            .await
            .expect("write normal");

        with_device_identity_directory(Some(svc.clone()), async {
            assert_eq!(
                remove_tool_file(&identity).await.expect_err("rm id").code,
                OpErrorCode::PolicyDenied
            );
            assert_eq!(
                remove_tool_file(&other).await.expect_err("rm other").code,
                OpErrorCode::PolicyDenied
            );
            assert_eq!(
                rename_tool_file(&normal, &other)
                    .await
                    .expect_err("rename into svc")
                    .code,
                OpErrorCode::PolicyDenied
            );
            assert_eq!(
                rename_tool_file(&identity, &root.join("stolen.txt"))
                    .await
                    .expect_err("rename out of svc")
                    .code,
                OpErrorCode::PolicyDenied
            );
            assert!(identity.exists());
            assert!(other.exists());

            let moved = root.join("moved.txt");
            rename_tool_file(&normal, &moved)
                .await
                .expect("normal rename");
            remove_tool_file(&moved).await.expect("normal remove");
            assert!(!moved.exists());
        })
        .await;
    }
}
