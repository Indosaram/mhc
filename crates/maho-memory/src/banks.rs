//! Bank files and project scoping.
//!
//! Port of mnemopi `core/banks.ts` (`BankManager.getBankDbPath`, name validation, listing) and of
//! the coding-agent bank derivation in oh-my-pi `packages/coding-agent/src/mnemopi/config.ts`
//! (`computeMnemopiBankScope`, `projectBank`, `projectBankSegment`, `sanitizeBankName`,
//! `limitBankName`). The project hash is SHA-256 based (upstream uses Bun's hash), so bank names
//! are stable for mhc but not identical to oh-my-pi's.
use crate::store::sha256_hex16;
use std::path::{Path, PathBuf};

/// File name of every bank database.
pub const DB_FILENAME: &str = "mnemopi.db";
/// The global bank.
pub const DEFAULT_BANK: &str = "default";

/// How sessions map to banks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scoping {
    /// One shared bank for everything.
    Global,
    /// One bank per project; nothing shared.
    PerProject,
    /// Writes go to the project bank; recall also reads the global bank (the default).
    PerProjectTagged,
}

impl Scoping {
    /// `$MAHO_MEMORY_SCOPING`, else `PerProjectTagged`: the scoping every session of this process uses.
    pub fn from_env() -> Self {
        std::env::var("MAHO_MEMORY_SCOPING")
            .ok()
            .and_then(|value| Self::parse(&value))
            .unwrap_or(Self::PerProjectTagged)
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "global" => Some(Self::Global),
            "per-project" => Some(Self::PerProject),
            "per-project-tagged" => Some(Self::PerProjectTagged),
            _ => None,
        }
    }
}

/// The bank a session writes to and the banks it recalls from (write bank first).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BankScope {
    pub bank: String,
    pub recall_banks: Vec<String>,
}

/// Bank directory layout under one data directory.
#[derive(Clone, Debug)]
pub struct Banks {
    pub data_dir: PathBuf,
}

impl Banks {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
        }
    }

    /// `<data>/mnemopi.db` for the default bank, `<data>/banks/<name>/mnemopi.db` otherwise.
    pub fn db_path(&self, name: &str) -> Result<PathBuf, String> {
        let mut relative = Vec::with_capacity(3);
        if !name.is_empty() && name != DEFAULT_BANK {
            validate_name(name)?;
            relative.push("banks");
            relative.push(name);
        }
        relative.push(DB_FILENAME);
        reject_symlinks_under(&self.data_dir, &relative)
    }

    /// `default` plus every bank directory, sorted.
    pub fn list(&self) -> Vec<String> {
        let mut banks = vec![DEFAULT_BANK.to_owned()];
        if let Ok(dir) = reject_symlinks_under(&self.data_dir, &["banks"])
            && let Ok(entries) = std::fs::read_dir(dir)
        {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if entry.file_type().is_ok_and(|kind| kind.is_dir())
                    && name != DEFAULT_BANK
                    && self.db_path(&name).is_ok()
                {
                    banks.push(name);
                }
            }
        }
        banks.sort();
        banks
    }
}

/// Checks `root` itself and every component appended under it for symlinks, without walking
/// ancestors above `root` (such as `/var -> /private/var` on macOS or a symlinked home directory).
fn reject_symlinks_under(root: &Path, relative: &[&str]) -> Result<PathBuf, String> {
    let mut prefix = root.to_path_buf();
    reject_symlink_entry(&prefix)?;
    for component in relative {
        prefix.push(component);
        reject_symlink_entry(&prefix)?;
    }
    Ok(prefix)
}

