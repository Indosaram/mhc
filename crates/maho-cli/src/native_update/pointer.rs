use std::path::Path;

use serde::{Deserialize, Serialize};

pub const FILE_NAME: &str = "current.json";
/// Where a pointer mhc cannot use is kept, as the installers do.
pub const DAMAGED_FILE_NAME: &str = ".current.json.bad";
const SCHEMA_VERSION: u32 = 1;

/// `R/current.json`: which `versions/<v>` new launches use.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pointer {
    pub schema_version: u32,
    pub current: String,
    pub previous: Option<String>,
}

impl Pointer {
    pub fn new(current: String, previous: Option<String>) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            current,
            previous,
        }
    }
}

pub fn is_valid_version(version: &str) -> bool {
    !version.is_empty()
        && version.len() <= 128
        && !version.starts_with('.')
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-'))
}

/// Directory name for a release version: the string `mhc --version` prints, without a leading `v`.
pub fn version_dir(version: &str) -> Result<String, String> {
    let version = version.trim();
    let version = version.strip_prefix(['v', 'V']).unwrap_or(version);
    if is_valid_version(version) {
        Ok(version.to_owned())
    } else {
        Err(format!("unsupported release version: {version:?}"))
    }
}

fn read_bytes(path: &Path) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|error| format!("cannot read {}: {error}", path.display()))
}

pub fn read(root: &Path) -> Result<Pointer, String> {
    let path = root.join(FILE_NAME);
    parse(&path, &read_bytes(&path)?)
}

/// Like [`read`], but a pointer with unusable content is copied to [`DAMAGED_FILE_NAME`] and gives
/// `None`, so the caller can replace it. A pointer that cannot be read stays an error.
pub fn read_or_set_aside(root: &Path) -> Result<Option<Pointer>, String> {
    let path = root.join(FILE_NAME);
    let bytes = read_bytes(&path)?;
    match parse(&path, &bytes) {
        Ok(pointer) => Ok(Some(pointer)),
        Err(error) => {
            maho_support::replace_file(&root.join(DAMAGED_FILE_NAME), &bytes, Some(0o644))
                .map_err(|copy| format!("{error}; cannot keep a copy of it: {copy}"))?;
            Ok(None)
        }
    }
}

fn parse(path: &Path, bytes: &[u8]) -> Result<Pointer, String> {
    let pointer: Pointer = serde_json::from_slice(bytes)
        .map_err(|error| format!("invalid {}: {error}", path.display()))?;
    if pointer.schema_version != SCHEMA_VERSION
        || !is_valid_version(&pointer.current)
        || pointer
            .previous
            .as_deref()
            .is_some_and(|previous| !is_valid_version(previous))
    {
        return Err(format!("unsupported {}", path.display()));
    }
    Ok(pointer)
}

/// Atomically replaces `R/current.json`: temp file in `R`, fsync, rename. Every user of a shared install
/// reads it, so it is readable by all of them.
pub fn publish(root: &Path, pointer: &Pointer) -> Result<(), String> {
    if pointer.schema_version != SCHEMA_VERSION
        || !is_valid_version(&pointer.current)
        || pointer
            .previous
            .as_deref()
            .is_some_and(|version| !is_valid_version(version))
    {
        return Err("cannot publish an invalid version pointer".into());
    }
    let mut bytes = serde_json::to_vec(pointer).map_err(|error| error.to_string())?;
    bytes.push(b'\n');
    let path = root.join(FILE_NAME);
    super::install::patiently(&path, || {
        maho_support::replace_file(&path, &bytes, Some(0o644))
    })
    .map_err(|error| format!("cannot publish {FILE_NAME}: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn publish_replaces_pointer_atomically_and_leaves_no_temporary_files() -> TestResult {
        let root = tempfile::tempdir()?;
        publish(root.path(), &Pointer::new("1.0.0".into(), None))?;
        let next = Pointer::new("1.1.0".into(), Some("1.0.0".into()));
        publish(root.path(), &next)?;
        assert_eq!(read(root.path())?, next);
        assert_eq!(std::fs::read_dir(root.path())?.count(), 1);
        Ok(())
    }

    /// Users other than the one who updates read the pointer too.
    #[cfg(unix)]
    #[test]
    fn publish_leaves_a_pointer_every_user_can_read() -> TestResult {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir()?;
        let path = root.path().join(FILE_NAME);
        let mode = || std::fs::metadata(&path).map(|file| file.permissions().mode() & 0o777);
        publish(root.path(), &Pointer::new("1.0.0".into(), None))?;
        assert_eq!(mode()?, 0o644);
        // What older versions of mhc left behind.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        publish(root.path(), &Pointer::new("1.1.0".into(), None))?;
        assert_eq!(mode()?, 0o644);
        Ok(())
    }

    #[test]
    fn a_damaged_pointer_is_set_aside_and_a_usable_one_is_not() -> TestResult {
        let root = tempfile::tempdir()?;
        let pointer = Pointer::new("1.0.0".into(), None);
        publish(root.path(), &pointer)?;
        assert_eq!(read_or_set_aside(root.path())?, Some(pointer));
        assert!(!root.path().join(DAMAGED_FILE_NAME).exists());
        std::fs::write(root.path().join(FILE_NAME), "{\"schemaVersion\":1")?;
        assert_eq!(read_or_set_aside(root.path())?, None);
        assert_eq!(
            std::fs::read(root.path().join(DAMAGED_FILE_NAME))?,
            b"{\"schemaVersion\":1"
        );
        std::fs::remove_file(root.path().join(FILE_NAME))?;
        assert!(read_or_set_aside(root.path()).is_err());
        Ok(())
    }

    #[test]
    fn parses_documented_shape() -> TestResult {
        let root = tempfile::tempdir()?;
        std::fs::write(
            root.path().join(FILE_NAME),
            br#"{"schemaVersion":1,"current":"1.2.3","previous":null}"#,
        )?;
        assert_eq!(read(root.path())?, Pointer::new("1.2.3".into(), None));
        Ok(())
    }

    #[test]
    fn rejects_unknown_schema_and_unsafe_versions() -> TestResult {
        let root = tempfile::tempdir()?;
        for body in [
            r#"{"schemaVersion":2,"current":"1.0.0","previous":null}"#,
            r#"{"schemaVersion":1,"current":"../evil","previous":null}"#,
            r#"{"schemaVersion":1,"current":"1.0.0","previous":"a/b"}"#,
            "not json",
        ] {
            std::fs::write(root.path().join(FILE_NAME), body)?;
            assert!(read(root.path()).is_err(), "{body}");
        }
        assert!(read(&root.path().join("missing")).is_err());
        Ok(())
    }

    #[test]
    fn version_dir_strips_leading_v_and_rejects_paths() {
        assert_eq!(version_dir("v1.2.3"), Ok("1.2.3".to_owned()));
        assert_eq!(
            version_dir("1.2.3-rc.1+build"),
            Ok("1.2.3-rc.1+build".to_owned())
        );
        for bad in ["", "..", "a/b", "a\\b", ".hidden"] {
            assert!(version_dir(bad).is_err(), "{bad:?}");
        }
    }
    #[test]
    fn invalid_publication_preserves_current_pointer() -> TestResult {
        let root = tempfile::tempdir()?;
        let old = Pointer::new("1.0.0".into(), None);
        publish(root.path(), &old)?;
        assert!(publish(root.path(), &Pointer::new("../outside".into(), None)).is_err());
        assert_eq!(read(root.path())?, old);
        Ok(())
    }
}
