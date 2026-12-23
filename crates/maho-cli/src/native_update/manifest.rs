use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Deserialize)]
struct Entry {
    path: String,
    sha256: String,
    size: u64,
    mode: String,
}

#[derive(Deserialize)]
struct Collection {
    files: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    schema_version: u32,
    executables: Vec<Entry>,
    licenses: Vec<Entry>,
    #[serde(default)]
    schema: Option<Entry>,
    #[serde(default)]
    skills: Option<Collection>,
    #[serde(default)]
    conditional_skills: Option<Collection>,
}

pub fn relative_path(value: &str) -> Result<PathBuf, String> {
    if value.is_empty() || value.contains(['\\', ':', '\0']) {
        return Err(format!("invalid package path: {value:?}"));
    }
    for segment in value.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(format!("invalid package path component: {value:?}"));
        }
        #[cfg(windows)]
        {
            let stem = segment
                .split('.')
                .next()
                .unwrap_or_default()
                .to_ascii_uppercase();
            let numbered_device = stem
                .strip_prefix("COM")
                .or_else(|| stem.strip_prefix("LPT"))
                .is_some_and(|suffix| {
                    suffix.len() == 1 && matches!(suffix.as_bytes()[0], b'1'..=b'9')
                });
            if segment.ends_with([' ', '.'])
                || segment.contains(['<', '>', '"', '|', '?', '*'])
                || segment.chars().any(char::is_control)
                || matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                || numbered_device
            {
                return Err(format!("invalid Windows package path: {value:?}"));
            }
        }
    }
    let path = Path::new(value);
    if !path
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(format!("package path escapes its root: {value:?}"));
    }
    Ok(path.to_path_buf())
}

pub fn sha256(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 65536];
    loop {
        let count = file
            .read(&mut buffer)
            .map_err(|e| format!("hash {}: {e}", path.display()))?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn regular_files(
    root: &Path,
    directory: &Path,
    files: &mut BTreeSet<PathBuf>,
) -> Result<(), String> {
    for entry in
        fs::read_dir(directory).map_err(|e| format!("inspect {}: {e}", directory.display()))?
    {
        let entry = entry.map_err(|e| e.to_string())?;
        let kind = entry.file_type().map_err(|e| e.to_string())?;
        if kind.is_dir() {
            regular_files(root, &entry.path(), files)?;
        } else if kind.is_file() {
            files.insert(
                entry
                    .path()
                    .strip_prefix(root)
                    .map_err(|e| e.to_string())?
                    .to_path_buf(),
            );
        } else {
            return Err(format!(
                "package contains non-regular entry: {}",
                entry.path().display()
            ));
        }
    }
    Ok(())
}

/// The regular files below `root`, relative to it.
pub fn files(root: &Path) -> Result<BTreeSet<PathBuf>, String> {
    let mut files = BTreeSet::new();
    regular_files(root, root, &mut files)?;
    Ok(files)
}

/// Whether `right` is a regular file with the content and, on Unix, the permissions of `left`.
pub fn same_file(left: &Path, right: &Path) -> Result<bool, String> {
    let failed =
        |path: &Path, error: std::io::Error| format!("inspect {}: {error}", path.display());
    let expected = fs::symlink_metadata(left).map_err(|error| failed(left, error))?;
    let actual = match fs::symlink_metadata(right) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(failed(right, error)),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if expected.permissions().mode() & 0o777 != actual.permissions().mode() & 0o777 {
            return Ok(false);
        }
    }
    if !actual.is_file() || actual.len() != expected.len() {
        return Ok(false);
    }
    Ok(sha256(left)? == sha256(right)?)
}

/// Checks a downloaded package: every listed file matches, and there are no others.
pub fn validate(root: &Path) -> Result<(), String> {
    let listed = validate_listed(root)?;
    if files(root)? != listed {
        return Err("package contains files missing from its manifest".into());
    }
    Ok(())
}

