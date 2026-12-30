//! Project skill path authorization, canonical-root allowlists, symlink containment,
//! and descriptor-checked reads.
//!
//! Port of senpi `packages/coding-agent/src/core/skill-access.ts`.

use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::diagnostics::ResourceDiagnostic;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SkillProvenanceKind {
    User,
    ProjectAuto,
    ProjectSelected,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillProvenance {
    pub kind: SkillProvenanceKind,
    pub selected_root: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillAllowedSet {
    pub roots: Vec<String>,
    pub files: Vec<String>,
    pub digest: String,
}

pub fn skill_project_root(cwd: &Path) -> PathBuf {
    let resolved = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let mut current = resolved.as_path();
    loop {
        if current.join(".git").exists() {
            return current.to_path_buf();
        }
        match current.parent() {
            Some(parent) if parent != current => current = parent,
            _ => return resolved,
        }
    }
}

pub fn inside_skill_root(path: &Path, root: &Path) -> bool {
    path == root || path.starts_with(root)
}

/// A canonicalizer shared by one discovery pass (senpi `SkillWalkOptions.realpath`).
pub type RealpathFn = std::sync::Arc<dyn Fn(&Path) -> std::io::Result<PathBuf> + Send + Sync>;

/// A realpath that remembers each answer for the life of the returned closure: authority scans are linear
/// in the number of directories instead of canonicalizing a path once per probe.
pub fn memoized_realpath() -> RealpathFn {
    memoize_realpath(|path: &Path| std::fs::canonicalize(path))
}

/// Wraps `canonicalize` so each distinct path reaches it at most once (errors are not remembered).
fn memoize_realpath(
    canonicalize: impl Fn(&Path) -> std::io::Result<PathBuf> + Send + Sync + 'static,
) -> RealpathFn {
    let memo: std::sync::Mutex<std::collections::HashMap<PathBuf, PathBuf>> =
        std::sync::Mutex::default();
    std::sync::Arc::new(move |path: &Path| {
        let mut memo = memo
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(canonical) = memo.get(path) {
            return Ok(canonical.clone());
        }
        let canonical = canonicalize(path)?;
        memo.insert(path.to_path_buf(), canonical.clone());
        Ok(canonical)
    })
}

pub fn build_skill_allowed_set(sources: &[PathBuf]) -> SkillAllowedSet {
    let mut roots = BTreeSet::new();
    let mut files = BTreeSet::new();
    let realpath = memoized_realpath();
    let unique_sources: BTreeSet<&PathBuf> = sources.iter().collect();

    for source in unique_sources {
        let canonical = match realpath(source) {
            Ok(c) => c,
            Err(_) => continue,
        };
        if canonical.is_file() {
            files.insert(canonical.to_string_lossy().into_owned());
        } else if canonical.is_dir() {
            roots.insert(canonical.to_string_lossy().into_owned());
        }
    }

    let allowed_roots: Vec<String> = roots.into_iter().collect();
    let allowed_files: Vec<String> = files.into_iter().collect();

    let mut hasher = Sha256::new();
    let serialized = serde_json::to_string(&(&allowed_roots, &allowed_files)).unwrap_or_default();
    hasher.update(serialized.as_bytes());
    let digest = format!("{:x}", hasher.finalize());

    SkillAllowedSet {
        roots: allowed_roots,
        files: allowed_files,
        digest,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockedSkillLinkError {
    pub message: String,
    pub diagnostic: Box<ResourceDiagnostic>,
}

impl BlockedSkillLinkError {
    pub fn new(path: &Path, target: &Path) -> Self {
        let display = |p: &Path| -> String {
            let home = crate::config::home_dir_path();
            if inside_skill_root(p, &home)
                && let Ok(stripped) = p.strip_prefix(&home)
            {
                return format!("~{}{}", std::path::MAIN_SEPARATOR, stripped.display());
            }
            p.display().to_string()
        };
        let msg = format!(
            "Blocked skill link outside the project: {} -> {}. Add the target folder to your user skills settings to allow it.",
            display(path),
            display(target)
        );
        let diag = ResourceDiagnostic {
            category: Some("skill-link-blocked".into()),
            diagnostic_type: crate::diagnostics::ResourceDiagnosticType::Warning,
            message: msg.clone(),
            path: Some(path.to_string_lossy().into_owned()),
            collision: None,
        };
        Self {
            message: msg,
            diagnostic: Box::new(diag),
        }
    }
}

impl std::fmt::Display for BlockedSkillLinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for BlockedSkillLinkError {}

/// Fast-path containment check against an already-canonical absolute root string.
///
/// Because `canonical` was just returned by `std::fs::canonicalize`, it exists on disk right now
/// and has no symlink, `.`, or `..` components. Any exact or strict component prefix of `canonical`
/// spelled in canonical form therefore also exists on disk with no symlinks and canonicalizes to
/// itself. Non-canonical spellings (relative paths, trailing separators, duplicate separators, `.`)
/// return `false` so callers fall back to `std::fs::canonicalize`.
fn inside_canonical_root_fast(canonical: &Path, root: &str) -> bool {
    let root_path = Path::new(root);
    if !root_path.is_absolute() {
        return false;
    }
    if root.len() > 1 && root.ends_with(std::path::MAIN_SEPARATOR) {
        return false;
    }
    if root.contains("//") || root.ends_with("/.") || root.contains("/./") {
        return false;
    }
    inside_skill_root(canonical, root_path)
}

pub fn authorize_skill_path(
    path: &Path,
    provenance: Option<&SkillProvenance>,
    allowed: &SkillAllowedSet,
    directory: bool,
) -> Result<PathBuf, BlockedSkillLinkError> {
    if provenance.is_none() || matches!(provenance.map(|p| p.kind), Some(SkillProvenanceKind::User))
    {
        return Ok(path.to_path_buf());
    }

    let Some(prov) = provenance else {
        return Ok(path.to_path_buf());
    };
    let canonical = match std::fs::canonicalize(path) {
        Ok(c) => c,
        Err(_) => {
            return Err(BlockedSkillLinkError::new(
                path,
                Path::new("unresolvable target"),
            ));
        }
    };

    // PERF-DIVERGENCE(senpi packages/coding-agent/src/core/skill-access.ts): upstream collects and
    // re-canonicalizes `project_root`, `selected_root`, and every entry in `allowed.roots` before
    // testing containment, causing O(skills * allowed_roots) `canonicalize` calls per walk. We
    // short-circuit on each root in order and check already-canonical root prefixes without syscalls
    // before falling back to `std::fs::canonicalize` for any non-canonical root spelling. Every
    // candidate path is still freshly canonicalized and no root canonicalization is cached across
    // calls, so allow/deny decisions and diagnostics are identical.
    if let Some(ref pr) = prov.project_root
        && (inside_canonical_root_fast(&canonical, pr)
            || std::fs::canonicalize(pr).is_ok_and(|c| inside_skill_root(&canonical, &c)))
    {
        return Ok(canonical);
    }
    if prov.kind == SkillProvenanceKind::ProjectSelected
        && (inside_canonical_root_fast(&canonical, &prov.selected_root)
            || std::fs::canonicalize(&prov.selected_root)
                .is_ok_and(|c| inside_skill_root(&canonical, &c)))
    {
        return Ok(canonical);
    }
    if allowed
        .roots
        .iter()
        .any(|root| inside_canonical_root_fast(&canonical, root))
    {
        return Ok(canonical);
    }
    if allowed
        .roots
        .iter()
        .any(|root| std::fs::canonicalize(root).is_ok_and(|c| inside_skill_root(&canonical, &c)))
    {
        return Ok(canonical);
    }

    let canonical_str = canonical.to_string_lossy();
    if allowed.files.iter().any(|f| f == canonical_str.as_ref()) {
        return Ok(canonical);
    }

    if directory
        && allowed
            .files
            .iter()
            .any(|f| inside_skill_root(Path::new(f), &canonical))
    {
        return Ok(canonical);
    }

    Err(BlockedSkillLinkError::new(path, &canonical))
}

pub fn read_skill_file_checked(
    path: &Path,
    provenance: Option<&SkillProvenance>,
    allowed: &SkillAllowedSet,
) -> Result<String, BlockedSkillLinkError> {
    if provenance.is_none() || matches!(provenance.map(|p| p.kind), Some(SkillProvenanceKind::User))
    {
        return std::fs::read_to_string(path).map_err(|_| BlockedSkillLinkError::new(path, path));
    }

    let canonical = authorize_skill_path(path, provenance, allowed, false)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let expected = std::fs::symlink_metadata(&canonical)
            .map_err(|_| BlockedSkillLinkError::new(path, &canonical))?;
        if !expected.is_file() {
            return Err(BlockedSkillLinkError::new(path, &canonical));
        }

        use std::os::unix::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(&canonical)
            .map_err(|_| BlockedSkillLinkError::new(path, &canonical))?;
        let opened = file
            .metadata()
            .map_err(|_| BlockedSkillLinkError::new(path, &canonical))?;

        if !opened.is_file() || opened.dev() != expected.dev() || opened.ino() != expected.ino() {
            return Err(BlockedSkillLinkError::new(path, &canonical));
        }

        use std::io::Read;
        let mut reader = std::io::BufReader::new(file);
        let mut content = String::new();
        reader
            .read_to_string(&mut content)
            .map_err(|_| BlockedSkillLinkError::new(path, &canonical))?;
        Ok(content)
    }

    #[cfg(not(unix))]
    {
        let expected = std::fs::symlink_metadata(&canonical)
            .map_err(|_| BlockedSkillLinkError::new(path, &canonical))?;
        if !expected.is_file() {
            return Err(BlockedSkillLinkError::new(path, &canonical));
        }
        std::fs::read_to_string(&canonical)
            .map_err(|_| BlockedSkillLinkError::new(path, &canonical))
    }
}

pub fn select_skill_root(
    root: &str,
    scope: crate::source_info::SourceScope,
    cwd: &str,
    selected: bool,
) -> SkillProvenance {
    let spelled = PathBuf::from(crate::paths::lexical_resolve(root));
    let repository = skill_project_root(Path::new(cwd));
    let owner = spelled.parent().and_then(Path::parent);
    let ancestor = spelled.file_name().is_some_and(|name| name == "skills")
        && spelled
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| [".agents", ".senpi", ".pi"].iter().any(|s| name == *s))
        && owner.is_some_and(|owner| Path::new(cwd).starts_with(owner));
    let project_root = if !selected && ancestor && !spelled.starts_with(&repository) {
        owner.unwrap_or(&repository).to_string_lossy().into()
    } else {
        repository.to_string_lossy().into()
    };
    SkillProvenance {
        kind: if scope == crate::source_info::SourceScope::Project {
            if selected {
                SkillProvenanceKind::ProjectSelected
            } else {
                SkillProvenanceKind::ProjectAuto
            }
        } else {
            SkillProvenanceKind::User
        },
        selected_root: root.into(),
        project_root: Some(project_root),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_provenance_permits_any_path() {
        let path = Path::new("/any/path/SKILL.md");
        let prov = SkillProvenance {
            kind: SkillProvenanceKind::User,
            selected_root: "/any".into(),
            project_root: None,
        };
        let allowed = SkillAllowedSet::default();
        assert_eq!(
            authorize_skill_path(path, Some(&prov), &allowed, false).unwrap(),
            path
        );
    }

    #[test]
    fn inside_root_checks() {
        assert!(inside_skill_root(Path::new("/a/b/c"), Path::new("/a/b")));
        assert!(inside_skill_root(Path::new("/a/b"), Path::new("/a/b")));
        assert!(!inside_skill_root(Path::new("/a/other"), Path::new("/a/b")));
    }

    #[test]
    fn memoized_realpath_canonicalizes_each_path_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        std::fs::create_dir_all(&first).expect("mkdir");
        std::fs::create_dir_all(&second).expect("mkdir");
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::<PathBuf>::new()));
        let counted = calls.clone();
        let realpath = memoize_realpath(move |path: &Path| {
            counted.lock().expect("calls").push(path.to_path_buf());
            std::fs::canonicalize(path)
        });
        for path in [&first, &second, &first, &second, &first] {
            assert_eq!(
                realpath(path).expect("realpath"),
                std::fs::canonicalize(path).expect("canonical")
            );
        }
        assert_eq!(
            *calls.lock().expect("calls"),
            [first.clone(), second.clone()]
        );
        assert!(realpath(&dir.path().join("missing")).is_err());
        assert!(realpath(&dir.path().join("missing")).is_err());
        assert_eq!(calls.lock().expect("calls").len(), 4);
    }

    /// Previous unoptimized implementation retained in tests for parity checks and in-one-run
    /// before/after benchmarking.
    fn authorize_skill_path_legacy(
        path: &Path,
        provenance: Option<&SkillProvenance>,
        allowed: &SkillAllowedSet,
        directory: bool,
    ) -> Result<PathBuf, BlockedSkillLinkError> {
        if provenance.is_none()
            || matches!(provenance.map(|p| p.kind), Some(SkillProvenanceKind::User))
        {
            return Ok(path.to_path_buf());
        }

        let Some(prov) = provenance else {
            return Ok(path.to_path_buf());
        };
        let canonical = match std::fs::canonicalize(path) {
            Ok(c) => c,
            Err(_) => {
                return Err(BlockedSkillLinkError::new(
                    path,
                    Path::new("unresolvable target"),
                ));
            }
        };

        let mut allowed_roots = Vec::new();
        if let Some(ref pr) = prov.project_root
            && let Ok(c) = std::fs::canonicalize(pr)
        {
            allowed_roots.push(c);
        }
        if prov.kind == SkillProvenanceKind::ProjectSelected
            && let Ok(c) = std::fs::canonicalize(&prov.selected_root)
        {
            allowed_roots.push(c);
        }
        for root in &allowed.roots {
            if let Ok(c) = std::fs::canonicalize(root) {
                allowed_roots.push(c);
            }
        }

        if allowed_roots
            .iter()
            .any(|root| inside_skill_root(&canonical, root))
        {
            return Ok(canonical);
        }

        let canonical_str = canonical.to_string_lossy();
        if allowed.files.iter().any(|f| f == canonical_str.as_ref()) {
            return Ok(canonical);
        }

        if directory
            && allowed
                .files
                .iter()
                .any(|f| inside_skill_root(Path::new(f), &canonical))
        {
            return Ok(canonical);
        }

        Err(BlockedSkillLinkError::new(path, &canonical))
    }

    #[test]
    fn authorize_skill_path_matches_legacy_across_root_and_file_cases() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let project = tmp.path().join("project");
        let selected = tmp.path().join("selected");
        let user_root = tmp.path().join("user_root");
        let external = tmp.path().join("external");
        let allowed_file_dir = tmp.path().join("allowed_file_dir");
        for dir in [
            &project,
            &selected,
            &user_root,
            &external,
            &allowed_file_dir,
        ] {
            std::fs::create_dir_all(dir).expect("mkdir");
        }

        let proj_skill = project.join("SKILL.md");
        let sel_skill = selected.join("SKILL.md");
        let user_skill = user_root.join("SKILL.md");
        let ext_skill = external.join("SKILL.md");
        let single_file = allowed_file_dir.join("SKILL.md");
        for file in [
            &proj_skill,
            &sel_skill,
            &user_skill,
            &ext_skill,
            &single_file,
        ] {
            std::fs::write(file, "content").expect("write");
        }

        let canonical_project = std::fs::canonicalize(&project).expect("canonical project");
        let allowed = build_skill_allowed_set(&[user_root.clone(), single_file.clone()]);

        let prov_auto = SkillProvenance {
            kind: SkillProvenanceKind::ProjectAuto,
            selected_root: selected.to_string_lossy().into_owned(),
            project_root: Some(canonical_project.to_string_lossy().into_owned()),
        };
        let prov_selected = SkillProvenance {
            kind: SkillProvenanceKind::ProjectSelected,
            selected_root: selected.to_string_lossy().into_owned(),
            project_root: Some(canonical_project.to_string_lossy().into_owned()),
        };

        let missing = project.join("does-not-exist");
        let cases: Vec<(&Path, Option<&SkillProvenance>, &SkillAllowedSet, bool)> = vec![
            (&proj_skill, Some(&prov_auto), &allowed, false),
            (&sel_skill, Some(&prov_auto), &allowed, false),
            (&sel_skill, Some(&prov_selected), &allowed, false),
            (&user_skill, Some(&prov_auto), &allowed, false),
            (&ext_skill, Some(&prov_auto), &allowed, false),
            (&single_file, Some(&prov_auto), &allowed, false),
            (&allowed_file_dir, Some(&prov_auto), &allowed, true),
            (&allowed_file_dir, Some(&prov_auto), &allowed, false),
            (&missing, Some(&prov_auto), &allowed, false),
            (&ext_skill, None, &allowed, false),
        ];

        for (path, prov, set, is_dir) in cases {
            assert_eq!(
                authorize_skill_path(path, prov, set, is_dir),
                authorize_skill_path_legacy(path, prov, set, is_dir),
                "mismatch for path={} is_dir={is_dir}",
                path.display()
            );
        }

        // Edge cases: empty root, trailing slash on a regular file, and `/./` spelling.
        let canonical_ext_skill = std::fs::canonicalize(&ext_skill).expect("canonical ext_skill");
        let weird_allowed = SkillAllowedSet {
            roots: vec![
                String::new(),
                format!("{}/", canonical_ext_skill.display()),
                format!("{}/.", canonical_ext_skill.display()),
            ],
            files: Vec::new(),
            digest: String::new(),
        };
        let prov_no_proj = SkillProvenance {
            kind: SkillProvenanceKind::ProjectAuto,
            selected_root: String::new(),
            project_root: None,
        };
        assert_eq!(
            authorize_skill_path(&ext_skill, Some(&prov_no_proj), &weird_allowed, false),
            authorize_skill_path_legacy(&ext_skill, Some(&prov_no_proj), &weird_allowed, false),
        );
    }

    #[cfg(unix)]
    #[test]
    fn authorize_skill_path_symlink_retarget_deletion_and_recreation() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let project = tmp.path().join("project");
        let user_allowed = tmp.path().join("user_allowed");
        let forbidden = tmp.path().join("forbidden");
        let target_a = tmp.path().join("target_a");
        let target_b = tmp.path().join("target_b");
        for dir in [&project, &user_allowed, &forbidden, &target_a, &target_b] {
            std::fs::create_dir_all(dir).expect("mkdir");
        }

        let allowed_file = user_allowed.join("SKILL.md");
        let forbidden_file = forbidden.join("SKILL.md");
        let target_a_file = target_a.join("SKILL.md");
        let target_b_file = target_b.join("SKILL.md");
        for file in [
            &allowed_file,
            &forbidden_file,
            &target_a_file,
            &target_b_file,
        ] {
            std::fs::write(file, "content").expect("write");
        }

        let allowed = build_skill_allowed_set(std::slice::from_ref(&user_allowed));
        let prov = SkillProvenance {
            kind: SkillProvenanceKind::ProjectAuto,
            selected_root: project.to_string_lossy().into_owned(),
            project_root: Some(
                std::fs::canonicalize(&project)
                    .expect("canonical project")
                    .to_string_lossy()
                    .into_owned(),
            ),
        };

        // 1. Skill symlink retarget, deletion, and re-creation.
        let link = project.join("linked-skill.md");
        symlink(&allowed_file, &link).expect("symlink allowed");
        assert!(authorize_skill_path(&link, Some(&prov), &allowed, false).is_ok());
        assert_eq!(
            authorize_skill_path(&link, Some(&prov), &allowed, false),
            authorize_skill_path_legacy(&link, Some(&prov), &allowed, false),
        );

        // Retarget symlink to forbidden directory: must deny.
        std::fs::remove_file(&link).expect("unlink");
        symlink(&forbidden_file, &link).expect("symlink forbidden");
        assert!(authorize_skill_path(&link, Some(&prov), &allowed, false).is_err());
        assert_eq!(
            authorize_skill_path(&link, Some(&prov), &allowed, false),
            authorize_skill_path_legacy(&link, Some(&prov), &allowed, false),
        );

        // Delete symlink: must deny as unresolvable.
        std::fs::remove_file(&link).expect("unlink");
        assert!(authorize_skill_path(&link, Some(&prov), &allowed, false).is_err());
        assert_eq!(
            authorize_skill_path(&link, Some(&prov), &allowed, false),
            authorize_skill_path_legacy(&link, Some(&prov), &allowed, false),
        );

        // Re-create symlink back to allowed target: must allow.
        symlink(&allowed_file, &link).expect("symlink allowed again");
        assert!(authorize_skill_path(&link, Some(&prov), &allowed, false).is_ok());
        assert_eq!(
            authorize_skill_path(&link, Some(&prov), &allowed, false),
            authorize_skill_path_legacy(&link, Some(&prov), &allowed, false),
        );

        // 2. Root symlink retarget, deletion, and re-creation (manually constructed root symlink).
        let root_link = tmp.path().join("root_link");
        symlink(&target_a, &root_link).expect("symlink root_link -> target_a");
        let manual_allowed = SkillAllowedSet {
            roots: vec![root_link.to_string_lossy().into_owned()],
            files: Vec::new(),
            digest: String::new(),
        };
        let prov_with_link_root = SkillProvenance {
            kind: SkillProvenanceKind::ProjectSelected,
            selected_root: root_link.to_string_lossy().into_owned(),
            project_root: None,
        };

        let prov_link = Some(&prov_with_link_root);
        assert!(authorize_skill_path(&target_a_file, prov_link, &manual_allowed, false).is_ok());
        assert!(authorize_skill_path(&target_b_file, prov_link, &manual_allowed, false).is_err());

        // Retarget root_link from target_a to target_b: target_a must now be denied!
        std::fs::remove_file(&root_link).expect("unlink root_link");
        symlink(&target_b, &root_link).expect("symlink root_link -> target_b");
        assert!(authorize_skill_path(&target_a_file, prov_link, &manual_allowed, false).is_err());
        assert!(authorize_skill_path(&target_b_file, prov_link, &manual_allowed, false).is_ok());
        assert_eq!(
            authorize_skill_path(&target_a_file, prov_link, &manual_allowed, false),
            authorize_skill_path_legacy(&target_a_file, prov_link, &manual_allowed, false),
        );
        assert_eq!(
            authorize_skill_path(&target_b_file, prov_link, &manual_allowed, false),
            authorize_skill_path_legacy(&target_b_file, prov_link, &manual_allowed, false),
        );

        // Delete root_link: both must be denied.
        std::fs::remove_file(&root_link).expect("unlink root_link");
        assert!(authorize_skill_path(&target_a_file, prov_link, &manual_allowed, false).is_err());
        assert!(authorize_skill_path(&target_b_file, prov_link, &manual_allowed, false).is_err());

        // Re-create root_link as a symlink back to target_a.
        symlink(&target_a, &root_link).expect("recreate root_link -> target_a");
        assert!(authorize_skill_path(&target_a_file, prov_link, &manual_allowed, false).is_ok());
        assert!(authorize_skill_path(&target_b_file, prov_link, &manual_allowed, false).is_err());

        // 3. Previously real directory in `allowed.roots` deleted and replaced with a symlink.
        let mutable_root = tmp.path().join("mutable_root");
        std::fs::create_dir_all(&mutable_root).expect("mkdir mutable_root");
        let mutable_set = build_skill_allowed_set(std::slice::from_ref(&mutable_root));
        let prov_no_root = SkillProvenance {
            kind: SkillProvenanceKind::ProjectAuto,
            selected_root: String::new(),
            project_root: None,
        };
        std::fs::remove_dir_all(&mutable_root).expect("rmdir mutable_root");
        symlink(&target_b, &mutable_root).expect("replace dir with symlink");
        assert_eq!(
            authorize_skill_path(&target_b_file, Some(&prov_no_root), &mutable_set, false),
            authorize_skill_path_legacy(&target_b_file, Some(&prov_no_root), &mutable_set, false),
        );
        assert_eq!(
            authorize_skill_path(&target_a_file, Some(&prov_no_root), &mutable_set, false),
            authorize_skill_path_legacy(&target_a_file, Some(&prov_no_root), &mutable_set, false),
        );
    }

    #[test]
    #[ignore]
    fn bench_skill_access_canonicalize_storm() {
        use std::collections::HashMap;
        use std::time::Instant;

        let scales = [(5usize, 10usize), (50, 100), (200, 200)];
        for (user_root_count, proj_skill_count) in scales {
            let tmp = tempfile::tempdir().expect("tempdir");
            let project = tmp.path().join("project");
            std::fs::create_dir_all(project.join(".git")).expect("mkdir .git");
            let skills_root = project.join(".agents").join("skills");
            std::fs::create_dir_all(&skills_root).expect("mkdir skills_root");

            let mut user_skill_roots = Vec::with_capacity(user_root_count);
            for i in 0..user_root_count {
                let uroot = tmp.path().join("user_roots").join(format!("root-{i:04}"));
                std::fs::create_dir_all(&uroot).expect("mkdir user root");
                user_skill_roots.push(uroot.to_string_lossy().into_owned());
            }

            let mut auth_paths = Vec::with_capacity(proj_skill_count * 2);
            for i in 0..proj_skill_count {
                let sdir = skills_root.join(format!("skill-{i:04}"));
                std::fs::create_dir_all(&sdir).expect("mkdir skill dir");
                let sfile = sdir.join("SKILL.md");
                std::fs::write(
                    &sfile,
                    format!("---\nname: skill-{i:04}\ndescription: test skill {i}\n---\nbody\n"),
                )
                .expect("write SKILL.md");
                auth_paths.push((sdir, true));
                auth_paths.push((sfile, false));
            }

            let prov = SkillProvenance {
                kind: SkillProvenanceKind::ProjectAuto,
                selected_root: skills_root.to_string_lossy().into_owned(),
                project_root: Some(project.to_string_lossy().into_owned()),
            };
            let allowed = build_skill_allowed_set(
                &user_skill_roots
                    .iter()
                    .map(PathBuf::from)
                    .collect::<Vec<_>>(),
            );

            let mut provenance_by_path = HashMap::new();
            provenance_by_path.insert(skills_root.to_string_lossy().into_owned(), prov.clone());
            let opts = crate::skills::LoadSkillsOptions {
                cwd: project.to_string_lossy().into_owned(),
                agent_dir: tmp.path().join("agent").to_string_lossy().into_owned(),
                skill_paths: vec![skills_root.to_string_lossy().into_owned()],
                include_defaults: false,
            };

            // Warmup
            let res = crate::skills::load_skills_with_provenance(
                &opts,
                &provenance_by_path,
                &user_skill_roots,
            );
            assert_eq!(res.skills.len(), proj_skill_count);

            let iters = 3;
            let t0 = Instant::now();
            for _ in 0..iters {
                let res = crate::skills::load_skills_with_provenance(
                    &opts,
                    &provenance_by_path,
                    &user_skill_roots,
                );
                assert_eq!(res.skills.len(), proj_skill_count);
            }
            let e2e_ms = t0.elapsed().as_secs_f64() * 1000.0 / f64::from(iters);

            let t1 = Instant::now();
            for _ in 0..iters {
                for (p, is_dir) in &auth_paths {
                    let ok = authorize_skill_path_legacy(p, Some(&prov), &allowed, *is_dir).is_ok();
                    assert!(ok);
                }
            }
            let auth_before_ms = t1.elapsed().as_secs_f64() * 1000.0 / f64::from(iters);

            let t2 = Instant::now();
            for _ in 0..iters {
                for (p, is_dir) in &auth_paths {
                    let ok = authorize_skill_path(p, Some(&prov), &allowed, *is_dir).is_ok();
                    assert!(ok);
                }
            }
            let auth_after_ms = t2.elapsed().as_secs_f64() * 1000.0 / f64::from(iters);

            eprintln!(
                "scale={user_root_count}x{proj_skill_count} e2e_after={e2e_ms:.3}ms auth_before={auth_before_ms:.3}ms auth_after={auth_after_ms:.3}ms auth_speedup={:.1}x",
                auth_before_ms / auth_after_ms.max(1e-9)
            );
        }
    }
}
