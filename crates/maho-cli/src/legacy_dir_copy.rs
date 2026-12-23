//! Port of senpi `legacy-dir-copy.ts`.
use std::{
    fs, io,
    path::{Path, PathBuf},
};

pub fn is_regenerable_entry(name: &str) -> bool {
    matches!(name, "cache" | "logs" | "tmp" | "migrations-state.json") || name.ends_with(".log")
}

pub fn paths_point_to_same_location(left: &Path, right: &Path) -> io::Result<bool> {
    match (fs::canonicalize(left), fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => Ok(left == right),
        (Err(error), _) | (_, Err(error)) if missing(&error) => Ok(false),
        (Err(error), _) | (_, Err(error)) => Err(error),
    }
}

fn missing(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

fn canonical_path(path: &Path) -> io::Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    let absolute = normalized;
    match fs::canonicalize(&absolute) {
        Ok(path) => Ok(path),
        Err(error) if missing(&error) => match (absolute.parent(), absolute.file_name()) {
            (Some(parent), Some(name)) => Ok(canonical_path(parent)?.join(name)),
            _ => Ok(absolute),
        },
        Err(error) => Err(error),
    }
}

pub fn is_within_or_same_path(child: &Path, parent: &Path) -> io::Result<bool> {
    Ok(canonical_path(child)?.starts_with(canonical_path(parent)?))
}

/// Creates the link `(original, link)` of the kind the source link had.
type MakeLink = fn(&Path, &Path, fs::FileType) -> io::Result<()>;

#[cfg(unix)]
fn create_link(original: &Path, link: &Path, _kind: fs::FileType) -> io::Result<()> {
    std::os::unix::fs::symlink(original, link)
}

#[cfg(windows)]
fn create_link(original: &Path, link: &Path, kind: fs::FileType) -> io::Result<()> {
    use std::os::windows::fs::FileTypeExt;
    if kind.is_symlink_dir() {
        std::os::windows::fs::symlink_dir(original, link)
    } else {
        std::os::windows::fs::symlink_file(original, link)
    }
}

/// Windows creates symlinks only with Developer Mode or administrator rights.
fn is_missing_symlink_right(error: &io::Error) -> bool {
    const ERROR_PRIVILEGE_NOT_HELD: i32 = 1314;
    error.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD)
}

struct EntryCopy<'a> {
    root: &'a Path,
    make_link: MakeLink,
    /// The source directories between `root` and the entry being copied.
    open_directories: Vec<PathBuf>,
}

impl EntryCopy<'_> {
    /// Whether `target` was created.
    fn copy(&mut self, source: &Path, target: &Path) -> io::Result<bool> {
        if fs::symlink_metadata(target).is_ok() {
            return Ok(false);
        }
        let metadata = fs::symlink_metadata(source)?;
        if metadata.is_symlink() {
            let link = fs::read_link(source)?;
            // cpSync defaults to verbatimSymlinks:false: resolve a relative link against its source.
            let link = if link.is_absolute() {
                link
            } else {
                std::path::absolute(source.parent().unwrap_or(Path::new(".")).join(link))?
            };
            match (self.make_link)(&link, target, metadata.file_type()) {
                Err(error) if is_missing_symlink_right(&error) => {
                    return self.copy_link_contents(source, target);
                }
                result => result?,
            }
        } else if metadata.is_dir() {
            fs::create_dir(target)?;
            self.open_directories.push(source.to_owned());
            for entry in fs::read_dir(source)? {
                let entry = entry?;
                self.copy(&entry.path(), &target.join(entry.file_name()))?;
            }
            self.open_directories.pop();
            fs::set_permissions(target, metadata.permissions())?;
        } else {
            let mut input = fs::File::open(source)?;
            let mut output = match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(target)
            {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
                Err(error) => return Err(error),
            };
            io::copy(&mut input, &mut output)?;
            output.set_times(
                fs::FileTimes::new()
                    .set_accessed(metadata.accessed()?)
                    .set_modified(metadata.modified()?),
            )?;
            output.set_permissions(metadata.permissions())?;
        }
        Ok(true)
    }

    /// Copies what the link `source` points to. A link that leaves `root`, dangles or leads back to a
    /// directory being copied is skipped with a warning.
    ///
    /// SAFETY-DIVERGENCE(senpi legacy-dir-copy.ts): upstream stops at the first link Windows refuses to create;
    /// mhc copies its contents or leaves it out and goes on.
    fn copy_link_contents(&mut self, source: &Path, target: &Path) -> io::Result<bool> {
        let root = fs::canonicalize(self.root)?;
        let open_directories = self
            .open_directories
            .iter()
            .map(fs::canonicalize)
            .collect::<io::Result<Vec<_>>>()?;
        match fs::canonicalize(source) {
            Ok(resolved)
                if resolved != root
                    && resolved.starts_with(&root)
                    && !open_directories
                        .iter()
                        .any(|directory| directory.starts_with(&resolved)) =>
            {
                self.copy(&resolved, target)
            }
            _ => {
                eprintln!(
                    "Skipped link {}: Windows does not allow creating it (enable Developer Mode)",
                    source.display()
                );
                Ok(false)
            }
        }
    }
}

pub fn copy_missing_entries(
    source: &Path,
    target: &Path,
    include: impl Fn(&str) -> bool,
) -> io::Result<Vec<String>> {
    copy_missing_entries_with(source, target, include, create_link)
}

