//! AGENTS.md coverage of a repository without a snapshot (spec profile-config-onboarding.md §6.2,
//! the same rules the shipped onboarding skill states for its own check).

use std::path::Path;

/// Directory names never inspected.
pub const EXCLUDED_DIRS: [&str; 11] = [
    "node_modules",
    ".git",
    "dist",
    "build",
    "vendor",
    ".next",
    "__pycache__",
    ".venv",
    "target",
    "coverage",
    "third_party",
];

/// Extensions counted as source.
pub const SOURCE_EXTENSIONS: [&str; 21] = [
    "ts", "tsx", "js", "jsx", "py", "go", "rs", "java", "kt", "swift", "rb", "php", "c", "cpp",
    "cs", "scala", "lua", "ex", "exs", "zig", "dart",
];

const MAX_DEPTH: usize = 3;
const MIN_FILES: usize = 8;
const MIN_LINES: u64 = 500;

/// Whether `path` has a source extension.
pub fn is_source_file(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| SOURCE_EXTENSIONS.contains(&extension))
}

/// Candidate directories and how many of them an `AGENTS.md` covers.
#[derive(Clone, Debug, PartialEq)]
pub struct Coverage {
    pub candidate_dirs: usize,
    pub covered_dirs: usize,
    pub missing_ratio: f64,
}

impl Coverage {
    /// At least one candidate and at least half of them uncovered.
    pub fn has_gap(&self) -> bool {
        self.candidate_dirs > 0 && self.missing_ratio >= 0.5
    }
}

fn is_candidate(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    let mut files = 0;
    let mut lines = 0_u64;
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        if !is_source_file(&entry.file_name().to_string_lossy()) {
            continue;
        }
        files += 1;
        lines += std::fs::read(entry.path())
            .map(|bytes| bytes.iter().filter(|byte| **byte == b'\n').count() as u64)
            .unwrap_or(0);
    }
    files >= MIN_FILES || lines >= MIN_LINES
}

fn walk(dir: &Path, depth: usize, root_covered: bool, found: &mut Vec<bool>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let name = entry.file_name();
        if EXCLUDED_DIRS.contains(&name.to_string_lossy().as_ref()) {
            continue;
        }
        let path = entry.path();
        let covered = root_covered || path.join("AGENTS.md").is_file();
        if is_candidate(&path) {
            found.push(covered);
        }
        if depth < MAX_DEPTH {
            walk(&path, depth + 1, covered, found);
        }
    }
}

/// Measures coverage of the directories 1 to 3 levels below `root`.
pub fn coverage(root: &Path) -> Coverage {
    let mut found = Vec::new();
    walk(root, 1, root.join("AGENTS.md").is_file(), &mut found);
    let candidate_dirs = found.len();
    let covered_dirs = found.iter().filter(|covered| **covered).count();
    Coverage {
        candidate_dirs,
        covered_dirs,
        missing_ratio: (candidate_dirs - covered_dirs) as f64 / candidate_dirs.max(1) as f64,
    }
}
