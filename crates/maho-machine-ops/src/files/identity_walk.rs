//! Port of `packages/machine-ops/src/files/identity-walk.ts` (senpi#7528).

use crate::errors::{MachineOpError, OpErrorCode};
use crate::files::bounded_realpath::is_missing_path_error;
use crate::files::identity_access::{
    IDENTITY_FILE_REFUSED, identity_base_names, identity_directories,
    identity_files_for_native_search, is_identity_variant, refused_identity, shared_home,
};
use crate::policy::filesystem::{canonicalize_filesystem_path, canonicalize_filesystem_path_sync};
use crate::policy::gate::normalize_resolve;
use regex::Regex;
use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::{LazyLock, RwLock};

fn inside(parent: &Path, path: &Path) -> bool {
    path.starts_with(parent)
}

fn push_unique(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !paths.contains(&path) {
        paths.push(path);
    }
}

fn is_clean_relative(rel: &Path) -> bool {
    rel.components()
        .all(|component| matches!(component, Component::Normal(_)))
}

#[cfg(windows)]
fn normalize_windows_key(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

static OCTAL_ESCAPE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\\([0-7]{3})").expect("octal escape pattern"));

fn decode(field: &str) -> String {
    OCTAL_ESCAPE
        .replace_all(field, |caps: &regex::Captures<'_>| {
            u32::from_str_radix(&caps[1], 8)
                .ok()
                .and_then(char::from_u32)
                .map(String::from)
                .unwrap_or_default()
        })
        .into_owned()
}

struct Mount {
    device: String,
    subtree: PathBuf,
    mount: PathBuf,
}

/// A bind mount has a different realpath but the same backing filesystem and
/// subtree. Translate the protected roots into visible mount coordinates before
/// launching helpers which only accept path globs.
pub fn mounted_identity_aliases(roots: &[PathBuf], mountinfo: &str) -> Vec<PathBuf> {
    let mut mounts: Vec<Mount> = mountinfo
        .split('\n')
        .filter_map(|line| {
            let mut fields = line.split(' ').skip(2);
            let device = fields.next().filter(|s| !s.is_empty())?;
            let subtree = fields.next().filter(|s| !s.is_empty())?;
            let mount = fields.next().filter(|s| !s.is_empty())?;
            Some(Mount {
                device: device.to_owned(),
                subtree: PathBuf::from(decode(subtree)),
                mount: PathBuf::from(decode(mount)),
            })
        })
        .collect();
    mounts.sort_by_key(|m| std::cmp::Reverse(m.mount.as_os_str().len()));
    let mut aliases = Vec::new();
    for root in roots {
        let Some((source_index, source)) = mounts
            .iter()
            .enumerate()
            .find(|(_, m)| inside(&m.mount, root))
        else {
            continue;
        };
        let backing = normalize_resolve(
            &source.subtree,
            root.strip_prefix(&source.mount).unwrap_or(Path::new("")),
        );
        for (index, m) in mounts.iter().enumerate() {
            if m.device != source.device || index == source_index {
                continue;
            }
            if let Ok(rest) = backing.strip_prefix(&m.subtree) {
                push_unique(&mut aliases, normalize_resolve(&m.mount, rest));
            } else if inside(&backing, &m.subtree) {
                push_unique(&mut aliases, m.mount.clone());
            }
        }
    }
    aliases
}

#[cfg(unix)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct DirFingerprint {
    dev: u64,
    ino: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
    ctime_sec: i64,
    ctime_nsec: i64,
    size: u64,
    nlink: u64,
}

#[cfg(unix)]
fn current_dir_fingerprint(path: &Path) -> Option<DirFingerprint> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    Some(DirFingerprint {
        dev: meta.dev(),
        ino: meta.ino(),
        mtime_sec: meta.mtime(),
        mtime_nsec: meta.mtime_nsec(),
        ctime_sec: meta.ctime(),
        ctime_nsec: meta.ctime_nsec(),
        size: meta.size(),
        nlink: meta.nlink(),
    })
}

#[cfg(not(unix))]
#[derive(Clone, Copy, PartialEq, Eq)]
struct DirFingerprint {
    modified: Option<std::time::SystemTime>,
    len: u64,
}

#[cfg(not(unix))]
fn current_dir_fingerprint(path: &Path) -> Option<DirFingerprint> {
    let meta = std::fs::metadata(path).ok()?;
    Some(DirFingerprint {
        modified: meta.modified().ok(),
        len: meta.len(),
    })
}

#[cfg(unix)]
type FileFingerprint = (u64, u64);

#[cfg(unix)]
fn current_file_fingerprint(path: &Path) -> Option<FileFingerprint> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
type FileFingerprint = (u64, Option<std::time::SystemTime>);

#[cfg(not(unix))]
fn current_file_fingerprint(path: &Path) -> Option<FileFingerprint> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()))
}

struct WatchedDirState {
    path: PathBuf,
    fingerprint: Option<DirFingerprint>,
}

struct WatchedFileState {
    path: PathBuf,
    fingerprint: Option<FileFingerprint>,
}

struct IdentitySnapshot {
    protected_paths: HashSet<PathBuf>,
    #[cfg(windows)]
    protected_paths_lower: HashSet<String>,
    protected_base_specs: Vec<(PathBuf, String)>,
    #[cfg(unix)]
    protected_inodes: HashSet<(u64, u64)>,
    #[cfg(unix)]
    protected_dir_inodes: HashSet<(u64, u64)>,
    #[cfg(windows)]
    identities: maho_grep::Identities,
    watched_dirs: Vec<WatchedDirState>,
    watched_files: Vec<WatchedFileState>,
}

impl IdentitySnapshot {
    fn is_stale(&self) -> bool {
        if self
            .watched_files
            .iter()
            .any(|entry| current_file_fingerprint(&entry.path) != entry.fingerprint)
        {
            return true;
        }
        self.watched_dirs
            .iter()
            .any(|entry| current_dir_fingerprint(&entry.path) != entry.fingerprint)
    }

    fn is_protected_path(&self, path: &Path) -> bool {
        if self.protected_paths.contains(path) {
            return true;
        }
        #[cfg(windows)]
        if self
            .protected_paths_lower
            .contains(&normalize_windows_key(path))
        {
            return true;
        }
        self.is_protected_variant_path(path)
    }

    fn is_protected_variant_path(&self, path: &Path) -> bool {
        let (Some(parent), Some(file_name)) = (path.parent(), path.file_name()) else {
            return false;
        };
        let name = file_name.to_string_lossy();
        self.protected_base_specs.iter().any(|(dir, base_name)| {
            let same_dir = {
                #[cfg(windows)]
                {
                    dir == parent || normalize_windows_key(dir) == normalize_windows_key(parent)
                }
                #[cfg(not(windows))]
                {
                    dir == parent
                }
            };
            same_dir && (name == base_name.as_str() || is_identity_variant(&name, base_name))
        })
    }
}

