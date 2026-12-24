use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, thiserror::Error)]
#[error(
    "codemode runtime asset {package_relative_path} is unavailable: it is not embedded in this binary or could not be extracted, and {local_path} is not readable"
)]
pub struct CodemodeRuntimeAssetMissingError {
    pub package_relative_path: PathBuf,
    pub local_path: PathBuf,
}

/// Where `package_relative_path` lives in this crate's source tree (`kernels/*` under `assets/`).
pub fn build_tree_runtime_asset_path(package_relative_path: &Path) -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    if package_relative_path.starts_with("kernels") {
        root.join("assets").join(package_relative_path)
    } else {
        root.join(package_relative_path)
    }
}

/// An existing explicit `local_override` wins. Otherwise the copy embedded in this binary is used, so the
/// scripts always match the Rust host they talk to; the build tree is only a last resort, because a
/// checkout at the compile-time path may hold a different revision or be gone.
pub fn require_codemode_runtime_asset(
    local_override: Option<&Path>,
    package_relative_path: &Path,
) -> Result<PathBuf, CodemodeRuntimeAssetMissingError> {
    if let Some(path) = local_override.filter(|path| path.exists()) {
        return Ok(path.into());
    }
    if let Some(embedded) = materialize_embedded_runtime_asset(package_relative_path) {
        return Ok(embedded);
    }
    let build_tree = build_tree_runtime_asset_path(package_relative_path);
    if build_tree.exists() {
        return Ok(build_tree);
    }
    Err(CodemodeRuntimeAssetMissingError {
        package_relative_path: package_relative_path.into(),
        local_path: local_override.map_or(build_tree, Path::to_path_buf),
    })
}

