use super::{
    args::argument_cost,
    argv::{argv_budget, pack_argv, platform, room_after},
    paths::{path_order, relative_path},
    process::{check, run},
};
use crate::{definition::AbortSignal, grep::engine::*};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Instant,
};

#[derive(Debug)]
pub struct Root {
    pub path: PathBuf,
    pub alias: PathBuf,
    pub cwd: PathBuf,
    /// rg searches an explicitly named file as-is: no walk, ignore, glob, type or size filter applies.
    pub file: bool,
}

#[derive(Clone, Debug)]
pub struct Candidate {
    pub absolute: PathBuf,
    pub canonical: PathBuf,
    pub display: String,
    pub root: Arc<Root>,
    pub size: u64,
    /// One-based position in the complete filtered candidate order, including binary files.
    pub ordinal: u32,
    pub binary: bool,
}

/// Node's `realpath`: on Windows a drive path (`C:\...`), never the verbatim `\\?\C:\...` form that
/// `std::fs::canonicalize` returns, which rg's anchored globs and relative paths cannot match.
async fn realpath(path: impl AsRef<Path>) -> std::io::Result<PathBuf> {
    tokio::fs::canonicalize(path)
        .await
        .map(|canonical| dunce::simplified(&canonical).to_path_buf())
}

fn io_error(error: std::io::Error) -> GrepEngineError {
    GrepEngineError::EngineUnavailable(error.to_string())
}

/// Lexical `path.resolve` over an already absolute base.
pub(crate) fn resolve(base: &Path, relative: &str) -> PathBuf {
    let mut result = PathBuf::new();
    for component in base.join(relative).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                result.pop();
            }
            component => result.push(component.as_os_str()),
        }
    }
    result
}

pub async fn resolve_roots(
    request: &GrepEngineRequest,
    result: &mut GrepEngineResult,
) -> Result<Vec<Arc<Root>>, GrepEngineError> {
    let mut roots = Vec::new();
    let mut seen = HashSet::new();
    for path in &request.paths {
        if !seen.insert(path) {
            continue;
        }
        let (info, canonical) = tokio::join!(tokio::fs::metadata(path), realpath(path));
        match (info, canonical) {
            (Ok(info), Ok(canonical)) => {
                // Anchored rg globs use the OS cwd (canonical even for /var aliases on macOS).
                let cwd = if info.is_dir() {
                    canonical.clone()
                } else {
                    canonical
                        .parent()
                        .map_or_else(|| canonical.clone(), Path::to_path_buf)
                };
                roots.push(Arc::new(Root {
                    path: canonical,
                    alias: PathBuf::from(path),
                    cwd,
                    file: info.is_file(),
                }));
            }
            (Err(error), _) | (_, Err(error)) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    return Err(io_error(error));
                }
                result.missing_paths.push(path.clone());
            }
        }
    }
    if roots.is_empty() {
        return Err(GrepEngineError::PathNotFound(format!(
            "No search paths exist: {}",
            request.paths.join(", ")
        )));
    }
    Ok(roots)
}

