//! Project scope: notes of other projects the session touches.
//!
//! Behaviour spec: `docs/cleanroom/specs/memory-surface.md` §6.5. When the agent reads, edits or
//! writes a file that belongs to a directory with its own memory store, that project is
//! "touched": the first touch sends the agent a hidden list of the project's notes
//! (`memory.project_scope.nudge`), and the most recently touched projects join the advisor's
//! candidates (`memory.project_scope.recall`).
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use maho_ext_api::{CustomMessage, ToolContent};
use serde_json::{Value, json};

use crate::engine::MemoryStore;
use crate::git_layout::resolve_from;

/// The hidden steer message listing a touched project's notes (an interface fact).
pub const PROJECT_MESSAGE_TYPE: &str = "omo-memory:project";

const NOTICE_NOTES: usize = 25;
const RECALL_PROJECTS: usize = 4;
const FILE_TOOLS: [&str; 3] = ["read", "edit", "write"];
const PATH_KEYS: [&str; 3] = ["path", "file_path", "filePath"];

/// A project the session touched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Touched {
    pub identity: String,
    pub repo: PathBuf,
}

/// The file a `read`, `edit` or `write` call names.
pub fn file_of(tool: &str, args: &Value) -> Option<PathBuf> {
    if !FILE_TOOLS.contains(&tool) {
        return None;
    }
    PATH_KEYS
        .iter()
        .find_map(|key| args.get(*key).and_then(Value::as_str))
        .filter(|path| !path.trim().is_empty())
        .map(PathBuf::from)
}

fn is_git_dir(dir: &Path) -> bool {
    dir.join(".git").exists()
}

/// Directory symlinks in the first two levels of a non-git working directory, as
/// `(link, canonical target)`, skipping links to the working directory, home or the memory root.
pub fn symlink_roots(cwd: &Path, home: &Path, memory_root: &Path) -> Vec<(PathBuf, PathBuf)> {
    if is_git_dir(cwd) {
        return Vec::new();
    }
    let canonical = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let skipped = [canonical(cwd), canonical(home), canonical(memory_root)];
    let mut links = Vec::new();
    let mut level = vec![cwd.to_path_buf()];
    for _ in 0..2 {
        let mut next = Vec::new();
        for dir in &level {
            let Ok(listing) = std::fs::read_dir(dir) else {
                continue;
            };
            for entry in listing.flatten() {
                let path = entry.path();
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if kind.is_symlink() {
                    if let Ok(target) = path.canonicalize()
                        && target.is_dir()
                        && !skipped.contains(&target)
                    {
                        links.push((path, target));
                    }
                } else if kind.is_dir() {
                    next.push(path);
                }
            }
        }
        level = next;
    }
    links
}

/// The touched project a file belongs to: walking from the file's directory up to (not
/// including) the session's working directory, the first directory whose identity differs from
/// the session's bound identity and has a store. A path through one of `links` is followed to the
/// link's target, whose directories are walked up to and including the target.
pub fn touched_project(
    file: &Path,
    cwd: &Path,
    bound: &str,
    memory_root: &Path,
    view: &Value,
    links: &[(PathBuf, PathBuf)],
) -> Option<Touched> {
    let file = if file.is_absolute() {
        file.to_path_buf()
    } else {
        cwd.join(file)
    };
    let dir = file.parent()?.to_path_buf();
    let through_link = links.iter().find_map(|(link, target)| {
        dir.strip_prefix(link)
            .ok()
            .map(|rest| (resolve_from(target, rest), target.clone()))
            .or_else(|| {
                dir.starts_with(target)
                    .then(|| (dir.clone(), target.clone()))
            })
    });
    let (start, boundary) = match through_link {
        Some((start, target)) => (start, target.parent().map(Path::to_path_buf)),
        None if dir.starts_with(cwd) => (dir, Some(cwd.to_path_buf())),
        None => return None,
    };
    let mut current = start.as_path();
    loop {
        if boundary.as_deref() == Some(current) {
            return None;
        }
        let identity = crate::engine::identity_for(view, current);
        if identity != bound {
            let store = MemoryStore::new(memory_root, &identity);
            if store.paths.repo.is_dir() {
                return Some(Touched {
                    identity,
                    repo: store.paths.repo,
                });
            }
        }
        current = current.parent()?;
        if boundary
            .as_deref()
            .is_some_and(|boundary| !current.starts_with(boundary))
        {
            return None;
        }
    }
}

/// Which projects a session touched and which it was already told about.
#[derive(Debug, Default)]
pub struct ProjectScope {
    recent: Vec<String>,
    noticed: BTreeSet<String>,
}

impl ProjectScope {
    /// Record a touch; true the first time since the session start or the last compaction.
    pub fn touch(&mut self, identity: &str) -> bool {
        self.recent.retain(|known| known != identity);
        self.recent.insert(0, identity.to_owned());
        self.noticed.insert(identity.to_owned())
    }

