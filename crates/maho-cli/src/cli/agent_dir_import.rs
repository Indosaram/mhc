//! `mhc import-omo [--from <directory>] [--force]`: copies the configuration, credentials and
//! sessions of a senpi/OmO agent directory into mhc's agent directory
//! (docs/cleanroom/specs/cli-surface.md section 4). mhc already reads `~/.omo/agent`, so the
//! default form is a no-op whenever that is also the destination.

use std::io::Write;
use std::path::{Path, PathBuf};

pub const USAGE: &str = "Usage: mhc import-omo [--from <directory>] [--force]
  --force  overwrite entries that already exist in the destination
";

/// The entries one import copies, relative to the source: the fixed configuration files and the
/// sessions tree, then the script files and directories of each linked user extension port.
pub fn import_entries<'a>(extension_ids: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut entries: Vec<String> = [
        "settings.json",
        "models.json",
        "keybindings.json",
        "auth.json",
        "sessions",
    ]
    .map(str::to_owned)
    .to_vec();
    for id in extension_ids {
        entries.push(format!("extensions/{id}.ts"));
        entries.push(format!("extensions/{id}.js"));
        entries.push(format!("extensions/{id}"));
    }
    entries
}

/// `mhc import-omo ...`; returns the exit code. Errors are `Err` (stderr, exit 1).
pub fn run_import_omo_command(args: &[String]) -> Result<i32, String> {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        maho_core::output_guard::maho_write_stdout(USAGE);
        return Ok(0);
    }
    let mut from: Option<PathBuf> = None;
    let mut force = false;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--from" => {
                let directory = rest
                    .next()
                    .ok_or("mhc import-omo: --from needs a directory")?;
                from = Some(PathBuf::from(directory));
            }
            "--force" => force = true,
            other => {
                return Err(format!(
                    "mhc import-omo: unknown import option {other}\n{USAGE}"
                ));
            }
        }
    }
    let destination = PathBuf::from(maho_core::config::get_agent_dir());
    let source = match &from {
        Some(directory) => directory.clone(),
        None => default_source()?,
    };
    if from.is_none() && same_directory(&source, &destination) {
        maho_core::output_guard::maho_write_stdout(
            "mhc already reads ~/.omo/agent directly; nothing was imported. \
             Use --from <dir> to import from another agent directory.\n",
        );
        return Ok(0);
    }
    let entries = import_entries(
        super::extension_registry::user_extensions()
            .iter()
            .map(|extension| extension.id),
    );
    let copied = import_agent_dir(&source, &destination, force, &entries)?;
    maho_core::output_guard::maho_write_stdout(&format!(
        "Imported {} entries into {}\n",
        copied.len(),
        destination.display()
    ));
    Ok(0)
}

fn default_source() -> Result<PathBuf, String> {
    ["HOME", "USERPROFILE"]
        .iter()
        .find_map(|key| std::env::var_os(key).filter(|value| !value.is_empty()))
        .map(|home| PathBuf::from(home).join(".omo").join("agent"))
        .ok_or_else(|| "mhc import-omo: neither HOME nor USERPROFILE is set".to_owned())
}

fn same_directory(left: &Path, right: &Path) -> bool {
    let literal = |path: &Path| maho_core::paths::lexical_resolve(&path.to_string_lossy());
    literal(left) == literal(right)
        || matches!(
            (left.canonicalize(), right.canonicalize()),
            (Ok(left), Ok(right)) if left == right
        )
}

enum Item {
    Directory(PathBuf),
    File(PathBuf),
}

