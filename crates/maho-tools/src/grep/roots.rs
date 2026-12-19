use crate::{
    definition::ToolError, filesystem_policy::*, fs_error_code::tool_error_from_machine,
    machine::ToolMachine,
};
use maho_machine_ops::{EntryType, OpErrorCode, StatRequest};
#[cfg(unix)]
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Path probe through the shared operation layer; the search engine itself stays in this tool. The probe ignores
/// abort, as the plain stat it replaces did: the engine observes the signal.
async fn path_stat(machine: &ToolMachine, path: &Path) -> Result<Option<bool>, ToolError> {
    let ctx = machine.context(None, None);
    match machine
        .ops()
        .files()
        .stat(
            StatRequest {
                path: path.to_string_lossy().into_owned(),
                access: None,
            },
            &ctx,
        )
        .await
    {
        Ok(info) => Ok(Some(info.entry_type == EntryType::File)),
        Err(err) if err.code == OpErrorCode::NotFound => Ok(None),
        Err(err) => Err(tool_error_from_machine(err)),
    }
}
pub struct GrepRoots {
    pub paths: Vec<String>,
    pub missing_paths: Vec<String>,
    pub line_start: Option<u32>,
    pub line_end: Option<u32>,
    pub single_file: bool,
}

/// Resolves requested paths and `<file>:L1-L2` selectors, applying the filesystem policy before any search.
pub async fn resolve_grep_roots(
    machine: &ToolMachine,
    requested: &[String],
    cwd: &Path,
    policy: Option<&FilesystemPolicyChecker>,
) -> Result<GrepRoots, ToolError> {
    // senpi#7528 (identity-read.ts): a grep root that is, aliases or lies inside a protected identity is refused
    // before the engine opens anything.
    for raw in requested {
        let root = crate::path_utils::resolve_to_cwd(raw, cwd);
        maho_machine_ops::check_identity_access(&root, None)
            .await
            .map_err(crate::fs_error_code::tool_error_from_machine)?;
        if tokio::fs::metadata(&root).await.is_ok_and(|m| m.is_dir()) {
            maho_machine_ops::identity_walk(&root)
                .await
                .map_err(crate::fs_error_code::tool_error_from_machine)?;
        }
    }
    let mut paths = Vec::new();
    let mut missing = Vec::new();
    let mut single_file = false;
    let mut line_start = None;
    let mut line_end = None;
    for raw in requested {
        let mut path = crate::path_utils::resolve_to_cwd(raw, cwd);
        let mut info = path_stat(machine, &path).await?;
        if info.is_none()
            && let Some((prefix, range)) = path.to_string_lossy().rsplit_once(":L")
            && let Some((start, end)) = range.split_once('-')
            && let (Ok(start), Ok(end)) = (
                start.parse::<u32>(),
                end.trim_start_matches('L').parse::<u32>(),
            )
            && path_stat(machine, Path::new(prefix)).await? == Some(true)
        {
            if requested.len() != 1 || start == 0 || end < start {
                return Err(ToolError::Message("Invalid line selector".into()));
            }
            let selected = PathBuf::from(prefix);
            line_start = Some(start);
            line_end = Some(end);
            info = Some(true);
            path = selected;
        }
        check_filesystem_policy(policy, &path, FilesystemOperation::Enumerate, "grep").await?;
        match info {
            Some(is_file) => {
                single_file = is_file;
                paths.push(path.to_string_lossy().into_owned());
            }
            None => missing.push(path.to_string_lossy().into_owned()),
        }
    }
    if paths.is_empty() {
        return Err(ToolError::Message(format!(
            "Path not found: {}",
            missing.join(", ")
        )));
    }
    single_file &= paths.len() == 1;
    Ok(GrepRoots {
        paths,
        missing_paths: missing,
        line_start,
        line_end,
        single_file,
    })
}