fn build_identity_snapshot(
    dirs: &[PathBuf],
    base_names: &[PathBuf],
) -> Result<IdentitySnapshot, MachineOpError> {
    let mut watched_dir_paths = Vec::new();
    let mut watched_file_paths = Vec::new();
    let mut files = Vec::new();
    let mut protected_base_specs = Vec::with_capacity(base_names.len() * 2);

    for dir in dirs {
        push_unique(&mut watched_dir_paths, dir.clone());
    }

    for base in base_names {
        push_unique(&mut files, base.clone());
        push_unique(&mut watched_file_paths, base.clone());
        if let (Some(dir), Some(name)) = (base.parent(), base.file_name()) {
            let name_str = name.to_string_lossy().into_owned();
            let dir_buf = dir.to_path_buf();
            push_unique(&mut watched_dir_paths, dir_buf.clone());

            if name_str == "device-identity.json" {
                let pending = dir_buf.join("device-identity.pending");
                push_unique(&mut files, pending.clone());
                push_unique(&mut watched_file_paths, pending);
            }

            protected_base_specs.push((dir_buf.clone(), name_str.clone()));
            if let Ok(canon_dir) = canonicalize_filesystem_path_sync(dir)
                && canon_dir != dir_buf
            {
                protected_base_specs.push((canon_dir, name_str.clone()));
            }

            match std::fs::read_dir(dir) {
                Ok(entries) => {
                    for entry in entries.flatten() {
                        let entry_name = entry.file_name().to_string_lossy().into_owned();
                        if is_identity_variant(&entry_name, &name_str) {
                            let variant_path = dir_buf.join(entry_name);
                            push_unique(&mut files, variant_path.clone());
                            push_unique(&mut watched_file_paths, variant_path);
                        }
                    }
                }
                Err(error) if is_missing_path_error(&error) => {}
                Err(error) => {
                    return Err(MachineOpError::from_io(&error, Some("scandir"), Some(dir)));
                }
            }
        }
    }

    let mut protected_paths = HashSet::with_capacity(files.len() * 2);
    #[cfg(windows)]
    let mut protected_paths_lower = HashSet::with_capacity(files.len() * 2);
    #[cfg(unix)]
    let mut protected_inodes = HashSet::new();
    #[cfg(unix)]
    let mut protected_dir_inodes = HashSet::new();

    for file in &files {
        #[cfg(windows)]
        protected_paths_lower.insert(normalize_windows_key(file));
        protected_paths.insert(file.clone());
        if let Ok(canonical) = canonicalize_filesystem_path_sync(file) {
            #[cfg(windows)]
            protected_paths_lower.insert(normalize_windows_key(&canonical));
            protected_paths.insert(canonical);
        }
        #[cfg(unix)]
        match std::fs::metadata(file) {
            Ok(meta) => {
                use std::os::unix::fs::MetadataExt;
                protected_inodes.insert((meta.dev(), meta.ino()));
            }
            Err(error) if is_missing_path_error(&error) => {}
            Err(error) => {
                return Err(MachineOpError::from_io(
                    &error,
                    Some("stat"),
                    Some(file.as_path()),
                ));
            }
        }
    }

    #[cfg(unix)]
    for dir in dirs {
        match std::fs::metadata(dir) {
            Ok(meta) => {
                use std::os::unix::fs::MetadataExt;
                protected_dir_inodes.insert((meta.dev(), meta.ino()));
            }
            Err(error) if is_missing_path_error(&error) => {}
            Err(error) => {
                return Err(MachineOpError::from_io(
                    &error,
                    Some("stat"),
                    Some(dir.as_path()),
                ));
            }
        }
    }

    let watched_dirs = watched_dir_paths
        .into_iter()
        .map(|path| {
            let fingerprint = current_dir_fingerprint(&path);
            WatchedDirState { path, fingerprint }
        })
        .collect();

    let watched_files = watched_file_paths
        .into_iter()
        .map(|path| {
            let fingerprint = current_file_fingerprint(&path);
            WatchedFileState { path, fingerprint }
        })
        .collect();

    #[cfg(windows)]
    let identities = maho_grep::Identities::new(&files);

    Ok(IdentitySnapshot {
        protected_paths,
        #[cfg(windows)]
        protected_paths_lower,
        protected_base_specs,
        #[cfg(unix)]
        protected_inodes,
        #[cfg(unix)]
        protected_dir_inodes,
        #[cfg(windows)]
        identities,
        watched_dirs,
        watched_files,
    })
}

enum AncestorStatus {
    Verified,
    Protected,
    NeedsCanonicalize,
}

pub struct IdentityWalk {
    pub start: PathBuf,
    pub dirs: Vec<PathBuf>,
    pub globs: Vec<String>,
    raw_root: Option<PathBuf>,
    #[cfg(unix)]
    start_id: Option<(u64, u64)>,
    base_names: Vec<PathBuf>,
    snapshot: RwLock<IdentitySnapshot>,
}

impl IdentityWalk {
    pub fn hidden(&self, path: &Path) -> bool {
        self.dirs.iter().any(|dir| inside(dir, path))
    }

    fn refresh_snapshot_if_stale(&self) -> Result<(), MachineOpError> {
        let stale = {
            let guard = self
                .snapshot
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.is_stale()
        };
        if stale {
            self.force_refresh_snapshot()?;
        }
        Ok(())
    }

    fn force_refresh_snapshot(&self) -> Result<(), MachineOpError> {
        let fresh = build_identity_snapshot(&self.dirs, &self.base_names)?;
        let mut guard = self
            .snapshot
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = fresh;
        Ok(())
    }

    fn is_protected_path(&self, path: &Path) -> bool {
        let guard = self
            .snapshot
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.is_protected_path(path)
    }