fn reject_symlink_entry(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_symlink() => {
            Err(format!("symlink in memory bank path: {}", path.display()))
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

/// Bank names are 1-64 characters of `[A-Za-z0-9_-]`.
pub fn validate_name(name: &str) -> Result<(), String> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-');
    if valid {
        Ok(())
    } else {
        Err(format!(
            "invalid memory bank name '{name}' (use 1-64 letters, digits, '_' or '-')"
        ))
    }
}

fn base36(mut value: u64) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if value == 0 {
        return "0".into();
    }
    let mut out = Vec::new();
    while value > 0 {
        out.push(DIGITS[(value % 36) as usize]);
        value /= 36;
    }
    out.reverse();
    String::from_utf8_lossy(&out).into_owned()
}

fn short_hash(text: &str) -> String {
    let hex = sha256_hex16(text);
    base36(u64::from_str_radix(&hex, 16).unwrap_or_default())
}

fn limit_name(name: &str) -> String {
    if name.len() <= 64 {
        return name.to_owned();
    }
    let hash = short_hash(name);
    let prefix_len = 63usize.saturating_sub(hash.len()).max(1);
    let prefix: String = name.chars().take(prefix_len).collect();
    let prefix = prefix.trim_end_matches('-');
    let prefix = if prefix.is_empty() { "bank" } else { prefix };
    format!("{prefix}-{hash}")
}

/// Runs of characters outside `[A-Za-z0-9_-]` become `-`, outer dashes are trimmed, and the
/// result is clamped to 64 characters; `None` when nothing is left.
pub fn sanitize_name(value: &str) -> Option<String> {
    let mut out = String::new();
    let mut dash = false;
    for ch in value.trim().chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
            dash = false;
        } else if !dash {
            out.push('-');
            dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    (!trimmed.is_empty()).then(|| limit_name(trimmed))
}

/// The project bank of `cwd`: the remote-keyed memory identity of its repository
/// (`memory-engine.md` §2.1) when it has a usable `origin`, else [`path_bank`].
pub fn project_bank(cwd: &Path) -> String {
    crate::engine::derive_remote_identity(cwd, &crate::engine::FsLayoutProbe)
        .and_then(|identity| identity_bank(&identity))
        .unwrap_or_else(|| path_bank(cwd))
}

/// The recall bank of the memory identity `identity`: the project bank of a remote-keyed identity.
pub fn identity_bank(identity: &str) -> Option<String> {
    sanitize_name(identity).map(|name| limit_name(&name))
}