/// Kernel scripts and the bun skill tree compiled into the binary, keyed by package-relative path. A distributed
/// binary runs away from the build tree, so these are extracted on demand. Their upstream senpi provenance is
/// recorded in `assets/UPSTREAM.json`; `scripts/codemode-upstream-diff.py` reports upstream drift.
const EMBEDDED_RUNTIME_ASSETS: &[(&str, &str)] = &[
    (
        "kernels/shared/path-identity.mjs",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/shared/path-identity.mjs"
        )),
    ),
    (
        "kernels/shared/path-identity.d.mts",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/shared/path-identity.d.mts"
        )),
    ),
    (
        "kernels/js/cell-ownership.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/cell-ownership.js"
        )),
    ),
    (
        "kernels/js/cell-run-context.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/cell-run-context.js"
        )),
    ),
    (
        "kernels/js/webview-host.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/webview-host.js"
        )),
    ),
    (
        "kernels/js/frame-values.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/frame-values.js"
        )),
    ),
    (
        "kernels/js/worker-relay.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/worker-relay.js"
        )),
    ),
    (
        "kernels/js/worker-webview-client.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/worker-webview-client.js"
        )),
    ),
    (
        "kernels/js/worker-webview.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/worker-webview.js"
        )),
    ),
    (
        "kernels/js/process-entry.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/process-entry.js"
        )),
    ),
    (
        "kernels/js/process-drain-scan.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/process-drain-scan.js"
        )),
    ),
    (
        "kernels/js/process-footprint.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/process-footprint.js"
        )),
    ),
    (
        "kernels/js/display-image.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/display-image.js"
        )),
    ),
    (
        "kernels/js/handles.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/handles.js"
        )),
    ),
    (
        "kernels/js/inline-worker-entry.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/inline-worker-entry.js"
        )),
    ),
    (
        "kernels/js/kernel-tools-context.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/kernel-tools-context.js"
        )),
    ),
    (
        "kernels/js/kernel-tools-define.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/kernel-tools-define.js"
        )),
    ),
    (
        "kernels/js/kernel-tools-errors.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/kernel-tools-errors.js"
        )),
    ),
    (
        "kernels/js/kernel-tools-naming.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/kernel-tools-naming.js"
        )),
    ),
    (
        "kernels/js/kernel-tools-parse.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/kernel-tools-parse.js"
        )),
    ),
    (
        "kernels/js/kernel-tools-pump.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/kernel-tools-pump.js"
        )),
    ),
    (
        "kernels/js/kernel-tools-registry.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/kernel-tools-registry.js"
        )),
    ),
    (
        "kernels/js/kernel-tools-schema.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/kernel-tools-schema.js"
        )),
    ),
    (
        "kernels/js/kernel-tools-scope.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/kernel-tools-scope.js"
        )),
    ),
    (
        "kernels/js/process-tree.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/process-tree.js"
        )),
    ),
    (
        "kernels/js/windows-tree-kill.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/windows-tree-kill.js"
        )),
    ),
    (
        "kernels/js/worker-core.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/worker-core.js"
        )),
    ),
    (
        "kernels/js/worker-entry.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/worker-entry.js"
        )),
    ),
    (
        "kernels/js/worker-indirect-eval.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/worker-indirect-eval.js"
        )),
    ),
    (
        "kernels/js/worker-heap.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/worker-heap.js"
        )),
    ),
    (
        "kernels/js/worker-global-sizes.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/worker-global-sizes.js"
        )),
    ),
    (
        "kernels/js/worker-memory.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/worker-memory.js"
        )),
    ),
    (
        "kernels/js/worker-runtime.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/worker-runtime.js"
        )),
    ),
    (
        "kernels/js/worker-shadow-guard.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/worker-shadow-guard.js"
        )),
    ),
    (
        "kernels/js/worker-shell-capture.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/worker-shell-capture.js"
        )),
    ),
    (
        "kernels/js/workpool.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/workpool.js"
        )),
    ),
    (
        "kernels/js/group-signal-notice.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/group-signal-notice.js"
        )),
    ),
    (
        "kernels/js/interpose.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/interpose.js"
        )),
    ),
    (
        "kernels/js/interpose-bun.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/interpose-bun.js"
        )),
    ),
    (
        "kernels/js/interpose-capabilities.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/interpose-capabilities.js"
        )),
    ),
    (
        "kernels/js/interpose-code.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/interpose-code.js"
        )),
    ),
    (
        "kernels/js/interpose-fs.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/interpose-fs.js"
        )),
    ),
    (
        "kernels/js/interpose-modules.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/interpose-modules.js"
        )),
    ),
    (
        "kernels/js/interpose-paths.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/interpose-paths.js"
        )),
    ),
    (
        "kernels/js/interpose-process.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/interpose-process.js"
        )),
    ),
    (
        "kernels/js/interpose-resources.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/interpose-resources.js"
        )),
    ),
    (
        "kernels/js/interpose-sqlite.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/interpose-sqlite.js"
        )),
    ),
    (
        "kernels/js/permission-authority.mjs",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/permission-authority.mjs"
        )),
    ),
    (
        "kernels/js/permission-authority.d.mts",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/permission-authority.d.mts"
        )),
    ),
    (
        "kernels/js/permission-core.md",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/permission-core.md"
        )),
    ),
    (
        "kernels/js/permission-runtime.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/permission-runtime.js"
        )),
    ),
    (
        "kernels/js/permission-slots.mjs",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/permission-slots.mjs"
        )),
    ),
    (
        "kernels/js/permission-slots.d.mts",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/permission-slots.d.mts"
        )),
    ),
    (
        "kernels/js/permission-worker-entry.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/permission-worker-entry.js"
        )),
    ),
    (
        "kernels/js/power-throttling.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/power-throttling.js"
        )),
    ),
    (
        "kernels/js/power-throttling.d.ts",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/power-throttling.d.ts"
        )),
    ),
    (
        "kernels/js/power-throttling-startup.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/power-throttling-startup.js"
        )),
    ),
    (
        "kernels/js/rejection-reports.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/rejection-reports.js"
        )),
    ),
    (
        "kernels/js/worker-cwd.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/worker-cwd.js"
        )),
    ),
    (
        "kernels/js/worker-file-helpers.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/worker-file-helpers.js"
        )),
    ),
    (
        "kernels/js/worker-kill-guard.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/worker-kill-guard.js"
        )),
    ),
    (
        "kernels/js/kill-guard-bridge.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/kill-guard-bridge.js"
        )),
    ),
    (
        "kernels/js/worker-package-resolve.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/worker-package-resolve.js"
        )),
    ),
    (
        "kernels/js/worker-require.js",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/kernels/js/worker-require.js"
        )),
    ),
    (
        "skill/bun/SKILL.md",
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/skill/bun/SKILL.md")),
    ),
    (
        "skill/bun/references/breaking-changes.md",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/skill/bun/references/breaking-changes.md"
        )),
    ),
    (
        "skill/bun/references/build.md",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/skill/bun/references/build.md"
        )),
    ),
    (
        "skill/bun/references/dev-tooling.md",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/skill/bun/references/dev-tooling.md"
        )),
    ),
    (
        "skill/bun/references/http-networking.md",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/skill/bun/references/http-networking.md"
        )),
    ),
    (
        "skill/bun/references/install.md",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/skill/bun/references/install.md"
        )),
    ),
    (
        "skill/bun/references/node-compat-platforms.md",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/skill/bun/references/node-compat-platforms.md"
        )),
    ),
    (
        "skill/bun/references/performance.md",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/skill/bun/references/performance.md"
        )),
    ),
    (
        "skill/bun/references/runtime-apis.md",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/skill/bun/references/runtime-apis.md"
        )),
    ),
    (
        "skill/bun/references/security.md",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/skill/bun/references/security.md"
        )),
    ),
    (
        "skill/bun/references/session-recipes.md",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/skill/bun/references/session-recipes.md"
        )),
    ),
    (
        "skill/bun/references/test.md",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/skill/bun/references/test.md"
        )),
    ),
];

