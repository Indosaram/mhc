use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

const HOUR: Duration = Duration::from_secs(60 * 60);

/// What an interrupted update or install leaves in the install root, by the start of its name, and how old
/// it must be to be removed. Whoever creates the entries without an age holds the update lock, as does the
/// caller of [`run`], so none of them is in use.
const LEFTOVERS: [(&str, Duration); 9] = [
    (".staging-", Duration::ZERO),
    (".damaged-", Duration::ZERO),
    (".mhc.new", Duration::ZERO),
    (".mhc.old-", Duration::ZERO),
    ("mhc.new.exe", Duration::ZERO),
    (".current.json.", Duration::ZERO),
    ("current.json.", Duration::ZERO),
    // Older installers created it before they took the lock.
    (".install.", HOUR),
    // scripts/install-dev.sh takes no lock.
    (".dev-install.", Duration::from_secs(24 * 60 * 60)),
];

/// Removes what interrupted updates left behind and version packages that are not current, previous,
/// or held by a live session lease. A held version stays until a later update.
///
/// Current and previous are kept even with no lease: a launcher may have read the pointer and not
/// acquired `versions/<v>.lock` yet. `keep` is unioned with `current.json` when that file is valid.
/// An unreadable pointer skips version removal so current and previous cannot be guessed wrong.
pub(super) fn run(root: &Path, keep: &[&str]) -> Vec<String> {
    let mut warnings = Vec::new();
    remove_leftovers(root, SystemTime::now(), &mut warnings);
    let Some(protected) = protected_versions(root, keep, &mut warnings) else {
        return warnings;
    };
    remove_unused_versions(root, &protected, &mut warnings);
    warnings
}

fn remove_leftovers(root: &Path, now: SystemTime, warnings: &mut Vec<String>) {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) => {
            warnings.push(format!("cannot list {}: {error}", root.display()));
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                warnings.push(format!("cannot inspect an install root entry: {error}"));
                continue;
            }
        };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some((_, minimum_age)) = LEFTOVERS
            .iter()
            .find(|(prefix, _)| name.starts_with(prefix))
        else {
            continue;
        };
        // The copy of a damaged pointer is kept for the user on purpose.
        if name == super::pointer::DAMAGED_FILE_NAME {
            continue;
        }
        if let Err(error) = remove_older_than(&entry, *minimum_age, now)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            // Windows refuses to delete a program that a session still runs; a later update removes it.
            let may_run = name.starts_with(".mhc.old-") || name.starts_with(".damaged-");
            if !(may_run && maho_support::is_sharing_violation(&error)) {
                warnings.push(format!(
                    "cannot remove leftover {}: {error}",
                    entry.path().display()
                ));
            }
        }
    }
}

fn remove_older_than(
    entry: &fs::DirEntry,
    minimum_age: Duration,
    now: SystemTime,
) -> std::io::Result<()> {
    if !minimum_age.is_zero() {
        let modified = entry.metadata()?.modified()?;
        // A time in the future gives no age: keep the entry.
        if now
            .duration_since(modified)
            .is_ok_and(|age| age >= minimum_age)
        {
            return remove(entry);
        }
        return Ok(());
    }
    remove(entry)
}

fn remove(entry: &fs::DirEntry) -> std::io::Result<()> {
    if entry.file_type()?.is_dir() {
        fs::remove_dir_all(entry.path())
    } else {
        fs::remove_file(entry.path())
    }
}

fn protected_versions(
    root: &Path,
    keep: &[&str],
    warnings: &mut Vec<String>,
) -> Option<BTreeSet<String>> {
    let mut protected: BTreeSet<String> = keep
        .iter()
        .copied()
        .map(|version| version.to_owned())
        .collect();
    let pointer_path = root.join(super::pointer::FILE_NAME);
    if !pointer_path.is_file() {
        return Some(protected);
    }
    match super::pointer::read(root) {
        Ok(pointer) => {
            protected.insert(pointer.current);
            if let Some(previous) = pointer.previous {
                protected.insert(previous);
            }
            Some(protected)
        }
        Err(error) => {
            warnings.push(format!(
                "cannot read version pointer; leaving installed versions in place: {error}"
            ));
            None
        }
    }
}

