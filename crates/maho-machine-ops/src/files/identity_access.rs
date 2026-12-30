//! Port of `packages/machine-ops/src/files/identity-access.ts` (senpi#7528).

use crate::errors::{MachineOpError, OpErrorCode};
use crate::files::bounded_realpath::is_missing_path_error;
use crate::files::filesystem_answer::{
    FILESYSTEM_ANSWER_DEADLINE_MS, filesystem_answer, open_answered_ms,
};
use crate::policy::filesystem::canonicalize_filesystem_path;
use crate::policy::gate::normalize_resolve;
use crate::types::AbortSignal;
use regex::Regex;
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

#[cfg(test)]
tokio::task_local! {
    static TEST_HOME: Option<PathBuf>;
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

pub(crate) fn identity_base_names() -> Result<Vec<PathBuf>, MachineOpError> {
    Ok(unique(names()?))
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

pub(crate) fn is_identity_variant(name: &str, base: &str) -> bool {
    variant(name, base)
}

fn variant(name: &str, base: &str) -> bool {
    let device = base == "device-identity.json";
    let stem = if device {
        "device-identity"
    } else {
        "identity"
    };
    if device && name == "device-identity.pending" {
        return true;
    }
    let suffix = name
        .strip_prefix(base)
        .and_then(|rest| rest.strip_prefix('.'))
        .or_else(|| {
            name.strip_prefix(stem)
                .and_then(|rest| rest.strip_prefix('.'))
        })
        .unwrap_or("");
    ROTATION_SUFFIX.is_match(suffix)
        || NUMBERED_TMP_SUFFIX.is_match(suffix)
        || NUMBERED_DOT_TMP_SUFFIX.is_match(suffix)
        || name == format!("{base}~")
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

async fn read_dir_names(dir: &Path) -> std::io::Result<Vec<String>> {
    let mut entries = tokio::fs::read_dir(dir).await?;
    let mut names = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    Ok(names)
}

async fn protected_names(
    target: &Path,
    include_rotations: bool,
) -> Result<Vec<PathBuf>, MachineOpError> {
    let requested = file_name(target);
    let mut out = Vec::new();
    for base in unique(names()?) {
        let dir = base.parent().map(Path::to_path_buf).unwrap_or_default();
        let name = file_name(&base);
        out.push(base);
        if name == "device-identity.json" {
            out.push(dir.join("device-identity.pending"));
        }
        if variant(&requested, &name) {
            out.push(dir.join(&requested));
        }
        if !include_rotations {
            continue;
        }
        // A hard link need not resemble the identity at all. Enroll existing rotation
        // siblings by directory entry, without opening an identity or reading its contents.
        let entries = match read_dir_names(&dir).await {
            Ok(entries) => entries,
            Err(error) if is_missing_path_error(&error) => continue,
            Err(error) => {
                return Err(MachineOpError::from_io(
                    &error,
                    Some("scandir"),
                    Some(dir.as_path()),
                ));
            }
        };
        for entry in entries {
            if entry != requested && variant(&entry, &name) {
                out.push(dir.join(entry));
            }
        }
    }
    Ok(out)
}

/// Every protected identity file and its existing rotation siblings, for a search engine that walks on its own: each as
/// written and by its canonical directory, the spelling a walk meets when the home is reached through a link.
pub async fn identity_files_for_native_search() -> Result<Vec<PathBuf>, MachineOpError> {
    let mut files = protected_names(Path::new(""), true).await?;
    for index in 0..files.len() {
        if let (Some(dir), Some(name)) = (files[index].parent(), files[index].file_name()) {
            let canonical = canonicalize_filesystem_path(dir).await?.join(name);
            files.push(canonical);
        }
    }
    Ok(unique(files))
}

async fn metadata(path: &Path) -> Result<Option<std::fs::Metadata>, MachineOpError> {
    match filesystem_answer(tokio::fs::metadata(path), "stat", path, None).await {
        Ok(info) => Ok(Some(info)),
        Err(error) if error.code == OpErrorCode::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Whether `name` is the very file `canonical` names, `info` being its metadata. The lookup runs on the blocking pool
/// and is bounded by the filesystem answer deadline, like the metadata lookups around it, so a stalled share cannot hold
/// the caller; a `name` that is gone is not the file.
async fn is_same_object(
    canonical: &Path,
    info: &std::fs::Metadata,
    name: &Path,
) -> Result<bool, MachineOpError> {
    let (canonical, info, probe) = (canonical.to_path_buf(), info.clone(), name.to_path_buf());
    let lookup = async move {
        tokio::task::spawn_blocking(move || maho_grep::same_object(&canonical, &info, &probe))
            .await
            .unwrap_or_else(|join_error| Err(std::io::Error::other(join_error)))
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

pub(crate) fn refused_identity(name: &Path) -> MachineOpError {
    refused(name)
}

fn refused(name: &Path) -> MachineOpError {
    MachineOpError::new(
        OpErrorCode::PolicyDenied,
        format!("{IDENTITY_FILE_REFUSED} {}", name.display()),
    )
}

/// Metadata only. Volume semantics, not the platform name, determine case and aliases.
pub async fn check_identity_access(
    path: &Path,
    opened: Option<&std::fs::Metadata>,
) -> Result<(), MachineOpError> {
    check_canonical_identity(&canonicalize_filesystem_path(path).await?, opened).await
}

/// Whether `canonical`, an entry met while enumerating a directory, is a protected identity file, by any of its names.
#[cfg(all(test, unix))]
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
    let looked_up;
    let info = match opened {
        Some(info) => Some(info),
        None => {
            looked_up = metadata(canonical).await?;
            looked_up.as_ref()
        }
    };
    for name in protected_names(canonical, info.is_some()).await? {
        if resolve(&name) == canonical
            || (info.is_none() && canonicalize_filesystem_path(&name).await? == canonical)
        {
            return Err(refused(&name));
        }
        if let Some(info) = info
            && is_same_object(canonical, info, &name).await?
        {
            return Err(refused(&name));
        }
    }
    Ok(())
}

/// Never open with truncation: the descriptor must be authorized before even a destructive write. The open is
/// bounded by the filesystem answer deadline (senpi#6736).
pub async fn open_tool_file(
    path: &Path,
    options: &tokio::fs::OpenOptions,
    signal: Option<&AbortSignal>,
) -> Result<tokio::fs::File, MachineOpError> {
    open_tool_file_ms(path, options, signal, FILESYSTEM_ANSWER_DEADLINE_MS).await
}

/// [`open_tool_file`] with an explicit answer deadline for the open.
pub async fn open_tool_file_ms(
    path: &Path,
    options: &tokio::fs::OpenOptions,
    signal: Option<&AbortSignal>,
    deadline_ms: u64,
) -> Result<tokio::fs::File, MachineOpError> {
    check_identity_access(path, None).await?;
    // A refused handle is dropped, which closes it.
    let handle = open_answered_ms(path, options, signal, deadline_ms).await?;
    let info = handle
        .metadata()
        .await
        .map_err(|error| MachineOpError::from_io(&error, Some("fstat"), Some(path)))?;
    check_identity_access(path, Some(&info)).await?;
    Ok(handle)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let mut read = tokio::fs::OpenOptions::new();
        read.read(true);

        TEST_HOME
            .scope(None, async {
                let refusals = [
                    open_tool_file(&file, &read, None).await.err(),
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
                open_tool_file(&file, &read, None)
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
        tokio::fs::write(&identity, "{}\n")
            .await
            .expect("write identity");
        let alias = root.join("alias.txt");
        std::fs::hard_link(&identity, &alias).expect("hard link");
        // The same size as the identity, but another file.
        let look_alike = root.join("look-alike.txt");
        tokio::fs::write(&look_alike, "{}\n")
            .await
            .expect("write look-alike");

        with_device_identity_directory(Some(service), async {
            let error = check_identity_access(&alias, None)
                .await
                .expect_err("a hard link to an identity is refused");
            assert_eq!(error.code, OpErrorCode::PolicyDenied);
            assert!(
                error.message.starts_with(IDENTITY_FILE_REFUSED),
                "{}",
                error.message
            );
            check_identity_access(&look_alike, None)
                .await
                .expect("a file of the same size is not an identity");
        })
        .await;
    }
}