/// Makes sure every embedded asset is on disk in a content-addressed directory (scripts import their
/// siblings) and returns the path for `package_relative_path`, or `None` when it is not embedded or
/// extraction failed. The files live in the user's cache folder, or in a private temporary folder of this
/// process when that one is unusable. The tree is checked on every call and neither a path nor a failure is
/// remembered: cache and temp cleaners may remove it at any time, so a kernel that starts again after a
/// reset or an idle park must not be handed a path whose files are gone.
pub fn materialize_embedded_runtime_asset(package_relative_path: &Path) -> Option<PathBuf> {
    // The name is random, so no other user can create the folder first.
    static PROCESS_TEMP_BASE: OnceLock<PathBuf> = OnceLock::new();
    let temp_base = PROCESS_TEMP_BASE.get_or_init(|| {
        std::env::temp_dir().join(format!("mhc-codemode-{}", uuid::Uuid::new_v4()))
    });
    let cache_base = user_cache_dir(
        std::env::consts::OS,
        |name| std::env::var_os(name),
        maho_support::home_dir,
    )
    .map(|cache| cache.join("mhc"));
    let bases: Vec<&Path> = cache_base
        .as_deref()
        .into_iter()
        .chain([temp_base.as_path()])
        .collect();
    materialize_embedded_runtime_asset_in(&bases, package_relative_path)
}