fn copy_missing_entries_with(
    source: &Path,
    target: &Path,
    include: impl Fn(&str) -> bool,
    make_link: MakeLink,
) -> io::Result<Vec<String>> {
    let entries = match fs::read_dir(source) {
        Ok(entries) => entries,
        Err(error) if missing(&error) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut copied = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let destination = target.join(entry.file_name());
        if !include(&name) || destination.exists() {
            continue;
        }
        let mut entry_copy = EntryCopy {
            root: source,
            make_link,
            open_directories: Vec::new(),
        };
        let result =
            fs::create_dir_all(target).and_then(|()| entry_copy.copy(&entry.path(), &destination));
        match result {
            Ok(true) => copied.push(name),
            Ok(false) => {}
            Err(error) => eprintln!(
                "Could not copy {} → {}: {error}",
                entry.path().display(),
                destination.display()
            ),
        }
    }
    Ok(copied)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_preserves_file_times_and_existing_entries() {
        // Given
        let root = tempfile::tempdir().expect("tempdir");
        let source = root.path().join("source");
        let target = root.path().join("target");
        fs::create_dir_all(source.join("nested")).expect("source");
        fs::create_dir(&target).expect("target");
        fs::write(source.join("nested/config"), "legacy").expect("write");
        let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1234);
        fs::OpenOptions::new()
            .write(true)
            .open(source.join("nested/config"))
            .expect("open")
            .set_modified(time)
            .expect("mtime");
        fs::write(source.join("existing"), "old").expect("source");
        fs::write(target.join("existing"), "current").expect("target");
        // When
        copy_missing_entries(&source, &target, |_| true).expect("copy");
        // Then
        assert_eq!(
            fs::metadata(target.join("nested/config"))
                .expect("metadata")
                .modified()
                .expect("mtime"),
            time
        );
        assert_eq!(
            fs::read(target.join("existing")).expect("existing"),
            b"current"
        );
    }

    #[cfg(unix)]
    #[test]
    fn copy_keeps_links_and_canonical_ownership_resolves_missing_suffixes() {
        // Given
        let root = tempfile::tempdir().expect("tempdir");
        let source = root.path().join("source");
        let alias = root.path().join("alias");
        let target = root.path().join("target");
        fs::create_dir(&source).expect("source");
        std::os::unix::fs::symlink("missing", source.join("link")).expect("link");
        std::os::unix::fs::symlink(&source, &alias).expect("alias");
        // When
        let copied = copy_missing_entries(&source, &target, |_| true).expect("copy");
        let again = copy_missing_entries(&source, &target, |_| true).expect("copy again");
        // Then
        assert_eq!(copied, ["link"]);
        assert!(again.is_empty(), "a dangling link is not copied twice");
        assert_eq!(
            fs::read_link(target.join("link")).expect("link"),
            source.join("missing")
        );
        assert!(
            is_within_or_same_path(&alias.join("not-created/child"), &source).expect("containment")
        );
        assert!(!is_within_or_same_path(&alias.join("../outside"), &source).expect("outside"));
    }

    fn refuse_link(_: &Path, _: &Path, _: fs::FileType) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(1314))
    }

    #[test]
    fn refused_directory_links_are_copied_inside_the_source_and_skipped_elsewhere() {
        // Given
        let root = tempfile::tempdir().expect("tempdir");
        let source = root.path().join("source");
        let target = root.path().join("target");
        let outside = root.path().join("outside");
        fs::create_dir_all(source.join("real/nested")).expect("source");
        fs::create_dir(&outside).expect("outside");
        fs::write(source.join("real/config"), "legacy").expect("write");
        // A junction on Windows, so the fixture itself needs no Developer Mode.
        for (original, link) in [
            (source.join("real"), "alias"),
            (source.join("real"), "real/nested/back"),
            (source.clone(), "everything"),
            (outside, "outside"),
        ] {
            maho_support::create_dir_link(&original, &source.join(link)).expect("link");
        }
        // When
        let mut copied =
            copy_missing_entries_with(&source, &target, |_| true, refuse_link).expect("copy");
        // Then
        copied.sort();
        assert_eq!(copied, ["alias", "real"]);
        for directory in ["alias", "real"] {
            let directory = target.join(directory);
            assert!(!directory.is_symlink());
            assert_eq!(
                fs::read(directory.join("config")).expect("config"),
                b"legacy"
            );
            assert_eq!(
                fs::read_dir(directory.join("nested"))
                    .expect("nested")
                    .count(),
                0,
                "the link back to the directory is skipped"
            );
        }
        assert!(fs::symlink_metadata(target.join("everything")).is_err());
        assert!(fs::symlink_metadata(target.join("outside")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn refused_file_links_are_copied_and_dangling_ones_skipped() {
        // Given
        let root = tempfile::tempdir().expect("tempdir");
        let source = root.path().join("source");
        let target = root.path().join("target");
        fs::create_dir(&source).expect("source");
        fs::write(source.join("config"), "legacy").expect("write");
        std::os::unix::fs::symlink("config", source.join("link")).expect("link");
        std::os::unix::fs::symlink("missing", source.join("dangling")).expect("dangling");
        // When
        let mut copied =
            copy_missing_entries_with(&source, &target, |_| true, refuse_link).expect("copy");
        // Then
        copied.sort();
        assert_eq!(copied, ["config", "link"]);
        assert!(!target.join("link").is_symlink());
        assert_eq!(fs::read(target.join("link")).expect("link"), b"legacy");
    }
}