/// Checks that every file the manifest lists matches and returns their paths, `manifest.json` included.
/// An installed package may hold more files: its scripts write caches beside themselves.
pub fn validate_listed(root: &Path) -> Result<BTreeSet<PathBuf>, String> {
    let manifest_path = root.join("manifest.json");
    let metadata = fs::symlink_metadata(&manifest_path).map_err(|e| format!("manifest: {e}"))?;
    if !metadata.is_file() || metadata.len() > 32 * 1024 * 1024 {
        return Err("manifest is not a bounded regular file".into());
    }
    let manifest: Manifest =
        serde_json::from_slice(&fs::read(&manifest_path).map_err(|e| e.to_string())?)
            .map_err(|e| format!("invalid package manifest: {e}"))?;
    if manifest.schema_version != 1 || manifest.licenses.is_empty() {
        return Err("unsupported or incomplete package manifest".into());
    }
    let suffix = std::env::consts::EXE_SUFFIX;
    let required: &[&str] = &["mhc", "mhc-launcher"];
    for name in required {
        let expected = format!("{name}{suffix}");
        if !manifest
            .executables
            .iter()
            .any(|entry| entry.path == expected)
        {
            return Err(format!("package missing executable {expected}"));
        }
    }
    let mut expected = BTreeSet::from([PathBuf::from("manifest.json")]);
    let canonical_root = fs::canonicalize(root).map_err(|e| e.to_string())?;
    let entries = manifest
        .executables
        .iter()
        .chain(&manifest.licenses)
        .chain(manifest.schema.iter())
        .chain(manifest.skills.iter().flat_map(|skills| &skills.files))
        .chain(
            manifest
                .conditional_skills
                .iter()
                .flat_map(|skills| &skills.files),
        );
    for entry in entries {
        let relative = relative_path(&entry.path)?;
        if !expected.insert(relative.clone()) {
            return Err(format!("duplicate manifest path: {}", entry.path));
        }
        let path = root.join(&relative);
        let metadata = fs::symlink_metadata(&path).map_err(|e| format!("{}: {e}", entry.path))?;
        if !metadata.is_file() || metadata.len() != entry.size {
            return Err(format!("package file size/type mismatch: {}", entry.path));
        }
        let mode =
            u32::from_str_radix(&entry.mode, 8).map_err(|e| format!("invalid file mode: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o777 != mode & 0o777 {
                return Err(format!("package file mode mismatch: {}", entry.path));
            }
        }
        #[cfg(not(unix))]
        let _ = mode;
        let canonical = fs::canonicalize(&path).map_err(|e| e.to_string())?;
        if !canonical.starts_with(&canonical_root)
            || sha256(&path)? != entry.sha256.to_ascii_lowercase()
        {
            return Err(format!("package file integrity mismatch: {}", entry.path));
        }
    }
    Ok(expected)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in crate::native_update) fn fixture(root: &Path) -> Result<(), Box<dyn std::error::Error>> {
        let write = |name: &str| -> Result<serde_json::Value, Box<dyn std::error::Error>> {
            let path = root.join(name);
            fs::create_dir_all(path.parent().ok_or("missing parent")?)?;
            fs::write(&path, b"packaged content")?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
            }
            Ok(serde_json::json!({
                "path": name, "sha256": sha256(&path)?, "size": 16, "mode": "644"
            }))
        };
        let executables = [
            "mhc",
            "mhc-launcher",
            "mhc-lsp",
            "mhc-ast-grep",
            "mhc-git-bash",
            "senpi-desktop-engine",
        ]
        .into_iter()
        .map(|name| write(&format!("{name}{}", std::env::consts::EXE_SUFFIX)))
        .collect::<Result<Vec<_>, _>>()?;
        let manifest = serde_json::json!({
            "schemaVersion": 1,
            "executables": executables,
            "licenses": [write("licenses/LICENSE")?],
            "schema": write("omo.schema.json")?,
            "skills": { "files": [write("skills/browser/SKILL.md")?] },
            "conditionalSkills": { "files": [] }
        });
        fs::write(root.join("manifest.json"), serde_json::to_vec(&manifest)?)?;
        Ok(())
    }

    #[test]
    fn validates_complete_package_and_detects_same_length_tampering()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        fixture(root.path())?;
        validate(root.path())?;
        fs::write(
            root.path().join("skills/browser/SKILL.md"),
            b"modified content",
        )?;
        assert!(validate(root.path()).is_err());
        Ok(())
    }

    #[test]
    fn rejects_untracked_files_before_replacement() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        fixture(root.path())?;
        fs::write(root.path().join("user-notes.txt"), b"preserve me")?;
        assert!(validate(root.path()).is_err());
        assert!(
            validate_listed(root.path()).is_ok(),
            "extra files are not damage in an installed package"
        );
        assert_eq!(
            fs::read(root.path().join("user-notes.txt"))?,
            b"preserve me"
        );
        Ok(())
    }

    /// A staged package carries only the core executables and no skills or schema; validation must
    /// accept that shape instead of demanding assets the single shipped profile does not carry.
    #[test]
    fn validates_a_package_without_skills_or_schema() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let write = |name: &str| -> Result<serde_json::Value, Box<dyn std::error::Error>> {
            let path = root.path().join(name);
            fs::create_dir_all(path.parent().ok_or("missing parent")?)?;
            fs::write(&path, b"packaged content")?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
            }
            Ok(serde_json::json!({
                "path": name, "sha256": sha256(&path)?, "size": 16, "mode": "644"
            }))
        };
        let executables = ["mhc", "mhc-launcher"]
            .into_iter()
            .map(|name| write(&format!("{name}{}", std::env::consts::EXE_SUFFIX)))
            .collect::<Result<Vec<_>, _>>()?;
        let manifest = serde_json::json!({
            "schemaVersion": 1,
            "executables": executables,
            "licenses": [write("licenses/LICENSE")?],
        });
        fs::write(
            root.path().join("manifest.json"),
            serde_json::to_vec(&manifest)?,
        )?;
        assert_eq!(validate(root.path()), Ok(()));
        Ok(())
    }

    #[test]
    fn rejects_cross_platform_escape_paths() {
        for value in [
            "",
            "../mhc",
            "/mhc",
            "C:/mhc",
            "skills\\..\\mhc",
            "skills/../../mhc",
            "skills/./mhc",
            "skills//mhc",
        ] {
            assert!(relative_path(value).is_err(), "{value:?}");
        }
        assert_eq!(
            relative_path("skills/browser/SKILL.md").expect("relative path"),
            PathBuf::from("skills/browser/SKILL.md")
        );
    }

    #[cfg(windows)]
    #[test]
    fn rejects_device_names_and_normalization_aliases() {
        for value in [
            "NUL",
            "skills/CON.txt",
            "LPT1.log",
            "skills/file.",
            "skills/file ",
            "skills/a?b",
        ] {
            assert!(relative_path(value).is_err(), "{value:?}");
        }
        assert!(relative_path("skills/console.md").is_ok());
    }
}