    fn strip_trailing_separators<'a>(path: Cow<'a, Path>) -> Cow<'a, Path> {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let bytes = path.as_os_str().as_bytes();
            if bytes.len() > 1 && bytes.ends_with(b"/") {
                let trimmed = bytes
                    .iter()
                    .rposition(|&b| b != b'/')
                    .map_or(1, |idx| idx + 1);
                return Cow::Owned(PathBuf::from(std::ffi::OsStr::from_bytes(
                    &bytes[..trimmed],
                )));
            }
        }
        path
    }

    fn rebase_under_start<'a>(&self, path: &'a Path) -> Option<Cow<'a, Path>> {
        if let Ok(rel) = path.strip_prefix(&self.start) {
            if !rel.as_os_str().is_empty() && is_clean_relative(rel) {
                return Some(Self::strip_trailing_separators(Cow::Borrowed(path)));
            }
            return None;
        }
        if let Some(raw_root) = &self.raw_root
            && let Ok(rel) = path.strip_prefix(raw_root)
            && !rel.as_os_str().is_empty()
            && is_clean_relative(rel)
        {
            return Some(Self::strip_trailing_separators(Cow::Owned(
                self.start.join(rel),
            )));
        }
        None
    }

    /// Verify on every call that `self.start` and every directory component between `self.start`
    /// and `parent` (inclusive) is still a real non-symlink directory and not a protected
    /// directory. No ancestor cache is kept, so a parent directory swapped for a symlink mid-walk
    /// is detected immediately.
    fn verify_ancestors(&self, parent: &Path) -> AncestorStatus {
        let Ok(start_meta) = std::fs::symlink_metadata(&self.start) else {
            return AncestorStatus::NeedsCanonicalize;
        };
        if start_meta.file_type().is_symlink() || !start_meta.file_type().is_dir() {
            return AncestorStatus::NeedsCanonicalize;
        }
        #[cfg(unix)]
        {
            let Some(expected_start_id) = self.start_id else {
                return AncestorStatus::NeedsCanonicalize;
            };
            use std::os::unix::fs::MetadataExt;
            if (start_meta.dev(), start_meta.ino()) != expected_start_id {
                return AncestorStatus::NeedsCanonicalize;
            }
        }
        if parent == self.start {
            return AncestorStatus::Verified;
        }

        let mut to_check = Vec::new();
        let mut cursor = parent;
        while cursor != self.start {
            to_check.push(cursor);
            let Some(next) = cursor.parent() else {
                return AncestorStatus::NeedsCanonicalize;
            };
            cursor = next;
        }

        let guard = self
            .snapshot
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for dir in to_check.iter().rev() {
            if self.hidden(dir) {
                return AncestorStatus::Protected;
            }
            let Ok(meta) = std::fs::symlink_metadata(dir) else {
                return AncestorStatus::NeedsCanonicalize;
            };
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return AncestorStatus::NeedsCanonicalize;
            }
            #[cfg(unix)]
            if !guard.protected_dir_inodes.is_empty() {
                use std::os::unix::fs::MetadataExt;
                if guard
                    .protected_dir_inodes
                    .contains(&(meta.dev(), meta.ino()))
                {
                    return AncestorStatus::Protected;
                }
            }
        }
        #[cfg(not(unix))]
        let _ = &guard;

        AncestorStatus::Verified
    }

    fn hides_canonical_with_meta(
        &self,
        canonical: &Path,
        meta: &std::fs::Metadata,
    ) -> Result<bool, MachineOpError> {
        #[cfg(unix)]
        {
            let _ = canonical;
            use std::os::unix::fs::MetadataExt;
            let key = (meta.dev(), meta.ino());
            {
                let guard = self
                    .snapshot
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !guard.protected_inodes.is_empty() && guard.protected_inodes.contains(&key) {
                    return Ok(true);
                }
                if meta.file_type().is_dir()
                    && !guard.protected_dir_inodes.is_empty()
                    && guard.protected_dir_inodes.contains(&key)
                {
                    return Ok(true);
                }
            }
            // A regular file with multiple links could be a hardlink to a rotation variant
            // created within the same filesystem timestamp tick as the snapshot. Re-scan
            // protected directories so coarse mtime granularity cannot hide a new variant.
            if meta.file_type().is_file() && meta.nlink() > 1 {
                self.force_refresh_snapshot()?;
                let guard = self
                    .snapshot
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if guard.protected_inodes.contains(&key) {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        #[cfg(windows)]
        {
            let guard = self
                .snapshot
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match guard.identities.hides(canonical, meta) {
                Ok(hidden) => Ok(hidden),
                Err(error) if is_missing_path_error(&error) => Ok(false),
                Err(error) => Err(MachineOpError::from_io(
                    &error,
                    Some("stat"),
                    Some(canonical),
                )),
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (canonical, meta);
            Ok(false)
        }
    }

    fn check_canonical_object(&self, canonical: &Path) -> Result<bool, MachineOpError> {
        match std::fs::metadata(canonical) {
            Ok(meta) => self.hides_canonical_with_meta(canonical, &meta),
            Err(error) if is_missing_path_error(&error) => Ok(false),
            Err(error) => Err(MachineOpError::from_io(
                &error,
                Some("stat"),
                Some(canonical),
            )),
        }
    }

    fn hides_fast_path(
        &self,
        path: &Path,
    ) -> Result<Option<(bool, Option<std::fs::Metadata>)>, MachineOpError> {
        self.refresh_snapshot_if_stale()?;
        if self.hidden(path) || self.is_protected_path(path) {
            return Ok(Some((true, None)));
        }

        if let Some(candidate) = self.rebase_under_start(path) {
            if candidate.as_ref() != path
                && (self.hidden(&candidate) || self.is_protected_path(&candidate))
            {
                return Ok(Some((true, None)));
            }
            let parent_status = match candidate.parent() {
                Some(parent) => self.verify_ancestors(parent),
                None => AncestorStatus::NeedsCanonicalize,
            };
            match parent_status {
                AncestorStatus::Protected => return Ok(Some((true, None))),
                AncestorStatus::Verified => match std::fs::symlink_metadata(&candidate) {
                    Ok(meta) if !meta.file_type().is_symlink() => {
                        let hidden = self.hides_canonical_with_meta(&candidate, &meta)?;
                        return Ok(Some((hidden, Some(meta))));
                    }
                    Ok(_) => {
                        // Symlink: fall through to canonicalize and check target.
                    }
                    Err(error) if is_missing_path_error(&error) => {
                        // Non-existent entry under verified canonical parent: its canonical path
                        // is `candidate`, which was already checked against dirs and protected_paths.
                        return Ok(Some((false, None)));
                    }
                    Err(_) => {
                        // Fall through to canonicalize so error behavior matches legacy path.
                    }
                },
                AncestorStatus::NeedsCanonicalize => {}
            }
        }
        Ok(None)
    }

    async fn hides_inner(
        &self,
        path: &Path,
    ) -> Result<(bool, Option<std::fs::Metadata>), MachineOpError> {
        if let Some(result) = self.hides_fast_path(path)? {
            return Ok(result);
        }
        let canonical = canonicalize_filesystem_path(path).await?;
        if self.hidden(&canonical) || self.is_protected_path(&canonical) {
            return Ok((true, None));
        }
        Ok((self.check_canonical_object(&canonical)?, None))
    }

    fn hides_inner_sync(
        &self,
        path: &Path,
    ) -> Result<(bool, Option<std::fs::Metadata>), MachineOpError> {
        if let Some(result) = self.hides_fast_path(path)? {
            return Ok(result);
        }
        let canonical = canonicalize_filesystem_path_sync(path)?;
        if self.hidden(&canonical) || self.is_protected_path(&canonical) {
            return Ok((true, None));
        }
        Ok((self.check_canonical_object(&canonical)?, None))
    }

    /// Whether an enumerated entry must not be named: it lies in a protected directory, or it is an identity file, by
    /// name, through a link or as a hard link.
    pub(crate) async fn hides(&self, path: &Path) -> Result<bool, MachineOpError> {
        Ok(self.hides_inner(path).await?.0)
    }

    /// Open a walked non-root regular file for reading and verify the opened descriptor against
    /// this walk's refreshed identity snapshot, preserving TOCTOU safety without re-enumerating
    /// protected directories on unchanged walks. Intended to run on a blocking thread.
    pub(crate) fn open_walked_read_file_sync(
        &self,
        path: &Path,
    ) -> Result<(std::fs::File, std::fs::Metadata), MachineOpError> {
        self.open_walked_read_file_sync_inner(
            path,
            #[cfg(test)]
            None,
        )
    }

    fn open_walked_read_file_sync_inner(
        &self,
        path: &Path,
        #[cfg(test)] before_open: Option<&dyn Fn(&Path)>,
    ) -> Result<(std::fs::File, std::fs::Metadata), MachineOpError> {
        let (hidden, pre_meta) = self.hides_inner_sync(path)?;
        if hidden {
            return Err(refused_identity(path));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
            let pre = match pre_meta {
                Some(meta) => meta,
                None => std::fs::symlink_metadata(path)
                    .map_err(|err| MachineOpError::from_io(&err, Some("lstat"), Some(path)))?,
            };
            if pre.file_type().is_symlink() {
                return Err(refused_identity(path));
            }
            if !pre.file_type().is_file() {
                return Err(MachineOpError::new(
                    OpErrorCode::IoError,
                    format!("{} is not a regular file", path.display()),
                ));
            }
            let pre_id = (pre.dev(), pre.ino());
            {
                let guard = self
                    .snapshot
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if guard.protected_inodes.contains(&pre_id) {
                    return Err(refused_identity(path));
                }
            }

            #[cfg(test)]
            if let Some(hook) = before_open {
                hook(path);
            }

            let mut options = std::fs::OpenOptions::new();
            options
                .read(true)
                .custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOFOLLOW);
            let file = options
                .open(path)
                .map_err(|err| MachineOpError::from_io(&err, Some("open"), Some(path)))?;
            let meta = file
                .metadata()
                .map_err(|err| MachineOpError::from_io(&err, Some("fstat"), Some(path)))?;
            if !meta.is_file() {
                return Err(MachineOpError::new(
                    OpErrorCode::IoError,
                    format!("{} is no longer a regular file", path.display()),
                ));
            }
            let fd_id = (meta.dev(), meta.ino());
            if fd_id != pre_id {
                return Err(refused_identity(path));
            }
            self.refresh_snapshot_if_stale()?;
            let is_protected = {
                let guard = self
                    .snapshot
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.protected_inodes.contains(&fd_id)
            };
            if is_protected {
                return Err(refused_identity(path));
            }
            if meta.nlink() > 1 {
                self.force_refresh_snapshot()?;
                let guard = self
                    .snapshot
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if guard.protected_inodes.contains(&fd_id) {
                    return Err(refused_identity(path));
                }
            }
            Ok((file, meta))
        }
        #[cfg(windows)]
        {
            let _ = pre_meta;
            #[cfg(test)]
            if let Some(hook) = before_open {
                hook(path);
            }
            self.refresh_snapshot_if_stale()?;
            let file = {
                let guard = self
                    .snapshot
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.identities.open(path)
            }
            .map_err(|err| {
                if err
                    .get_ref()
                    .and_then(|inner| inner.downcast_ref::<maho_grep::IdentityRefused>())
                    .is_some()
                {
                    MachineOpError::new(OpErrorCode::PolicyDenied, err.to_string())
                } else {
                    MachineOpError::from_io(&err, Some("open"), Some(path))
                }
            })?;
            let meta = file
                .metadata()
                .map_err(|err| MachineOpError::from_io(&err, Some("fstat"), Some(path)))?;
            Ok((file, meta))
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = pre_meta;
            #[cfg(test)]
            if let Some(hook) = before_open {
                hook(path);
            }
            let file = std::fs::File::open(path)
                .map_err(|err| MachineOpError::from_io(&err, Some("open"), Some(path)))?;
            let meta = file
                .metadata()
                .map_err(|err| MachineOpError::from_io(&err, Some("fstat"), Some(path)))?;
            Ok((file, meta))
        }
    }
}

fn escape_glob(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '\\' | '*' | '?' | '[' | ']' | '{' | '}' | '!') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The protected identity directories as written, canonical, and (on Linux) through every bind mount.
///
/// SAFETY-DIVERGENCE(packages/machine-ops/src/files/identity-walk.ts): upstream protects the whole parent of every
/// identity file, `~/.omo` included, which refuses ls, find and grep in the isolated worktrees below it. That one
/// directory is shared, so only its identity files are hidden, entry by entry ([`IdentityWalk::hides`]); an override
/// that names it changes nothing (docs/divergences.md, IDENTITY-SHARED-HOME).
pub async fn protected_directories() -> Result<Vec<PathBuf>, MachineOpError> {
    let shared = canonicalize_filesystem_path(&shared_home()?).await?;
    let mut originals = Vec::new();
    let mut canonical = Vec::new();
    for dir in identity_directories()? {
        let resolved = canonicalize_filesystem_path(&dir).await?;
        if resolved != shared {
            originals.push(dir);
            canonical.push(resolved);
        }
    }
    let mut dirs = Vec::new();
    for dir in originals.iter().chain(&canonical) {
        push_unique(&mut dirs, dir.clone());
    }
    if cfg!(target_os = "linux") {
        let mountinfo_path = Path::new("/proc/self/mountinfo");
        let mountinfo = tokio::fs::read_to_string(mountinfo_path)
            .await
            .map_err(|error| MachineOpError::from_io(&error, Some("open"), Some(mountinfo_path)))?;
        for alias in mounted_identity_aliases(&canonical, &mountinfo) {
            push_unique(&mut dirs, alias);
        }
    }
    Ok(dirs)
}

pub async fn identity_walk(root: &Path) -> Result<IdentityWalk, MachineOpError> {
    let dirs = protected_directories().await?;
    let start = canonicalize_filesystem_path(root).await?;
    if let Some(denied) = dirs.iter().find(|dir| inside(dir, &start)) {
        return Err(MachineOpError::new(
            OpErrorCode::PolicyDenied,
            format!("{IDENTITY_FILE_REFUSED} {}", denied.display()),
        ));
    }
    let files = identity_files_for_native_search().await?;
    let base_names = identity_base_names()?;
    let loose = files
        .iter()
        .filter(|file| !dirs.iter().any(|dir| inside(dir, file)));
    let globs = dirs
        .iter()
        .chain(loose)
        .filter_map(|dir| dir.strip_prefix(&start).ok())
        .map(|rest| {
            let joined = rest
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            format!("/{}", escape_glob(&joined))
        })
        .collect();

    let resolved_root = normalize_resolve(&std::env::current_dir().unwrap_or_default(), root);
    let raw_root = (resolved_root != start).then_some(resolved_root);

    let dirs_for_snap = dirs.clone();
    let base_names_for_snap = base_names.clone();
    #[cfg(unix)]
    let (snapshot, start_id) = {
        let start_for_id = start.clone();
        tokio::task::spawn_blocking(move || {
            use std::os::unix::fs::MetadataExt;
            let snapshot = build_identity_snapshot(&dirs_for_snap, &base_names_for_snap)?;
            let start_id = std::fs::symlink_metadata(&start_for_id)
                .ok()
                .map(|meta| (meta.dev(), meta.ino()));
            Ok::<_, MachineOpError>((snapshot, start_id))
        })
        .await
        .map_err(|error| MachineOpError::new(OpErrorCode::IoError, error.to_string()))??
    };
    #[cfg(not(unix))]
    let snapshot = tokio::task::spawn_blocking(move || {
        build_identity_snapshot(&dirs_for_snap, &base_names_for_snap)
    })
    .await
    .map_err(|error| MachineOpError::new(OpErrorCode::IoError, error.to_string()))??;

    Ok(IdentityWalk {
        start,
        dirs,
        globs,
        raw_root,
        #[cfg(unix)]
        start_id,
        base_names,
        snapshot: RwLock::new(snapshot),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bind_mount_of_an_identity_directory_is_an_alias() {
        // Given: /home is device 0:42 subtree /home, and /srv/h bind-mounts that filesystem's /home/me
        let mountinfo = "\
22 1 0:42 /home /home rw - ext4 /dev/sda1 rw
40 22 0:42 /home/me /srv/h rw - ext4 /dev/sda1 rw
41 22 0:42 / /mnt/whole rw - ext4 /dev/sda1 rw
42 22 0:43 /home/me /other rw - ext4 /dev/sdb1 rw
43 22 0:42 /home/me/.omo/x /srv/deep\\040dir rw - ext4 /dev/sda1 rw";
        // When
        let aliases = mounted_identity_aliases(&[PathBuf::from("/home/me/.omo")], mountinfo);
        // Then: the same device exposes the root at every mount of an enclosing or enclosed subtree
        assert_eq!(
            aliases,
            vec![
                PathBuf::from("/srv/deep dir"),
                PathBuf::from("/mnt/whole/home/me/.omo"),
                PathBuf::from("/srv/h/.omo"),
            ]
        );
    }

    #[test]
    fn glob_metacharacters_in_an_identity_directory_are_escaped() {
        assert_eq!(escape_glob("a*b/[c]{d}!e?"), r"a\*b/\[c\]\{d\}\!e\?");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn snapshot_hides_matches_legacy_for_symlinks_hardlinks_nested_and_broken_links() {
        use crate::files::identity_access::{is_identity, with_device_identity_directory};

        let temp = tempfile::tempdir().expect("tempdir");
        let root = tokio::fs::canonicalize(temp.path())
            .await
            .expect("canonicalize");
        let search = root.join("search");
        let svc = search.join("nested").join("svc");
        let sub = search.join("sub").join("deep");
        tokio::fs::create_dir_all(&svc).await.expect("mkdir svc");
        tokio::fs::create_dir_all(&sub).await.expect("mkdir sub");

        let id_file = svc.join("device-identity.json");
        let id_bak = svc.join("device-identity.json.bak");
        let svc_note = svc.join("notes.txt");
        let plain = sub.join("plain.txt");
        for (p, body) in [
            (&id_file, "secret\n"),
            (&id_bak, "secret-bak\n"),
            (&svc_note, "inside-protected-dir\n"),
            (&plain, "ordinary\n"),
        ] {
            tokio::fs::write(p, body).await.expect("write fixture");
        }

        // Symlink to protected identity file
        let sym_to_id = sub.join("sym_to_id.txt");
        tokio::fs::symlink(&id_file, &sym_to_id)
            .await
            .expect("symlink to id");

        // Symlink to non-identity file inside protected directory
        let sym_to_svc_note = sub.join("sym_to_svc_note.txt");
        tokio::fs::symlink(&svc_note, &sym_to_svc_note)
            .await
            .expect("symlink to svc note");

        // Symlink to protected directory itself, and a path traversing through it
        let sym_to_svc_dir = search.join("sym_to_svc_dir");
        tokio::fs::symlink(&svc, &sym_to_svc_dir)
            .await
            .expect("symlink to svc dir");
        let via_sym_dir = sym_to_svc_dir.join("notes.txt");

        // Hardlink to protected identity file and its rotation backup
        let hard_to_id = sub.join("hard_to_id.txt");
        std::fs::hard_link(&id_file, &hard_to_id).expect("hardlink to id");
        let hard_to_bak = sub.join("hard_to_bak.txt");
        std::fs::hard_link(&id_bak, &hard_to_bak).expect("hardlink to bak");

        // Broken symlink to non-existent file inside protected directory
        let broken_to_svc = sub.join("broken_to_svc.txt");
        tokio::fs::symlink(svc.join("missing.json"), &broken_to_svc)
            .await
            .expect("broken symlink to svc");

        // Broken symlink to harmless non-existent file
        let broken_harmless = sub.join("broken_harmless.txt");
        tokio::fs::symlink(sub.join("does_not_exist.txt"), &broken_harmless)
            .await
            .expect("broken harmless symlink");

        // Symlink to harmless regular file
        let sym_harmless = sub.join("sym_harmless.txt");
        tokio::fs::symlink(&plain, &sym_harmless)
            .await
            .expect("sym harmless");

        with_device_identity_directory(Some(svc.clone()), async {
            let walk = identity_walk(&search).await.expect("identity_walk");

            let cases = [
                (&plain, false, "plain file"),
                (&sym_harmless, false, "symlink to plain file"),
                (&broken_harmless, false, "broken symlink to harmless path"),
                (&id_file, true, "direct identity file"),
                (&id_bak, true, "rotation backup"),
                (&svc_note, true, "file inside nested protected dir"),
                (&sym_to_id, true, "symlink to identity file"),
                (&sym_to_svc_note, true, "symlink to file in protected dir"),
                (&sym_to_svc_dir, true, "symlink to protected dir"),
                (&via_sym_dir, true, "file via symlinked protected dir"),
                (&hard_to_id, true, "hardlink to identity file"),
                (&hard_to_bak, true, "hardlink to rotation backup"),
                (&broken_to_svc, true, "broken symlink into protected dir"),
            ];

            for (path, expected, label) in cases {
                let actual = walk.hides(path).await.expect("walk.hides");
                let canonical = canonicalize_filesystem_path(path)
                    .await
                    .expect("canonicalize");
                let legacy = walk.hidden(&canonical)
                    || is_identity(&canonical).await.expect("legacy is_identity");
                assert_eq!(
                    actual, expected,
                    "{label}: expected {expected}, got {actual}"
                );
                assert_eq!(
                    actual, legacy,
                    "{label}: snapshot ({actual}) diverged from legacy ({legacy})"
                );
            }
        })
        .await;
    }

    #[tokio::test]
    async fn snapshot_walks_2000_files_and_greps_500_files_preserving_identity_protection() {
        use crate::files::grep::local_grep;
        use crate::files::identity_access::with_device_identity_directory;
        use crate::types::AbortSignal;

        let temp = tempfile::tempdir().expect("tempdir");
        let root = tokio::fs::canonicalize(temp.path())
            .await
            .expect("canonicalize");
        let svc = root.join("svc");
        let tree = root.join("tree");
        std::fs::create_dir_all(&svc).expect("mkdir svc");
        std::fs::create_dir_all(&tree).expect("mkdir tree");

        let id_file = svc.join("device-identity.json");
        std::fs::write(&id_file, "needle_secret_token\n").expect("write identity");

        // Create 2,000 files across 10 subdirectories
        let mut all_files = Vec::with_capacity(2_000);
        for d in 0..10 {
            let sub = tree.join(format!("dir_{d:02}"));
            std::fs::create_dir_all(&sub).expect("mkdir sub");
            for f in 0..200 {
                let p = sub.join(format!("file_{f:03}.txt"));
                std::fs::write(&p, "hello world\n").expect("write file");
                all_files.push(p);
            }
        }
        // Plant a hardlink to the identity file inside the tree
        let hardlink = tree.join("dir_05").join("sneaky_hardlink.txt");
        std::fs::hard_link(&id_file, &hardlink).expect("hardlink");

        // Also build a 500-file grep directory with a planted hardlink containing the needle
        let grep_dir = root.join("grep_500");
        std::fs::create_dir_all(&grep_dir).expect("mkdir grep_500");
        for i in 0..500 {
            let body = if i == 250 {
                "needle_secret_token\n"
            } else {
                "ordinary line\n"
            };
            std::fs::write(grep_dir.join(format!("f_{i:04}.txt")), body).expect("write grep");
        }
        let grep_hardlink = grep_dir.join("alias.txt");
        std::fs::hard_link(&id_file, &grep_hardlink).expect("grep hardlink");

        with_device_identity_directory(Some(svc), async {
            let walk = identity_walk(&tree).await.expect("identity_walk");
            for p in &all_files {
                assert!(!walk.hides(p).await.expect("hides plain"));
            }
            assert!(
                walk.hides(&hardlink).await.expect("hides hardlink"),
                "hardlink to identity file must remain hidden"
            );

            let res = local_grep(
                &grep_dir,
                "needle_secret_token",
                Some(100),
                None,
                &AbortSignal::default(),
            )
            .await
            .expect("local_grep");
            assert_eq!(res.matches.len(), 1);
            assert_eq!(res.matches[0].path, grep_dir.join("f_0250.txt"));
        })
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn snapshot_staleness_1a_atomic_rename_own_path_symlink_and_hardlink() {
        use crate::files::identity_access::{is_identity, with_device_identity_directory};
        use std::os::unix::fs::MetadataExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let root = tokio::fs::canonicalize(temp.path())
            .await
            .expect("canonicalize");
        let svc = root.join("svc");
        let tree = root.join("tree");
        let sub = tree.join("sub");
        std::fs::create_dir_all(&svc).expect("mkdir svc");
        std::fs::create_dir_all(&sub).expect("mkdir sub");

        let id_file = svc.join("device-identity.json");
        std::fs::write(&id_file, "old-secret\n").expect("write old identity");
        let old_ino = std::fs::metadata(&id_file).expect("stat old").ino();

        with_device_identity_directory(Some(svc.clone()), async {
            let walk = identity_walk(&tree).await.expect("identity_walk");

            // Replace identity file via atomic rename (guarantees a new inode).
            let staging = svc.join("rotate.staging");
            std::fs::write(&staging, "new-secret\n").expect("write staging");
            std::fs::rename(&staging, &id_file).expect("atomic rename");
            let new_ino = std::fs::metadata(&id_file).expect("stat new").ino();
            assert_ne!(old_ino, new_ino, "atomic rename must allocate a new inode");

            let sym_new = sub.join("sym_new.txt");
            std::os::unix::fs::symlink(&id_file, &sym_new).expect("symlink new");
            let hard_new = sub.join("hard_new.txt");
            std::fs::hard_link(&id_file, &hard_new).expect("hardlink new");

            for (path, label) in [
                (&id_file, "replaced identity own path"),
                (&sym_new, "symlink to replaced identity"),
                (&hard_new, "hardlink to replaced identity"),
            ] {
                let actual = walk.hides(path).await.expect("walk.hides");
                let canonical = canonicalize_filesystem_path(path)
                    .await
                    .expect("canonicalize");
                let legacy = walk.hidden(&canonical)
                    || is_identity(&canonical).await.expect("legacy is_identity");
                assert!(actual, "{label}: must be hidden");
                assert_eq!(actual, legacy, "{label}: must match legacy");

                let err = walk
                    .open_walked_read_file_sync(path)
                    .expect_err("open_walked_read_file_sync must refuse");
                assert_eq!(err.code, OpErrorCode::PolicyDenied, "{label}: PolicyDenied");
            }
        })
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn snapshot_staleness_1b_new_identity_and_variants_created_after_snapshot() {
        use crate::files::identity_access::{is_identity, with_device_identity_directory};

        let temp = tempfile::tempdir().expect("tempdir");
        let root = tokio::fs::canonicalize(temp.path())
            .await
            .expect("canonicalize");
        let svc = root.join("svc");
        let tree = root.join("tree");
        let sub = tree.join("sub");
        std::fs::create_dir_all(&svc).expect("mkdir svc");
        std::fs::create_dir_all(&sub).expect("mkdir sub");

        with_device_identity_directory(Some(svc.clone()), async {
            // Snapshot taken while svc is empty (no identity file or variants exist yet).
            let walk = identity_walk(&tree).await.expect("identity_walk");

            let created = [
                ("device-identity.json", "new_id"),
                ("device-identity.json.bak", "new_bak"),
                ("device-identity.json.tmp", "new_tmp"),
                ("device-identity.pending", "new_pending"),
            ];

            for (name, tag) in created {
                let target = svc.join(name);
                std::fs::write(&target, format!("secret-{tag}\n")).expect("write new secret");

                let sym = sub.join(format!("sym_{tag}.txt"));
                std::os::unix::fs::symlink(&target, &sym).expect("symlink variant");
                let hard = sub.join(format!("hard_{tag}.txt"));
                std::fs::hard_link(&target, &hard).expect("hardlink variant");

                for (path, kind) in [
                    (&target, "own path"),
                    (&sym, "symlink"),
                    (&hard, "hardlink"),
                ] {
                    let actual = walk.hides(path).await.expect("walk.hides");
                    let canonical = canonicalize_filesystem_path(path)
                        .await
                        .expect("canonicalize");
                    let legacy = walk.hidden(&canonical)
                        || is_identity(&canonical).await.expect("legacy is_identity");
                    assert!(actual, "{name} ({kind}): must be hidden");
                    assert_eq!(actual, legacy, "{name} ({kind}): must match legacy");

                    let err = walk
                        .open_walked_read_file_sync(path)
                        .expect_err("open_walked_read_file_sync must refuse");
                    assert_eq!(
                        err.code,
                        OpErrorCode::PolicyDenied,
                        "{name} ({kind}): PolicyDenied"
                    );
                }
            }

            // A lock file inside the dedicated protected dir is also hidden by directory protection,
            // matching base.
            let lock_file = svc.join("device-identity.json.lock");
            std::fs::write(&lock_file, "lock\n").expect("write lock");
            let sym_lock = sub.join("sym_lock.txt");
            std::os::unix::fs::symlink(&lock_file, &sym_lock).expect("symlink lock");
            for path in [&lock_file, &sym_lock] {
                let actual = walk.hides(path).await.expect("walk.hides lock");
                let canonical = canonicalize_filesystem_path(path)
                    .await
                    .expect("canonicalize lock");
                let legacy =
                    walk.hidden(&canonical) || is_identity(&canonical).await.expect("legacy lock");
                assert_eq!(actual, legacy);
                assert!(actual);
            }
        })
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn snapshot_staleness_1c_parent_dir_swapped_for_symlink_after_first_lookup() {
        use crate::files::identity_access::{is_identity, with_device_identity_directory};

        let temp = tempfile::tempdir().expect("tempdir");
        let root = tokio::fs::canonicalize(temp.path())
            .await
            .expect("canonicalize");
        let svc = root.join("svc");
        let tree = root.join("tree");
        let sub = tree.join("sub");
        std::fs::create_dir_all(&svc).expect("mkdir svc");
        std::fs::create_dir_all(&sub).expect("mkdir sub");

        let svc_note = svc.join("notes.txt");
        std::fs::write(&svc_note, "protected-dir-note\n").expect("write svc_note");
        let plain_a = sub.join("a.txt");
        std::fs::write(&plain_a, "ordinary\n").expect("write a.txt");

        with_device_identity_directory(Some(svc.clone()), async {
            let walk = identity_walk(&tree).await.expect("identity_walk");

            // First lookup under tree/sub succeeds while sub is a real directory.
            assert!(!walk.hides(&plain_a).await.expect("hides a.txt"));

            // Swap tree/sub for a symlink pointing to the protected svc directory.
            let sub_old = root.join("sub_old");
            std::fs::rename(&sub, &sub_old).expect("rename sub");
            std::os::unix::fs::symlink(&svc, &sub).expect("symlink sub -> svc");

            let swapped_note = sub.join("notes.txt");
            let actual = walk.hides(&swapped_note).await.expect("hides swapped_note");
            let canonical = canonicalize_filesystem_path(&swapped_note)
                .await
                .expect("canonicalize swapped_note");
            let legacy = walk.hidden(&canonical)
                || is_identity(&canonical).await.expect("legacy swapped_note");
            assert!(actual, "file under swapped parent symlink must be hidden");
            assert_eq!(actual, legacy, "must match legacy");

            let err = walk
                .open_walked_read_file_sync(&swapped_note)
                .expect_err("open_walked_read_file_sync must refuse swapped parent");
            assert_eq!(err.code, OpErrorCode::PolicyDenied);
        })
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn open_walked_read_file_handles_fifo_socket_and_device_without_blocking() {
        use crate::files::identity_access::with_device_identity_directory;
        use std::os::unix::net::UnixListener;

        let temp = tempfile::tempdir().expect("tempdir");
        let root = tokio::fs::canonicalize(temp.path())
            .await
            .expect("canonicalize");
        let svc = root.join("svc");
        let tree = root.join("tree");
        std::fs::create_dir_all(&svc).expect("mkdir svc");
        std::fs::create_dir_all(&tree).expect("mkdir tree");

        let fifo_path = tree.join("no_writer.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .expect("mkfifo");
        assert!(status.success(), "mkfifo failed");

        let sock_path = tree.join("test.sock");
        let _listener = UnixListener::bind(&sock_path).expect("bind unix socket");

        let dev_null = PathBuf::from("/dev/null");

        // File that will be swapped for a FIFO between lstat and open (proving O_NONBLOCK).
        let toctou_target = tree.join("swapped_to_fifo.txt");
        std::fs::write(&toctou_target, "initial\n").expect("write toctou_target");

        with_device_identity_directory(Some(svc), async {
            let walk = identity_walk(&tree).await.expect("identity_walk");

            // Outside protected dirs, hides() returns false without blocking (matches base).
            assert!(!walk.hides(&fifo_path).await.expect("hides fifo"));
            assert!(!walk.hides(&sock_path).await.expect("hides sock"));
            assert!(!walk.hides(&dev_null).await.expect("hides /dev/null"));

            // open_walked_read_file_sync refuses non-regular entries immediately as IoError.
            for special in [&fifo_path, &sock_path, &dev_null] {
                let err = walk
                    .open_walked_read_file_sync(special)
                    .expect_err("non-regular file must not be opened");
                assert_eq!(err.code, OpErrorCode::IoError, "{}", special.display());
            }

            // Swap regular file -> FIFO with NO writer right between lstat and open.
            let err = walk
                .open_walked_read_file_sync_inner(
                    &toctou_target,
                    Some(&|path: &Path| {
                        std::fs::remove_file(path).expect("remove regular file");
                        let st = std::process::Command::new("mkfifo")
                            .arg(path)
                            .status()
                            .expect("mkfifo swap");
                        assert!(st.success(), "mkfifo swap failed");
                    }),
                )
                .expect_err("FIFO swapped in before open must be refused without blocking");
            assert_eq!(err.code, OpErrorCode::IoError);
        })
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn snapshot_fails_closed_when_protected_dir_loses_permissions_mid_walk() {
        use crate::files::identity_access::{is_identity, with_device_identity_directory};
        use std::os::unix::fs::PermissionsExt;

        struct RestoreMode(PathBuf);
        impl Drop for RestoreMode {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
            }
        }

        let temp = tempfile::tempdir().expect("tempdir");
        let root = tokio::fs::canonicalize(temp.path())
            .await
            .expect("canonicalize");
        let svc = root.join("svc");
        let tree = root.join("tree");
        std::fs::create_dir_all(&svc).expect("mkdir svc");
        std::fs::create_dir_all(&tree).expect("mkdir tree");
        let _restore = RestoreMode(svc.clone());

        let id_file = svc.join("device-identity.json");
        let id_bak = svc.join("device-identity.json.bak");
        std::fs::write(&id_file, "secret-main\n").expect("write id");
        std::fs::write(&id_bak, "secret-bak\n").expect("write bak");

        let alias_main = tree.join("alias_main.txt");
        let alias_bak = tree.join("alias_bak.txt");
        std::fs::hard_link(&id_file, &alias_main).expect("hardlink main");
        std::fs::hard_link(&id_bak, &alias_bak).expect("hardlink bak");

        with_device_identity_directory(Some(svc.clone()), async {
            let walk = identity_walk(&tree).await.expect("identity_walk");
            assert!(walk.hides(&alias_main).await.expect("initially hidden"));
            assert!(walk.hides(&alias_bak).await.expect("bak initially hidden"));

            // Skip permission-denial assertions if running as root (CAP_DAC_OVERRIDE).
            std::fs::set_permissions(&svc, std::fs::Permissions::from_mode(0o100))
                .expect("chmod 0100");
            if is_identity(&alias_bak).await.is_err() {
                let err = walk
                    .hides(&alias_bak)
                    .await
                    .expect_err("hides must fail closed on EACCES scandir");
                assert_eq!(err.code, OpErrorCode::PermissionDenied);
                let open_err = walk
                    .open_walked_read_file_sync(&alias_bak)
                    .expect_err("open must fail closed on EACCES scandir");
                assert_eq!(open_err.code, OpErrorCode::PermissionDenied);
            }

            std::fs::set_permissions(&svc, std::fs::Permissions::from_mode(0o000))
                .expect("chmod 0000");
            if is_identity(&alias_main).await.is_err() {
                let err = walk
                    .hides(&alias_main)
                    .await
                    .expect_err("hides must fail closed on EACCES stat");
                assert_eq!(err.code, OpErrorCode::PermissionDenied);
                let open_err = walk
                    .open_walked_read_file_sync(&alias_main)
                    .expect_err("open must fail closed on EACCES stat");
                assert_eq!(open_err.code, OpErrorCode::PermissionDenied);
            }
        })
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn snapshot_hides_trailing_slash_symlink_to_protected_subdir_and_broken_identity_link() {
        use crate::files::identity_access::{is_identity, with_device_identity_directory};

        let temp = tempfile::tempdir().expect("tempdir");
        let root = tokio::fs::canonicalize(temp.path())
            .await
            .expect("canonicalize");
        let svc = root.join("svc");
        let svc_sub = svc.join("nested_sub");
        let tree = root.join("tree");
        std::fs::create_dir_all(&svc_sub).expect("mkdir svc_sub");
        std::fs::create_dir_all(&tree).expect("mkdir tree");
        std::fs::write(svc_sub.join("secret.txt"), "top-secret\n").expect("write secret");

        // Symlink to a subdirectory inside a protected directory, queried with a trailing slash.
        let sym_sub = tree.join("sym_to_sub");
        std::os::unix::fs::symlink(&svc_sub, &sym_sub).expect("symlink to subdir");
        let sym_sub_trailing = sym_sub.join("");

        // Broken symlink identity file pointing to a future path inside the walked tree.
        let future_target = tree.join("future_target.txt");
        std::os::unix::fs::symlink(&future_target, svc.join("device-identity.json"))
            .expect("broken identity symlink");

        with_device_identity_directory(Some(svc), async {
            let walk = identity_walk(&tree).await.expect("identity_walk");

            let actual_sub = walk.hides(&sym_sub_trailing).await.expect("hides trailing");
            let canon_sub = canonicalize_filesystem_path(&sym_sub_trailing)
                .await
                .expect("canonicalize trailing");
            let legacy_sub =
                walk.hidden(&canon_sub) || is_identity(&canon_sub).await.expect("legacy trailing");
            assert!(
                actual_sub,
                "trailing-slash symlink to protected subdir must be hidden"
            );
            assert_eq!(actual_sub, legacy_sub);

            let actual_future = walk.hides(&future_target).await.expect("hides future");
            let canon_future = canonicalize_filesystem_path(&future_target)
                .await
                .expect("canonicalize future");
            let legacy_future = walk.hidden(&canon_future)
                || is_identity(&canon_future).await.expect("legacy future");
            assert!(
                actual_future,
                "target of broken identity symlink must be hidden"
            );
            assert_eq!(actual_future, legacy_future);
        })
        .await;
    }

    #[test]
    #[ignore]
    fn bench_identity_walk_and_grep() {
        use crate::files::grep::local_grep;
        use crate::files::identity_access::with_device_identity_directory;
        use crate::types::AbortSignal;
        use std::time::Instant;

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("runtime");

        rt.block_on(async {
            let temp = tempfile::tempdir().expect("tempdir");
            let root = tokio::fs::canonicalize(temp.path())
                .await
                .expect("canonicalize");
            let svc = root.join("svc");
            std::fs::create_dir_all(&svc).expect("mkdir svc");
            std::fs::write(svc.join("device-identity.json"), "{\"id\":\"secret\"}\n")
                .expect("write identity");
            std::fs::write(svc.join("device-identity.json.bak"), "{\"id\":\"bak\"}\n")
                .expect("write backup");

            let tree = root.join("tree");
            let mut all_paths = Vec::with_capacity(10_000);
            for dir_idx in 0..20 {
                let sub = tree.join(format!("sub_{dir_idx:02}"));
                std::fs::create_dir_all(&sub).expect("mkdir sub");
                for file_idx in 0..500 {
                    let p = sub.join(format!("file_{file_idx:03}.txt"));
                    std::fs::write(&p, "alpha beta gamma\nline two content\n").expect("write file");
                    all_paths.push(p);
                }
            }

            let grep_500 = root.join("grep_500");
            std::fs::create_dir_all(&grep_500).expect("mkdir grep_500");
            for i in 0..500 {
                let content = if i == 499 {
                    "target_needle_hit\n"
                } else {
                    "ordinary content line\n"
                };
                std::fs::write(grep_500.join(format!("f_{i:04}.txt")), content)
                    .expect("write grep_500");
            }

            let grep_2000 = root.join("grep_2000");
            for d in 0..10 {
                let sub = grep_2000.join(format!("d_{d:02}"));
                std::fs::create_dir_all(&sub).expect("mkdir grep_2000 sub");
                for i in 0..200 {
                    let content = if d == 9 && i == 199 {
                        "target_needle_hit\n"
                    } else {
                        "ordinary content line\n"
                    };
                    std::fs::write(sub.join(format!("f_{i:03}.txt")), content)
                        .expect("write grep_2000");
                }
            }

            with_device_identity_directory(Some(svc), async {
                for &n in &[500usize, 2_000, 10_000] {
                    let slice = &all_paths[..n];
                    let t0 = Instant::now();
                    let walk = identity_walk(&tree).await.expect("identity_walk");
                    for p in slice {
                        assert!(!walk.hides(p).await.expect("hides"));
                    }
                    let elapsed = t0.elapsed();
                    println!(
                        "BENCH hides_{n}: {:.2} ms ({:.2} us/file)",
                        elapsed.as_secs_f64() * 1000.0,
                        elapsed.as_secs_f64() * 1_000_000.0 / n as f64
                    );
                }

                for (label, dir, expected_files) in [
                    ("grep_500", &grep_500, 500usize),
                    ("grep_2000", &grep_2000, 2_000),
                ] {
                    let t0 = Instant::now();
                    let res = local_grep(
                        dir,
                        "target_needle_hit",
                        Some(100),
                        None,
                        &AbortSignal::default(),
                    )
                    .await
                    .expect("local_grep");
                    let elapsed = t0.elapsed();
                    assert_eq!(res.matches.len(), 1);
                    println!(
                        "BENCH {label}: {:.2} ms ({:.2} us/file)",
                        elapsed.as_secs_f64() * 1000.0,
                        elapsed.as_secs_f64() * 1_000_000.0 / expected_files as f64
                    );
                }
            })
            .await;
        });
    }
}