/// `<sanitized basename>-<hash of the absolute path>`, derived from `cwd` alone: the project bank
/// before banks were keyed by the remote, still read for recall (`MemoryContext::new`).
pub fn path_bank(cwd: &Path) -> String {
    let root = std::path::absolute(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let base = root
        .file_name()
        .and_then(|name| sanitize_name(&name.to_string_lossy()))
        .unwrap_or_else(|| DEFAULT_BANK.to_owned());
    limit_name(&format!("{base}-{}", short_hash(&root.to_string_lossy())))
}

/// Write and recall banks for a session in `cwd`.
pub fn bank_scope(scoping: Scoping, cwd: &Path) -> BankScope {
    match scoping {
        Scoping::Global => BankScope {
            bank: DEFAULT_BANK.into(),
            recall_banks: vec![DEFAULT_BANK.into()],
        },
        Scoping::PerProject => {
            let project = project_bank(cwd);
            BankScope {
                bank: project.clone(),
                recall_banks: vec![project],
            }
        }
        Scoping::PerProjectTagged => {
            let project = project_bank(cwd);
            BankScope {
                bank: project.clone(),
                recall_banks: vec![project, DEFAULT_BANK.into()],
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_follow_the_bank_layout() {
        let banks = Banks::new("/data");
        assert_eq!(
            banks.db_path("default").expect("path"),
            PathBuf::from("/data/mnemopi.db")
        );
        assert_eq!(
            banks.db_path("p1").expect("path"),
            PathBuf::from("/data/banks/p1/mnemopi.db")
        );
        assert!(banks.db_path("../x").is_err());
    }

    #[test]
    fn names_are_sanitized_and_limited() {
        assert_eq!(sanitize_name("  My Project!! "), Some("My-Project".into()));
        assert_eq!(sanitize_name("***"), None);
        let long = sanitize_name(&"a".repeat(100)).expect("name");
        assert!(long.len() <= 64);
        assert!(validate_name(&long).is_ok());
    }

    #[test]
    fn project_banks_are_stable_and_distinct() {
        let a = project_bank(Path::new("/work/app"));
        assert_eq!(a, project_bank(Path::new("/work/app")));
        assert!(a.starts_with("app-"));
        assert_ne!(a, project_bank(Path::new("/other/app")));
        assert!(validate_name(&a).is_ok());
    }

    #[test]
    fn tagged_scope_recalls_project_then_global() {
        let scope = bank_scope(Scoping::PerProjectTagged, Path::new("/work/app"));
        assert_eq!(scope.recall_banks.len(), 2);
        assert_eq!(scope.recall_banks[1], DEFAULT_BANK);
        assert_eq!(
            bank_scope(Scoping::Global, Path::new("/x")).bank,
            DEFAULT_BANK
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_ancestor_is_accepted_while_symlinks_inside_bank_tree_are_refused() {
        let dir = tempfile::tempdir().expect("dir");
        let real_parent = dir.path().join("real");
        let link_parent = dir.path().join("via-link");
        std::fs::create_dir_all(real_parent.join("mnemopi/banks/legit")).expect("dirs");
        std::os::unix::fs::symlink(&real_parent, &link_parent).expect("ancestor link");

        // A data directory reached through a symlinked ancestor (like `/var -> /private/var` on
        // macOS or a symlinked home directory) works normally.
        let banks = Banks::new(link_parent.join("mnemopi"));
        assert!(banks.db_path(DEFAULT_BANK).is_ok());
        assert!(banks.db_path("legit").is_ok());
        assert_eq!(banks.list(), vec!["default", "legit"]);

        // Symlinks inside the bank tree are refused.
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).expect("outside");
        std::fs::write(outside.join("victim.db"), b"x").expect("victim");

        let default_db = real_parent.join("mnemopi").join(DB_FILENAME);
        std::os::unix::fs::symlink(outside.join("victim.db"), &default_db).expect("db link");
        let err = banks
            .db_path(DEFAULT_BANK)
            .expect_err("symlinked default db must be refused");
        assert!(err.contains("symlink in memory bank path"), "{err}");
        std::fs::remove_file(&default_db).expect("remove db link");

        std::os::unix::fs::symlink(&outside, real_parent.join("mnemopi/banks/evil"))
            .expect("bank dir link");
        let err = banks
            .db_path("evil")
            .expect_err("symlinked bank dir must be refused");
        assert!(err.contains("symlink in memory bank path"), "{err}");
        assert!(!banks.list().contains(&"evil".to_owned()));

        let nested_db = real_parent.join("mnemopi/banks/legit").join(DB_FILENAME);
        std::os::unix::fs::symlink(outside.join("victim.db"), &nested_db).expect("nested db link");
        let err = banks
            .db_path("legit")
            .expect_err("symlinked nested db must be refused");
        assert!(err.contains("symlink in memory bank path"), "{err}");

        // A symlinked `banks` directory itself is refused.
        std::fs::remove_dir_all(real_parent.join("mnemopi/banks")).expect("rm banks");
        std::os::unix::fs::symlink(&outside, real_parent.join("mnemopi/banks"))
            .expect("banks link");
        let err = banks
            .db_path("legit")
            .expect_err("symlinked banks dir must be refused");
        assert!(err.contains("symlink in memory bank path"), "{err}");
        assert_eq!(banks.list(), vec!["default"]);

        // A symlink at `data_dir` itself is refused.
        let linked_root = dir.path().join("linked-root");
        std::os::unix::fs::symlink(&outside, &linked_root).expect("root link");
        let err = Banks::new(&linked_root)
            .db_path(DEFAULT_BANK)
            .expect_err("symlinked data_dir must be refused");
        assert!(err.contains("symlink in memory bank path"), "{err}");
    }
}