/// The user's cache folder on `os`, the one that also holds `mhc/pycache`. `None` when no absolute one is
/// known.
fn user_cache_dir(
    os: &str,
    var: impl Fn(&str) -> Option<OsString>,
    home: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    let absolute = |name: &str| {
        var(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    if os == "windows" {
        return absolute("LOCALAPPDATA").or_else(|| absolute("APPDATA"));
    }
    absolute("XDG_CACHE_HOME").or_else(|| {
        let home = home().filter(|path| path.is_absolute())?;
        Some(if os == "macos" {
            home.join("Library").join("Caches")
        } else {
            home.join(".cache")
        })
    })
}

/// Uses the first of `bases` that holds, or can be given, a complete private tree.
fn materialize_embedded_runtime_asset_in(
    bases: &[&Path],
    package_relative_path: &Path,
) -> Option<PathBuf> {
    static LOGGED_EXTRACTION_FAILURE: AtomicBool = AtomicBool::new(false);
    let relative = package_relative_path.to_str()?;
    EMBEDDED_RUNTIME_ASSETS
        .iter()
        .find(|(path, _)| *path == relative)?;
    let mut failures = Vec::new();
    let mut root = None;
    for base in bases {
        match extract_embedded_runtime_assets(base) {
            Ok(extracted) => {
                root = Some(extracted);
                break;
            }
            Err(error) => failures.push(error.to_string()),
        }
    }
    // A failure is retried on every call, so it is reported once rather than on each one.
    if !failures.is_empty() && !LOGGED_EXTRACTION_FAILURE.swap(true, Ordering::Relaxed) {
        let outcome = root.as_ref().map_or_else(
            || "could not be extracted".to_owned(),
            |root| format!("are kept in {}", root.display()),
        );
        maho_ext_api::diagnostic(&format!(
            "codemode runtime assets {outcome}: {}",
            failures.join("; ")
        ));
    }
    root.map(|root| root.join(relative))
}

/// Writes each embedded asset under `base` that is missing or differs from the embedded copy and leaves a
/// complete tree untouched. Returns the content-addressed root. The files are executed after this check, so
/// `base` and every folder below it must be a real folder that only this user can write.
pub fn extract_embedded_runtime_assets(base: &Path) -> io::Result<PathBuf> {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    for (path, content) in EMBEDDED_RUNTIME_ASSETS {
        hasher.update(path.as_bytes());
        hasher.update([0]);
        hasher.update(content.as_bytes());
        hasher.update([0]);
    }
    let digest = hasher
        .finalize()
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let root = base.join(format!("codemode-assets-{digest}"));
    if let Some(parent) = base.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("cannot create {}: {error}", parent.display()),
            )
        })?;
    }
    #[cfg(unix)]
    remove_shared_write(base)?;
    ensure_private_dir(base)?;
    ensure_private_dir(&root)?;
    // Sorted, so a folder comes before the folders inside it.
    let folders: BTreeSet<&Path> = EMBEDDED_RUNTIME_ASSETS
        .iter()
        .flat_map(|(path, _)| Path::new(path).ancestors().skip(1))
        .filter(|folder| !folder.as_os_str().is_empty())
        .collect();
    for folder in folders {
        ensure_private_dir(&root.join(folder))?;
    }
    for (path, content) in EMBEDDED_RUNTIME_ASSETS {
        let target = root.join(path);
        if std::fs::read(&target).is_ok_and(|existing| existing == content.as_bytes()) {
            continue;
        }
        // Not synced to disk: a file that a crash damaged is written again on the next use.
        let staging = maho_support::unique_temp_path(&target);
        std::fs::write(&staging, content)
            .and_then(|()| maho_support::rename_over(&staging, &target))
            .map_err(|error| {
                let _ = std::fs::remove_file(&staging);
                io::Error::new(
                    error.kind(),
                    format!("cannot write {}: {error}", target.display()),
                )
            })?;
    }
    Ok(root)
}

fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    use maho_ext_api::private_dir::create_private_dir;
    // The second call accepts the folder another mhc process created while the first one ran.
    create_private_dir(dir)
        .or_else(|| create_private_dir(dir))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "cannot use {}: it cannot be created, or it is not a real folder that only this user can write",
                    dir.display()
                ),
            )
        })
}