fn remove_unused_versions(root: &Path, protected: &BTreeSet<String>, warnings: &mut Vec<String>) {
    let versions = root.join("versions");
    let entries = match fs::read_dir(&versions) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            warnings.push(format!("cannot list {}: {error}", versions.display()));
            return;
        }
    };
    let mut candidates = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                warnings.push(format!("cannot inspect version entry: {error}"));
                continue;
            }
        };
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !super::pointer::is_valid_version(&name) || protected.contains(&name) {
            continue;
        }
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => candidates.push(name),
            Ok(_) => {}
            Err(error) => warnings.push(format!("cannot inspect version {name}: {error}")),
        }
    }
    for name in candidates {
        let directory = versions.join(&name);
        match super::lease::try_exclusive_version(root, &name) {
            Ok(Some(lock)) => {
                if let Err(error) = fs::remove_dir_all(&directory)
                    && error.kind() != std::io::ErrorKind::NotFound
                {
                    warnings.push(format!(
                        "cannot remove version {}: {error}",
                        directory.display()
                    ));
                }
                drop(lock);
            }
            Ok(None) => {}
            Err(error) => {
                warnings.push(format!(
                    "cannot check whether version {name} is in use: {error}"
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_unheld_versions_and_defers_a_live_lease() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        for version in ["1.0.0", "1.1.0", "1.2.0"] {
            fs::create_dir_all(root.path().join("versions").join(version))?;
        }
        fs::create_dir(root.path().join(".staging-abandoned"))?;
        let session = crate::native_update::install::SessionLease::acquire(root.path(), "1.0.0")?;
        assert!(session.is_some());
        assert!(run(root.path(), &["1.2.0"]).is_empty());
        assert!(
            root.path().join("versions/1.0.0").is_dir(),
            "live lease defers cleanup"
        );
        assert!(
            !root.path().join("versions/1.1.0").exists(),
            "unheld version is removed"
        );
        assert!(
            root.path().join("versions/1.2.0").is_dir(),
            "kept version stays"
        );
        assert!(!root.path().join(".staging-abandoned").exists());
        drop(session);
        assert!(run(root.path(), &["1.2.0"]).is_empty());
        assert!(
            !root.path().join("versions/1.0.0").exists(),
            "released version is removed on the next update"
        );
        assert!(root.path().join("versions/1.2.0").is_dir());
        Ok(())
    }

    /// Leftovers are files or directories. The unknown dotfile and the kept pointer are not ours to remove.
    #[test]
    fn removes_what_interrupted_installs_leave_behind() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let leftovers = [
            ".staging-x",
            ".damaged-1.0.0-x",
            ".mhc.new.x",
            ".mhc.new-x",
            ".mhc.old-x.exe",
            "mhc.new.exe",
            ".current.json.x",
            "current.json.1.0.x.tmp",
        ];
        for name in leftovers {
            let directory = root.path().join(name);
            if name.starts_with(".staging") || name.starts_with(".damaged") {
                fs::create_dir(&directory)?;
                fs::write(directory.join("file"), "file")?;
            } else {
                fs::write(&directory, "file")?;
            }
        }
        for name in [".install.x", ".dev-install.x"] {
            fs::create_dir(root.path().join(name))?;
        }
        let kept = [
            ".current.json.bad",
            ".unknown",
            ".update.lock",
            "current.json",
            "mhc",
            "mhc.exe",
        ];
        for name in kept {
            fs::write(root.path().join(name), "file")?;
        }
        let names = || -> std::io::Result<Vec<String>> {
            let mut names = fs::read_dir(root.path())?
                .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
                .collect::<std::io::Result<Vec<_>>>()?;
            names.sort();
            Ok(names)
        };
        let expect = |recent: &[&str]| {
            let mut names: Vec<String> = kept
                .iter()
                .chain(recent)
                .map(|name| name.to_string())
                .collect();
            names.sort();
            names
        };
        let mut warnings = Vec::new();
        let now = SystemTime::now();
        remove_leftovers(root.path(), now, &mut warnings);
        assert_eq!(names()?, expect(&[".dev-install.x", ".install.x"]));
        remove_leftovers(root.path(), now + 2 * HOUR, &mut warnings);
        assert_eq!(names()?, expect(&[".dev-install.x"]));
        remove_leftovers(root.path(), now + 25 * HOUR, &mut warnings);
        assert_eq!(names()?, expect(&[]));
        assert!(warnings.is_empty(), "{warnings:?}");
        Ok(())
    }

    #[test]
    fn keeps_pointer_versions_and_skips_removal_when_the_pointer_is_unreadable()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        for version in ["1.0.0", "1.1.0", "1.2.0"] {
            fs::create_dir_all(root.path().join("versions").join(version))?;
        }
        super::super::pointer::publish(
            root.path(),
            &super::super::pointer::Pointer::new("1.2.0".into(), Some("1.1.0".into())),
        )?;
        assert!(run(root.path(), &[]).is_empty());
        assert!(root.path().join("versions/1.2.0").is_dir(), "current stays");
        assert!(
            root.path().join("versions/1.1.0").is_dir(),
            "previous stays"
        );
        assert!(!root.path().join("versions/1.0.0").exists());

        fs::create_dir_all(root.path().join("versions/1.0.0"))?;
        fs::write(
            root.path().join(super::super::pointer::FILE_NAME),
            b"not json",
        )?;
        let warnings = run(root.path(), &[]);
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("version pointer")),
            "{warnings:?}"
        );
        assert!(
            root.path().join("versions/1.0.0").is_dir(),
            "unreadable pointer blocks version removal"
        );
        assert!(root.path().join("versions/1.2.0").is_dir());
        Ok(())
    }
}