fn split_nul(output: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(output)
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Lists, filters and numbers the files a search covers. A file `hides` accepts is dropped as soon as it is resolved,
/// before the binary scan, the numbering and the search see it: rg is never handed it, and `ordinal` stays the
/// one-based index into the kept order that the walk position, `files_searched` and the resume cursor are read from.
#[allow(clippy::too_many_arguments)]
pub async fn enumerate_candidates(
    roots: &[Arc<Root>],
    cwd: &Path,
    walk: &[String],
    result: &mut GrepEngineResult,
    budget: Option<usize>,
    deadline: Instant,
    signal: &AbortSignal,
    hides: impl Fn(&Path, &std::fs::Metadata) -> std::io::Result<bool>,
) -> Result<Vec<Candidate>, GrepEngineError> {
    let platform = platform();
    let budget = budget.unwrap_or_else(|| argv_budget(platform));
    let mut candidates: BTreeMap<PathBuf, Candidate> = BTreeMap::new();
    for root in roots {
        let listed = if root.file {
            vec![root.path.to_string_lossy().into_owned()]
        } else {
            let mut args: Vec<String> = ["--files", "--null", "--sort", "path"]
                .map(str::to_owned)
                .to_vec();
            args.extend(walk.iter().cloned());
            args.extend(["--".into(), root.path.to_string_lossy().into_owned()]);
            split_nul(&run(&args, &root.cwd, None, deadline, signal).await?)
        };
        for path in listed {
            check(deadline, signal)?;
            let absolute = resolve(&root.cwd, &path);
            // PERF-DIVERGENCE(senpi grep): upstream uses sync fs per file; this port runs canonicalize and metadata concurrently instead of two serial blocking-pool hops. Error precedence and abort checks keep the same order, so results are identical.
            let (canonical, metadata) =
                tokio::join!(realpath(&absolute), tokio::fs::metadata(&absolute));
            let (canonical, metadata) = match (canonical, metadata) {
                (Ok(canonical), Ok(metadata)) => (canonical, metadata),
                (Err(error), _) | (_, Err(error)) => {
                    // A named file that vanished after root resolution fails like rg's own listing did.
                    if root.file && error.kind() == std::io::ErrorKind::NotFound {
                        return Err(GrepEngineError::EngineUnavailable(format!(
                            "{}: No such file or directory",
                            root.path.display()
                        )));
                    }
                    return Err(io_error(error));
                }
            };
            if hides(&canonical, &metadata).map_err(io_error)? {
                continue;
            }
            let inner = relative_path(&absolute, &root.path);
            let alias = if inner.is_empty() {
                root.alias.clone()
            } else {
                resolve(&root.alias, &inner)
            };
            let mut display = relative_path(&alias, cwd);
            if display.is_empty() {
                display = alias
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
            }
            if candidates
                .get(&canonical)
                .is_none_or(|old| path_order(&display, &old.display).is_lt())
            {
                candidates.insert(
                    canonical.clone(),
                    Candidate {
                        absolute,
                        canonical,
                        display,
                        root: Arc::clone(root),
                        size: metadata.len(),
                        ordinal: 0,
                        binary: false,
                    },
                );
            }
        }
    }
    let mut binary_paths = BTreeSet::new();
    let mut nul_scan: Vec<String> = [
        "-a",
        "-l",
        "--null",
        "--sort",
        "path",
        "--encoding",
        "none",
        "--no-mmap",
    ]
    .map(str::to_owned)
    .to_vec();
    nul_scan.extend(walk.iter().cloned());
    nul_scan.extend(["-e".into(), "\\x00".into(), "--".into()]);
    let room = room_after(&nul_scan, budget, platform);
    // The scan names only the candidates kept above, so rg never opens a file the guard dropped; it re-walks no root.
    // rg reads each named file in full: a NUL past its first search buffer still marks the file binary.
    for batch in pack_argv(
        candidates.values(),
        |candidate| argument_cost(candidate, platform),
        room,
    ) {
        let scan_cwd = &batch[0].root.cwd;
        let mut args = nul_scan.clone();
        args.extend(
            batch
                .iter()
                .map(|candidate| candidate.absolute.to_string_lossy().into_owned()),
        );
        let output = run(&args, scan_cwd, None, deadline, signal).await?;
        for path in split_nul(&output) {
            binary_paths.insert(realpath(resolve(scan_cwd, &path)).await.map_err(io_error)?);
        }
    }
    result.skipped_binary = u32::try_from(
        binary_paths
            .iter()
            .filter(|path| candidates.contains_key(*path))
            .count(),
    )
    .unwrap_or(u32::MAX);
    let mut ordered: Vec<_> = candidates.into_values().collect();
    ordered.sort_by(|a, b| path_order(&a.display, &b.display));
    for (index, candidate) in ordered.iter_mut().enumerate() {
        candidate.ordinal = u32::try_from(index + 1).unwrap_or(u32::MAX);
        candidate.binary = binary_paths.contains(&candidate.canonical);
    }
    Ok(ordered)
}