/// Takes group and other write access away from mhc's own cache folder. With a umask of 002 another part of
/// mhc (the Python bytecode cache) may have created it group-writable.
#[cfg(unix)]
fn remove_shared_write(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let Ok(metadata) = std::fs::symlink_metadata(dir) else {
        return Ok(());
    };
    let mode = metadata.permissions().mode() & 0o7777;
    if !metadata.is_dir() || mode & 0o022 == 0 {
        return Ok(());
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode & !0o022)).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("cannot make {} private: {error}", dir.display()),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_tree_intact(root: &Path) {
        for (path, content) in EMBEDDED_RUNTIME_ASSETS {
            assert_eq!(
                std::fs::read_to_string(root.join(path)).expect("extracted asset"),
                *content
            );
        }
    }

    #[test]
    fn embedded_assets_extract_with_their_siblings() {
        let base = tempfile::tempdir().expect("temp dir");
        let root = extract_embedded_runtime_assets(base.path()).expect("extract");
        assert_tree_intact(&root);
        assert!(root.join("kernels/js/worker-core.js").is_file());
        assert_eq!(
            extract_embedded_runtime_assets(base.path()).expect("re-extract"),
            root
        );
    }

    #[test]
    fn every_use_restores_assets_that_went_missing_or_changed() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let base = tmp.path();
        let relative = Path::new("kernels/js/worker-entry.js");
        let root = extract_embedded_runtime_assets(base).expect("extract");
        let entry = root.join(relative);

        // A cache cleaner takes the whole tree, or only some of it.
        std::fs::remove_dir_all(&root).expect("purge");
        assert_eq!(
            materialize_embedded_runtime_asset_in(&[base], relative).as_deref(),
            Some(entry.as_path())
        );
        assert_tree_intact(&root);

        std::fs::write(&entry, "stale").expect("alter");
        materialize_embedded_runtime_asset_in(&[base], relative).expect("use after alteration");
        assert_tree_intact(&root);
    }

    #[test]
    fn a_failed_extraction_is_retried_on_the_next_use() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let blocker = tmp.path().join("blocker");
        std::fs::write(&blocker, "").expect("file in the way");
        let relative = Path::new("kernels/js/worker-entry.js");
        assert_eq!(
            materialize_embedded_runtime_asset_in(&[&blocker], relative),
            None
        );

        std::fs::remove_file(&blocker).expect("clear the way");
        let entry = materialize_embedded_runtime_asset_in(&[&blocker], relative).expect("retry");
        assert!(entry.is_file());
    }

    #[test]
    fn a_second_start_reuses_the_files() {
        let base = tempfile::tempdir().expect("temp dir");
        let root = extract_embedded_runtime_assets(base.path()).expect("extract");
        let entry = root.join("kernels/js/worker-entry.js");
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        std::fs::File::options()
            .write(true)
            .open(&entry)
            .and_then(|file| file.set_modified(old))
            .expect("age the file");

        extract_embedded_runtime_assets(base.path()).expect("second start");
        let modified = std::fs::metadata(&entry).and_then(|metadata| metadata.modified());
        assert_eq!(modified.expect("modified time"), old);
    }

    #[test]
    fn an_unusable_cache_folder_falls_back_to_the_next_base() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let blocker = tmp.path().join("cache");
        std::fs::write(&blocker, "").expect("file in the way");
        let cache = blocker.join("mhc");
        let fallback = tmp.path().join("process");
        let relative = Path::new("kernels/js/worker-entry.js");
        let bases = [cache.as_path(), fallback.as_path()];

        let entry = materialize_embedded_runtime_asset_in(&bases, relative).expect("fallback");
        assert!(entry.starts_with(&fallback) && entry.is_file());
        assert_eq!(
            materialize_embedded_runtime_asset_in(&bases, relative),
            Some(entry)
        );

        std::fs::remove_file(&blocker).expect("clear the way");
        let entry = materialize_embedded_runtime_asset_in(&bases, relative).expect("cache");
        assert!(entry.starts_with(&cache) && entry.is_file());
    }

    #[cfg(unix)]
    #[test]
    fn a_planted_asset_folder_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().expect("temp dir");
        let base = tmp.path().join("mhc");
        let root = extract_embedded_runtime_assets(&base).expect("extract");
        let moved = tmp.path().join("elsewhere");

        // A link to a complete tree: its contents match, but its owner could change them later.
        for planted in [root.clone(), root.join("kernels")] {
            std::fs::rename(&planted, &moved).expect("move away");
            std::os::unix::fs::symlink(&moved, &planted).expect("link");
            let error = extract_embedded_runtime_assets(&base).expect_err("a link is refused");
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert!(error.to_string().contains(&planted.display().to_string()));
            std::fs::remove_file(&planted).expect("unlink");
            std::fs::rename(&moved, &planted).expect("move back");
        }

        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o777)).expect("open up");
        extract_embedded_runtime_assets(&base).expect_err("a folder anyone can write is refused");
    }

    #[cfg(unix)]
    #[test]
    fn every_folder_is_writable_by_this_user_only() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |dir: &Path| {
            let metadata = std::fs::metadata(dir).expect("folder");
            metadata.permissions().mode() & 0o777
        };
        let tmp = tempfile::tempdir().expect("temp dir");
        let base = tmp.path().join("mhc");
        std::fs::create_dir(&base).expect("existing cache folder");
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o775))
            .expect("group-writable");

        let root = extract_embedded_runtime_assets(&base).expect("extract");
        assert_eq!(mode(&base), 0o755);
        for folder in ["", "kernels", "kernels/js", "skill/bun/references"] {
            assert_eq!(mode(&root.join(folder)), 0o700, "{folder}");
        }
    }

    #[test]
    fn the_cache_folder_follows_the_system() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let (home, set) = (tmp.path().join("home"), tmp.path().join("set"));
        let find = |os: &str, name: &str, value: &Path| {
            user_cache_dir(
                os,
                |asked| (asked == name).then(|| value.as_os_str().to_owned()),
                || Some(home.clone()),
            )
        };
        let relative = Path::new("relative");
        for (os, default) in [("linux", ".cache"), ("macos", "Library/Caches")] {
            assert_eq!(find(os, "XDG_CACHE_HOME", &set), Some(set.clone()));
            assert_eq!(
                find(os, "XDG_CACHE_HOME", relative),
                Some(home.join(default))
            );
            assert_eq!(user_cache_dir(os, |_| None, || None), None);
        }
        assert_eq!(find("windows", "LOCALAPPDATA", &set), Some(set.clone()));
        assert_eq!(find("windows", "APPDATA", &set), Some(set.clone()));
        assert_eq!(find("windows", "LOCALAPPDATA", relative), None);
    }

    #[test]
    fn upstream_manifest_matches_every_embedded_asset() {
        use sha2::Digest;
        let manifest: serde_json::Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/UPSTREAM.json"
        )))
        .expect("manifest json");
        let entries = manifest["assets"].as_array().expect("assets array");
        let shipped: std::collections::BTreeMap<&str, &serde_json::Value> = entries
            .iter()
            .filter(|entry| entry["status"] != "unported")
            .map(|entry| (entry["path"].as_str().expect("path"), entry))
            .collect();
        let embedded: std::collections::BTreeSet<&str> = EMBEDDED_RUNTIME_ASSETS
            .iter()
            .map(|(path, _)| *path)
            .collect();
        assert_eq!(
            shipped
                .keys()
                .copied()
                .collect::<std::collections::BTreeSet<_>>(),
            embedded,
            "UPSTREAM.json must list exactly the embedded assets"
        );
        for (path, content) in EMBEDDED_RUNTIME_ASSETS {
            let entry = shipped[path];
            let digest = sha2::Sha256::digest(content.as_bytes())
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            assert_eq!(
                entry["sha256"],
                digest.as_str(),
                "{path} changed without updating UPSTREAM.json"
            );
            match entry["status"].as_str() {
                Some("verbatim" | "patched") => assert!(
                    entry["upstreamCommit"]
                        .as_str()
                        .is_some_and(|commit| commit.len() == 40),
                    "{path} needs a full upstream commit"
                ),
                Some("local") => assert!(entry["upstreamCommit"].is_null(), "{path} is mhc-only"),
                other => panic!("{path} has unknown status {other:?}"),
            }
        }
    }
}
