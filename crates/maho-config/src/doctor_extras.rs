//! The extra lines of the interactive `/doctor`. A subsystem registers its summary here and the
//! doctor reads them back, so the subsystem does not depend on `maho-doctor` (and the crates the
//! doctor pulls in) and the interactive mode does not depend on the subsystem.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

/// A source of extra lines for the interactive `/doctor`, given the session's working directory
/// and its session id (a subsystem may have bound the session to state other than the
/// directory's).
pub type ExtraLines = Arc<dyn Fn(&Path, &str) -> Vec<String> + Send + Sync>;

static EXTRA_LINES: Mutex<BTreeMap<String, ExtraLines>> = Mutex::new(BTreeMap::new());

/// Register (or replace) the extra-line source `name`; an extension that owns a subsystem adds its
/// one-line summary this way without the interactive mode depending on it.
pub fn register_extra_lines(name: &str, source: ExtraLines) {
    EXTRA_LINES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(name.to_owned(), source);
}

/// The lines of every registered source for session `session_id` in `cwd`, in name order.
pub fn extra_lines(cwd: &Path, session_id: &str) -> Vec<String> {
    let sources: Vec<ExtraLines> = EXTRA_LINES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .values()
        .cloned()
        .collect();
    sources
        .iter()
        .flat_map(|source| source(cwd, session_id))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registered_sources_add_their_lines() {
        register_extra_lines(
            "test-source",
            Arc::new(|cwd: &Path, session: &str| {
                vec![format!("seen {} in {session}", cwd.display())]
            }),
        );
        assert!(extra_lines(Path::new("/w"), "s1").contains(&"seen /w in s1".to_owned()));
    }
}