    /// After a compaction the next touch of each project counts as the first again.
    pub fn reset_notices(&mut self) {
        self.noticed.clear();
    }

    /// The most recently touched projects, newest first, at most four.
    pub fn recent(&self) -> Vec<String> {
        self.recent.iter().take(RECALL_PROJECTS).cloned().collect()
    }
}

/// The hidden message naming a touched project's notes and repository, redacted.
pub fn notice_message(touched: &Touched, memory_root: &Path) -> CustomMessage {
    let store = MemoryStore::new(memory_root, &touched.identity);
    let notes = crate::recall_helper::notes_of(&store, None);
    let mut text = format!(
        "<project_memory>\nThis session just touched files of another project that keeps its \
         own memory ({}) in {}. Its notes, which can be opened with the ordinary file tools:\n",
        touched.identity,
        touched.repo.display()
    );
    for note in notes.iter().take(NOTICE_NOTES) {
        text.push_str(&format!("- {} — {}\n", note.key, note.description));
    }
    if notes.len() > NOTICE_NOTES {
        text.push_str(&format!("- ...and {} more\n", notes.len() - NOTICE_NOTES));
    }
    text.push_str("</project_memory>");
    CustomMessage {
        custom_type: PROJECT_MESSAGE_TYPE.to_owned(),
        content: vec![ToolContent::text(
            crate::redact::redact_secret_like_material(&text),
        )],
        display: false,
        details: Some(json!({"identity": touched.identity})),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_read_edit_and_write_name_a_file() {
        assert_eq!(
            file_of("read", &json!({"path": "src/a.rs"})),
            Some(PathBuf::from("src/a.rs"))
        );
        assert_eq!(
            file_of("edit", &json!({"filePath": "/x/b.rs"})),
            Some(PathBuf::from("/x/b.rs"))
        );
        assert_eq!(file_of("bash", &json!({"path": "src/a.rs"})), None);
    }

    #[test]
    fn a_subproject_with_its_own_store_is_noticed_once() {
        let dir = tempfile::tempdir().expect("dir");
        let root = dir.path().join("memory");
        let work = dir.path().join("w");
        let sub = work.join("sub");
        std::fs::create_dir_all(&sub).expect("sub");
        let view = json!({});
        let bound = crate::engine::identity_for(&view, &work);
        let sub_identity = crate::engine::identity_for(&view, &sub);
        let store = MemoryStore::new(&root, &sub_identity);
        store.open().expect("open");
        let touched = touched_project(Path::new("sub/a.rs"), &work, &bound, &root, &view, &[])
            .expect("touched");
        assert_eq!(touched.identity, sub_identity);
        let mut scope = ProjectScope::default();
        assert!(scope.touch(&touched.identity));
        assert!(!scope.touch(&touched.identity));
        let message = notice_message(&touched, &root);
        assert_eq!(message.custom_type, PROJECT_MESSAGE_TYPE);
        assert!(!message.display);
        scope.reset_notices();
        assert!(scope.touch(&touched.identity));
    }

    #[test]
    fn a_file_of_the_session_project_touches_nothing() {
        let dir = tempfile::tempdir().expect("dir");
        let root = dir.path().join("memory");
        let work = dir.path().join("w");
        std::fs::create_dir_all(work.join("src")).expect("src");
        let view = json!({});
        let bound = crate::engine::identity_for(&view, &work);
        MemoryStore::new(&root, &bound).open().expect("open");
        assert_eq!(
            touched_project(Path::new("src/a.rs"), &work, &bound, &root, &view, &[]),
            None
        );
        assert_eq!(
            touched_project(
                Path::new("/elsewhere/a.rs"),
                &work,
                &bound,
                &root,
                &view,
                &[]
            ),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_project_reached_through_a_symlink_is_found_at_its_target() {
        let dir = tempfile::tempdir().expect("dir");
        let root = dir.path().join("memory");
        let work = dir.path().join("w");
        let other = dir.path().join("other");
        std::fs::create_dir_all(&work).expect("work");
        std::fs::create_dir_all(&other).expect("other");
        std::os::unix::fs::symlink(&other, work.join("linked")).expect("link");
        let view = json!({});
        let bound = crate::engine::identity_for(&view, &work);
        let target = other.canonicalize().expect("canonical");
        let identity = crate::engine::identity_for(&view, &target);
        MemoryStore::new(&root, &identity).open().expect("open");
        let links = symlink_roots(&work, Path::new("/nonexistent-home"), &root);
        assert_eq!(links.len(), 1);
        let touched = touched_project(
            Path::new("linked/a.rs"),
            &work,
            &bound,
            &root,
            &view,
            &links,
        )
        .expect("touched");
        assert_eq!(touched.identity, identity);
    }

    #[test]
    fn recent_projects_are_newest_first_and_capped() {
        let mut scope = ProjectScope::default();
        for identity in ["a", "b", "c", "d", "e", "b"] {
            scope.touch(identity);
        }
        assert_eq!(scope.recent(), ["b", "e", "d", "c"]);
    }
}
