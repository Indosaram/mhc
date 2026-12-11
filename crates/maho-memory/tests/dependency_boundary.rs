//! maho-memory stays out of the TUI and diagnostics graph: neither `maho-interactive` nor
//! `maho-doctor` may be reachable through its normal dependencies. Both used to arrive through
//! `maho-ext-gpt-apply-patch`, whose renderers need the interactive crate; the patch engine now
//! comes from `maho-apply-patch`.
//!
//! The walk reads manifests instead of running `cargo metadata`, so it needs no cargo process and
//! no registry. It follows every `path` dependency under `[dependencies]` and
//! `[target.*.dependencies]`, optional ones included, which makes it stricter than a
//! feature-resolved `cargo tree`; dev- and build-dependencies never reach a normal build and are
//! skipped.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};

const FORBIDDEN: [&str; 2] = ["maho-interactive", "maho-doctor"];

enum Section {
    Package,
    /// `[dependencies]` or `[target.<cfg>.dependencies]`: one dependency per line.
    Dependencies,
    /// `[dependencies.<name>]` or `[target.<cfg>.dependencies.<name>]`: one key per line.
    Dependency,
    Other,
}

struct Manifest {
    name: String,
    path_dependencies: Vec<PathBuf>,
}

fn section_of(header: &str) -> Section {
    let name = header.trim_start_matches('[').trim_end_matches(']').trim();
    let target = name.starts_with("target.");
    if name == "package" {
        Section::Package
    } else if name == "dependencies" || (target && name.ends_with(".dependencies")) {
        Section::Dependencies
    } else if name.starts_with("dependencies.") || (target && name.contains(".dependencies.")) {
        Section::Dependency
    } else {
        Section::Other
    }
}

fn unquote(value: &str) -> Option<&str> {
    value
        .trim()
        .strip_prefix('"')?
        .split_once('"')
        .map(|(inside, _)| inside)
}

/// The `path = "..."` of an inline dependency table such as `{ path = "../x", features = [] }`.
fn inline_path(table: &str) -> Option<&str> {
    for (at, _) in table.match_indices("path") {
        let standalone = table[..at]
            .chars()
            .next_back()
            .is_none_or(|before| before == ',' || before.is_whitespace());
        if !standalone {
            continue;
        }
        let Some(rest) = table[at + "path".len()..].trim_start().strip_prefix('=') else {
            continue;
        };
        return unquote(rest);
    }
    None
}

fn read_manifest(dir: &Path) -> Manifest {
    let file = dir.join("Cargo.toml");
    let text = std::fs::read_to_string(&file)
        .unwrap_or_else(|error| panic!("read {}: {error}", file.display()));
    let mut name = None;
    let mut path_dependencies = Vec::new();
    let mut section = Section::Other;
    for line in text.lines().map(str::trim) {
        if line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            section = section_of(line);
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        match section {
            Section::Package if key == "name" => name = unquote(value).map(str::to_owned),
            Section::Dependencies => {
                let path = if let Some(table) = value.strip_prefix('{') {
                    inline_path(table)
                } else if key.ends_with(".path") {
                    unquote(value)
                } else {
                    None
                };
                path_dependencies.extend(path.map(|path| dir.join(path)));
            }
            Section::Dependency if key == "path" => {
                path_dependencies.extend(unquote(value).map(|path| dir.join(path)));
            }
            _ => {}
        }
    }
    Manifest {
        name: name.unwrap_or_else(|| panic!("{} has no [package] name", file.display())),
        path_dependencies,
    }
}

/// `maho-memory -> a -> b -> name`: how the walk first reached `name`.
fn chain(parents: &BTreeMap<String, Option<String>>, name: &str) -> String {
    let mut names = vec![name];
    let mut current = name;
    while let Some(Some(parent)) = parents.get(current) {
        names.push(parent.as_str());
        current = parent.as_str();
    }
    names.reverse();
    names.join(" -> ")
}

#[test]
fn maho_memory_normal_closure_excludes_the_tui_and_diagnostics_crates() {
    let root = read_manifest(Path::new(env!("CARGO_MANIFEST_DIR")));
    let mut parents: BTreeMap<String, Option<String>> = BTreeMap::new();
    parents.insert(root.name.clone(), None);
    let mut queue = VecDeque::from([root]);
    while let Some(manifest) = queue.pop_front() {
        for dir in &manifest.path_dependencies {
            let dependency = read_manifest(dir);
            if !parents.contains_key(&dependency.name) {
                parents.insert(dependency.name.clone(), Some(manifest.name.clone()));
                queue.push_back(dependency);
            }
        }
    }

    assert!(
        parents.len() > 1,
        "the walk found no path dependencies of maho-memory; the manifest parser needs updating"
    );
    for forbidden in FORBIDDEN {
        assert!(
            !parents.contains_key(forbidden),
            "maho-memory must not reach {forbidden} through normal dependencies: {}",
            chain(&parents, forbidden)
        );
    }
}