/// Copies every entry of `entries` present in `source` into `destination` and returns the copied
/// top-level entries. All checks run before the first write, so a refused import writes nothing.
pub fn import_agent_dir(
    source: &Path,
    destination: &Path,
    force: bool,
    entries: &[String],
) -> Result<Vec<String>, String> {
    if !std::fs::metadata(source).is_ok_and(|metadata| metadata.is_dir()) {
        return Err(format!(
            "import source {} does not exist or is not a directory",
            source.display()
        ));
    }
    let canonical_source = source
        .canonicalize()
        .map_err(|error| format!("cannot resolve {}: {error}", source.display()))?;
    let absolute_destination = absolute_through_existing_ancestor(destination);
    if canonical_source.starts_with(&absolute_destination)
        || absolute_destination.starts_with(&canonical_source)
    {
        return Err(format!(
            "import source {} and destination {} must not contain one another",
            source.display(),
            destination.display()
        ));
    }
    refuse_symlinked_directory(destination)?;

    let mut present = Vec::new();
    let mut items = Vec::new();
    for entry in entries {
        let relative = Path::new(entry);
        if let Some(parent) = relative
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            refuse_symlinked_directory(&source.join(parent))?;
            refuse_symlinked_directory(&destination.join(parent))?;
        }
        match std::fs::symlink_metadata(source.join(relative)) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(format!(
                    "cannot read {}: {error}",
                    source.join(relative).display()
                ));
            }
        }
        present.push(entry.clone());
        collect(source, relative, &mut items)?;
    }

    for item in &items {
        let (relative, wants_directory) = match item {
            Item::Directory(relative) => (relative, true),
            Item::File(relative) => (relative, false),
        };
        let target = destination.join(relative);
        let Ok(metadata) = std::fs::symlink_metadata(&target) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            return Err(format!(
                "refusing to write through symbolic link {}",
                target.display()
            ));
        }
        if metadata.is_dir() != wants_directory {
            return Err(format!(
                "{} already exists as a different kind of entry",
                target.display()
            ));
        }
    }
    if !force
        && let Some(conflict) = present
            .iter()
            .find(|entry| std::fs::symlink_metadata(destination.join(entry)).is_ok())
    {
        return Err(format!(
            "{conflict} already exists in {}; rerun with --force to overwrite it",
            destination.display()
        ));
    }

    std::fs::create_dir_all(destination)
        .map_err(|error| format!("cannot create {}: {error}", destination.display()))?;
    for item in &items {
        match item {
            Item::Directory(relative) => {
                let target = destination.join(relative);
                std::fs::create_dir_all(&target)
                    .map_err(|error| format!("cannot create {}: {error}", target.display()))?;
            }
            Item::File(relative) => copy_file(&source.join(relative), &destination.join(relative))?,
        }
    }
    Ok(present)
}

/// A missing path is made absolute through its nearest existing (canonical) ancestor.
fn absolute_through_existing_ancestor(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    for ancestor in absolute.ancestors() {
        if let (Ok(canonical), Ok(rest)) =
            (ancestor.canonicalize(), absolute.strip_prefix(ancestor))
        {
            return canonical.join(rest);
        }
    }
    absolute
}

fn refuse_symlinked_directory(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(format!(
            "refusing to use symbolic link {} as a directory",
            path.display()
        )),
        Ok(metadata) if !metadata.is_dir() => Err(format!("{} is not a directory", path.display())),
        _ => Ok(()),
    }
}

