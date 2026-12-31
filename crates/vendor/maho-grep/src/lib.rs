mod cancel;
mod identity;
mod matcher;
mod options;
mod search;
mod walk;

pub use cancel::CancelToken;
pub use identity::{same_object, Identities, IdentityRefused};
pub use options::{
    GrepCounts, GrepError, GrepFileCount, GrepMatch, GrepMode, GrepOptions, GrepResult, GrepWarning,
};
pub use search::{contains_nul, search, search_guarded};
pub use walk::walk_entries;

/// Native ABI version. This is INTENTIONALLY decoupled from the package/CalVer
/// version: it identifies the shape of the native surface (exports + signatures)
/// that the TypeScript loader requires. Bump it ONLY on a backward-incompatible
/// change to that surface, and update `NATIVE_GREP_ABI_VERSION` in the loader +
/// the `__senpiGrepAbi<N>` sentinel export together. A CalVer release must NOT
/// change it — otherwise every release invalidates the prebuilt binaries.
pub const NATIVE_GREP_ABI_VERSION: &str = "2";

// Stable ABI sentinel. The `js_name` MUST be a string literal (napi requirement),
// so it is spelled `__senpiGrepAbi<N>` where N == NATIVE_GREP_ABI_VERSION. The
// loader derives the same name from its own ABI constant and also checks the
// return value, rejecting any prebuilt binary compiled against a different ABI.
pub fn senpi_grep_abi_sentinel() -> String {
    NATIVE_GREP_ABI_VERSION.to_string()
}

#[cfg(test)]
pub(crate) mod test_stats {
    use std::sync::atomic::{AtomicUsize, Ordering};

    pub(crate) static READ_BYTES: AtomicUsize = AtomicUsize::new(0);
    pub(crate) static SEARCHER_BUILDS: AtomicUsize = AtomicUsize::new(0);
    pub(crate) static CHUNK_BARRIERS: AtomicUsize = AtomicUsize::new(0);
    pub(crate) static WALK_LOCK_ACQUISITIONS: AtomicUsize = AtomicUsize::new(0);

    pub(crate) fn reset() {
        READ_BYTES.store(0, Ordering::Relaxed);
        SEARCHER_BUILDS.store(0, Ordering::Relaxed);
        CHUNK_BARRIERS.store(0, Ordering::Relaxed);
        WALK_LOCK_ACQUISITIONS.store(0, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests;