/// The protected identities a recursive grep must neither walk into nor read (senpi#7528): the identity directories,
/// with their canonical and bind-mount aliases, and the identity files with their rotation siblings.
pub(crate) struct IdentityGuard {
    pub dirs: Vec<PathBuf>,
    pub files: Vec<PathBuf>,
    /// Device and inode of every identity file that exists, read once: a candidate is compared with these instead of
    /// stat-ing each identity per candidate.
    #[cfg(unix)]
    objects: HashSet<(u64, u64)>,
    /// Every identity file that exists, opened once and held open for the search. std reports no volume serial number
    /// or file index on stable Windows, so a candidate is compared with these as a `same_file` handle.
    #[cfg(windows)]
    objects: Vec<IdentityObject>,
}

/// An identity file held open for its identity alone, with its size: a hard link is the same size, which spares the
/// open of every candidate of another size.
#[cfg(windows)]
struct IdentityObject {
    len: u64,
    handle: same_file::Handle,
}

#[cfg(windows)]
impl IdentityObject {
    /// `None` for a file that is not there, as most identity names are not. No access rights are requested, so a file
    /// another process holds open cannot refuse the open.
    async fn open(path: &Path) -> Option<Self> {
        let file = tokio::fs::OpenOptions::new()
            .access_mode(0)
            .open(path)
            .await
            .ok()?
            .into_std()
            .await;
        let len = file.metadata().ok()?.len();
        let handle = same_file::Handle::from_file(file).ok()?;
        Some(Self { len, handle })
    }
}

/// The handle a path opens to, with no access rights requested, so a file another process holds open cannot refuse the
/// open.
#[cfg(windows)]
fn open_handle(path: &Path) -> std::io::Result<same_file::Handle> {
    use std::os::windows::fs::OpenOptionsExt;
    same_file::Handle::from_file(std::fs::OpenOptions::new().access_mode(0).open(path)?)
}

impl IdentityGuard {
    pub async fn load() -> Result<Self, super::engine::GrepEngineError> {
        let unavailable = |error: maho_machine_ops::MachineOpError| {
            super::engine::GrepEngineError::EngineUnavailable(error.message)
        };
        let dirs = maho_machine_ops::protected_directories()
            .await
            .map_err(unavailable)?;
        let files = maho_machine_ops::identity_files_for_native_search()
            .await
            .map_err(unavailable)?;
        #[cfg(unix)]
        let objects = {
            use std::os::unix::fs::MetadataExt;
            let mut objects = HashSet::new();
            for file in &files {
                if let Ok(info) = tokio::fs::metadata(file).await {
                    objects.insert((info.dev(), info.ino()));
                }
            }
            objects
        };
        #[cfg(windows)]
        let objects = {
            let mut objects = Vec::new();
            for file in &files {
                if let Some(object) = IdentityObject::open(file).await {
                    objects.push(object);
                }
            }
            objects
        };
        Ok(Self {
            dirs,
            files,
            #[cfg(any(unix, windows))]
            objects,
        })
    }

    fn strings(paths: &[PathBuf]) -> Vec<String> {
        paths
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect()
    }

    pub fn dir_strings(&self) -> Vec<String> {
        Self::strings(&self.dirs)
    }

    pub fn file_strings(&self) -> Vec<String> {
        Self::strings(&self.files)
    }

    /// Whether a canonical candidate, whose metadata is `info`, lies in an identity directory or is an identity file, by
    /// name or by the object it names (a hard link need not resemble the identity): its device and inode on Unix, the
    /// handle it opens to on Windows. Unix does no I/O; Windows opens only a candidate of an identity's size.
    pub fn hides(&self, canonical: &Path, info: &std::fs::Metadata) -> std::io::Result<bool> {
        if self.dirs.iter().any(|dir| canonical.starts_with(dir))
            || self.files.iter().any(|f| f == canonical)
        {
            return Ok(true);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Ok(self.objects.contains(&(info.dev(), info.ino())))
        }
        #[cfg(windows)]
        {
            if !info.is_file() || !self.objects.iter().any(|object| object.len == info.len()) {
                return Ok(false);
            }
            match open_handle(canonical) {
                Ok(candidate) => Ok(self.objects.iter().any(|object| object.handle == candidate)),
                Err(error) if maho_machine_ops::is_missing_path_error(&error) => Ok(false),
                Err(error) => Err(error),
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = info;
            Ok(false)
        }
    }
}