fn collect(source: &Path, relative: &Path, items: &mut Vec<Item>) -> Result<(), String> {
    let path = source.join(relative);
    let metadata = std::fs::symlink_metadata(&path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let kind = metadata.file_type();
    if kind.is_symlink() {
        return Err(format!(
            "refusing to import symbolic link {}",
            path.display()
        ));
    }
    if kind.is_file() {
        items.push(Item::File(relative.to_path_buf()));
        return Ok(());
    }
    if !kind.is_dir() {
        return Err(format!(
            "{} is neither a regular file nor a directory",
            path.display()
        ));
    }
    items.push(Item::Directory(relative.to_path_buf()));
    let mut children: Vec<_> = std::fs::read_dir(&path)
        .and_then(|listing| {
            listing
                .map(|child| child.map(|child| child.file_name()))
                .collect()
        })
        .map_err(|error: std::io::Error| format!("cannot list {}: {error}", path.display()))?;
    children.sort();
    for child in children {
        collect(source, &relative.join(child), items)?;
    }
    Ok(())
}

/// Create-new copy (never follows or truncates an existing file); an existing file was approved
/// for replacement by `--force` and is removed first. New files are private on Unix.
fn copy_file(from: &Path, to: &Path) -> Result<(), String> {
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }
    if std::fs::symlink_metadata(to).is_ok() {
        std::fs::remove_file(to)
            .map_err(|error| format!("cannot replace {}: {error}", to.display()))?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut output = options
        .open(to)
        .map_err(|error| format!("cannot create {}: {error}", to.display()))?;
    let mut input = std::fs::File::open(from)
        .map_err(|error| format!("cannot read {}: {error}", from.display()))?;
    std::io::copy(&mut input, &mut output)
        .and_then(|_| output.flush())
        .map_err(|error| {
            format!(
                "cannot copy {} to {}: {error}",
                from.display(),
                to.display()
            )
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dirs {
        _root: tempfile::TempDir,
        source: PathBuf,
        destination: PathBuf,
    }

    fn dirs() -> Dirs {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let destination = root.path().join("destination");
        std::fs::create_dir_all(&source).unwrap();
        Dirs {
            _root: root,
            source,
            destination,
        }
    }

    fn put(root: &Path, relative: &str, text: &str) {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn entries() -> Vec<String> {
        import_entries(
            crate::cli::extension_registry::user_extensions()
                .iter()
                .map(|extension| extension.id),
        )
    }

    #[test]
    fn config_auth_and_sessions_are_copied_privately() {
        // Given a source with settings, auth and a nested session, and no destination.
        let dirs = dirs();
        put(&dirs.source, "settings.json", "{\"a\":1}");
        put(&dirs.source, "auth.json", "{\"k\":\"secret\"}");
        put(&dirs.source, "sessions/a/b.jsonl", "line\n");
        // When importing.
        let copied = import_agent_dir(&dirs.source, &dirs.destination, false, &entries()).unwrap();
        // Then the three entries are reported in order and every file has the source bytes.
        assert_eq!(copied, ["settings.json", "auth.json", "sessions"]);
        for relative in ["settings.json", "auth.json", "sessions/a/b.jsonl"] {
            assert_eq!(
                std::fs::read(dirs.destination.join(relative)).unwrap(),
                std::fs::read(dirs.source.join(relative)).unwrap()
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(dirs.destination.join(relative))
                    .unwrap()
                    .permissions()
                    .mode();
                assert_eq!(mode & 0o777, 0o600, "{relative}");
            }
        }
    }

    #[test]
    fn an_existing_entry_without_force_stops_the_whole_import() {
        // Given a destination that already has settings.json.
        let dirs = dirs();
        put(&dirs.source, "settings.json", "new");
        put(&dirs.source, "auth.json", "auth");
        put(&dirs.destination, "settings.json", "old");
        // When importing without force.
        let error =
            import_agent_dir(&dirs.source, &dirs.destination, false, &entries()).unwrap_err();
        // Then the error names the entry and --force, and nothing was written.
        assert!(
            error.contains("settings.json") && error.contains("--force"),
            "{error}"
        );
        assert_eq!(
            std::fs::read_to_string(dirs.destination.join("settings.json")).unwrap(),
            "old"
        );
        assert!(!dirs.destination.join("auth.json").exists());
    }

    #[test]
    fn force_overwrites_an_existing_entry() {
        // Given a destination that already has settings.json.
        let dirs = dirs();
        put(&dirs.source, "settings.json", "new");
        put(&dirs.destination, "settings.json", "old");
        // When importing with force.
        import_agent_dir(&dirs.source, &dirs.destination, true, &entries()).unwrap();
        // Then the destination holds the source bytes.
        assert_eq!(
            std::fs::read_to_string(dirs.destination.join("settings.json")).unwrap(),
            "new"
        );
    }

    #[test]
    fn only_linked_user_extension_scripts_are_copied() {
        // Given a script for a registered user port and an unrelated script.
        let dirs = dirs();
        let id = crate::cli::extension_registry::user_extensions()[0].id;
        put(&dirs.source, &format!("extensions/{id}.js"), "port");
        put(&dirs.source, "extensions/other.js", "other");
        // When importing.
        let copied = import_agent_dir(&dirs.source, &dirs.destination, false, &entries()).unwrap();
        // Then only the registered one is copied.
        assert_eq!(copied, [format!("extensions/{id}.js")]);
        assert!(
            dirs.destination
                .join(format!("extensions/{id}.js"))
                .exists()
        );
        assert!(!dirs.destination.join("extensions/other.js").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_inside_the_source_is_refused_before_writing() {
        // Given a symlink inside sessions next to a regular settings file.
        let dirs = dirs();
        put(&dirs.source, "settings.json", "{}");
        put(&dirs.source, "sessions/real.jsonl", "x");
        std::os::unix::fs::symlink(
            dirs.source.join("sessions/real.jsonl"),
            dirs.source.join("sessions/link.jsonl"),
        )
        .unwrap();
        // When importing.
        let error =
            import_agent_dir(&dirs.source, &dirs.destination, false, &entries()).unwrap_err();
        // Then it fails and nothing was written.
        assert!(error.contains("symbolic link"), "{error}");
        assert!(!dirs.destination.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_destination_or_destination_file_is_refused() {
        // Given a destination directory that is a symlink.
        let dirs = dirs();
        put(&dirs.source, "settings.json", "{}");
        let elsewhere = dirs.source.parent().unwrap().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &dirs.destination).unwrap();
        // When importing with force / Then it fails.
        assert!(import_agent_dir(&dirs.source, &dirs.destination, true, &entries()).is_err());

        // Given a real destination whose settings.json is a symlink.
        let real = dirs.source.parent().unwrap().join("real-destination");
        std::fs::create_dir_all(&real).unwrap();
        let victim = elsewhere.join("victim");
        std::fs::write(&victim, "keep").unwrap();
        std::os::unix::fs::symlink(&victim, real.join("settings.json")).unwrap();
        // When importing with force / Then it fails and the link target is untouched.
        assert!(import_agent_dir(&dirs.source, &real, true, &entries()).is_err());
        assert_eq!(std::fs::read_to_string(victim).unwrap(), "keep");
    }

    #[test]
    fn nested_source_and_destination_are_refused() {
        // Given a destination inside the source, and a source inside the destination.
        let dirs = dirs();
        put(&dirs.source, "settings.json", "{}");
        let inside = dirs.source.join("nested/agent");
        let outer = dirs.source.parent().unwrap().to_path_buf();
        // When importing / Then both fail.
        assert!(import_agent_dir(&dirs.source, &inside, false, &entries()).is_err());
        assert!(import_agent_dir(&dirs.source, &outer, false, &entries()).is_err());
        assert!(!inside.exists());
    }

    #[test]
    fn a_missing_source_is_reported() {
        // Given a source path that does not exist.
        let dirs = dirs();
        let missing = dirs.source.join("absent");
        // When importing.
        let error = import_agent_dir(&missing, &dirs.destination, false, &entries()).unwrap_err();
        // Then the error says it does not exist.
        assert!(error.contains("does not exist"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_in_the_source_is_refused() {
        // Given a fifo at sessions/x.
        let dirs = dirs();
        std::fs::create_dir_all(dirs.source.join("sessions")).unwrap();
        let status = std::process::Command::new("mkfifo")
            .arg(dirs.source.join("sessions/x"))
            .status()
            .unwrap();
        assert!(status.success());
        // When importing.
        let error =
            import_agent_dir(&dirs.source, &dirs.destination, false, &entries()).unwrap_err();
        // Then it fails without writing.
        assert!(
            error.contains("neither a regular file nor a directory"),
            "{error}"
        );
        assert!(!dirs.destination.exists());
    }
}
