//! Port of `packages/machine-ops/src/files/identity-walk.ts` (senpi#7528).

use crate::errors::{MachineOpError, OpErrorCode};
use crate::files::identity_access::{
    IDENTITY_FILE_REFUSED, identity_directories, identity_files_for_native_search, is_identity,
    shared_home,
};
use crate::policy::filesystem::canonicalize_filesystem_path;
use crate::policy::gate::normalize_resolve;
use regex::Regex;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

fn inside(parent: &Path, path: &Path) -> bool {
    path.starts_with(parent)
}

fn push_unique(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !paths.contains(&path) {
        paths.push(path);
    }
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

pub struct IdentityWalk {
    pub start: PathBuf,
    pub dirs: Vec<PathBuf>,
    pub globs: Vec<String>,
}

impl IdentityWalk {
    pub fn hidden(&self, path: &Path) -> bool {
        self.dirs.iter().any(|dir| inside(dir, path))
    }

    /// Whether an enumerated entry must not be named: it lies in a protected directory, or it is an identity file, by
    /// name, through a link or as a hard link.
    pub(crate) async fn hides(&self, path: &Path) -> Result<bool, MachineOpError> {
        if self.hidden(path) {
            return Ok(true);
        }
        let canonical = canonicalize_filesystem_path(path).await?;
        Ok(self.hidden(&canonical) || is_identity(&canonical).await?)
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
    Ok(IdentityWalk { start, dirs, globs })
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
}
