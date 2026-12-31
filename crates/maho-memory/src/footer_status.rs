//! The footer `memory` status segment.
//!
//! Behaviour spec: `docs/cleanroom/specs/memory-surface.md` §1. The value names the bound identity,
//! how old the store's last commit is, and flags that ask the person to look: uncommitted changes,
//! an unreflected backlog in this conversation, a reflection failure streak, and a failed push.
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::engine::MemoryStore;

/// Status key the footer pins to the right edge of the status row.
pub const STATUS_KEY: &str = "memory";
/// The widest value published, in UTF-16 units like the footer counts them.
pub const MAX_WIDTH: usize = 64;
/// The failure streak from which the `!N` flag shows.
pub const STREAK_FLAG_AT: usize = 3;

/// What one status value is built from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StatusParts {
    pub identity: String,
    /// Seconds since the store's `HEAD` commit.
    pub age_secs: i64,
    pub dirty: bool,
    pub backlog: usize,
    pub streak: usize,
    pub sync_blocked: bool,
}

static NEXT_TICKET: AtomicU64 = AtomicU64::new(1);
static APPLIED: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());

/// The order of one status computation; a later ticket was asked for later.
pub fn ticket() -> u64 {
    NEXT_TICKET.fetch_add(1, Ordering::Relaxed)
}

/// Run `apply` (publishing a value computed under `ticket`) unless a value asked for later has
/// already been published for `session`. Values are computed off the event thread and can finish
/// out of order; an older one must not overwrite a newer one. Whether `apply` ran.
pub fn apply_in_order(session: &str, ticket: u64, apply: impl FnOnce()) -> bool {
    let mut applied = APPLIED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let last = applied.entry(session.to_owned()).or_insert(0);
    if ticket <= *last {
        return false;
    }
    *last = ticket;
    apply();
    true
}

/// Drops the last-published ticket for `session` when it shuts down.
pub fn forget(session: &str) {
    APPLIED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(session);
}

/// `just now`, `<n>m ago`, `<n>h ago` or `<n>d ago`, floored.
pub fn format_age(secs: i64) -> String {
    let secs = secs.max(0);
    if secs < 60 {
        "just now".to_owned()
    } else if secs < 3_600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86_400 {
        format!("{}h ago", secs / 3_600)
    } else {
        format!("{}d ago", secs / 86_400)
    }
}

fn width(text: &str) -> usize {
    text.encode_utf16().count()
}

fn render(parts: &StatusParts, dirty: bool, backlog: bool, streak: bool) -> String {
    let mut text = format!("mem:{} {}", parts.identity, format_age(parts.age_secs));
    if dirty {
        text.push('*');
    }
    if backlog {
        text.push_str(&format!(" (+{})", parts.backlog));
    }
    if streak {
        text.push_str(&format!(" !{}", parts.streak));
    }
    if parts.sync_blocked {
        text.push_str(" sync blocked");
    }
    text
}

/// The status value. Optional flags are dropped from the right (`!N`, then `(+N)`, then `*`) until
/// the value fits [`MAX_WIDTH`]; ` sync blocked` always stays, even when the result is still long.
pub fn compose(parts: &StatusParts) -> String {
    let mut dirty = parts.dirty;
    let mut backlog = parts.backlog >= 1;
    let mut streak = parts.streak >= STREAK_FLAG_AT;
    loop {
        let text = render(parts, dirty, backlog, streak);
        if width(&text) <= MAX_WIDTH {
            return text;
        }
        if streak {
            streak = false;
        } else if backlog {
            backlog = false;
        } else if dirty {
            dirty = false;
        } else {
            return text;
        }
    }
}

/// Read the parts for `session` from the store; `Ok(None)` while the store has no commit. `dirty`
/// is whether the repository has uncommitted changes, when the caller just read its status.
pub fn gather(
    store: &MemoryStore,
    session: &str,
    now_ms: i64,
    dirty: Option<bool>,
) -> Result<Option<StatusParts>, String> {
    if store.head().is_none() {
        return Ok(None);
    }
    let stamp = store.git_ok(&store.paths.repo, &["log", "-1", "--format=%ct", "HEAD"])?;
    let committed: i64 = stamp
        .trim()
        .parse()
        .map_err(|_| format!("unreadable commit time: {}", stamp.trim()))?;
    let dirty = match dirty {
        Some(dirty) => dirty,
        None => !store.status_in(&store.paths.repo, &[])?.is_empty(),
    };
    let journal = crate::reflection_lane::read_journal_state(store, session);
    let backlog = journal
        .total_completed_steps
        .saturating_sub(journal.reflected_completed_steps);
    let streak = crate::reflection_lane::newest_record(store)
        .map_or(0, |record| record.consecutive_failures);
    Ok(Some(StatusParts {
        identity: store.identity.clone(),
        age_secs: now_ms.div_euclid(1000) - committed,
        dirty,
        backlog,
        streak,
        sync_blocked: store.push_failure().is_some(),
    }))
}

/// The value to publish: `Ok(Some(text))`, `Ok(None)` to clear, `Err` to keep the previous value.
pub fn status_value(
    store: &MemoryStore,
    session: &str,
    now_ms: i64,
    dirty: Option<bool>,
) -> Result<Option<String>, String> {
    Ok(gather(store, session, now_ms, dirty)?.map(|parts| compose(&parts)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Given two status values computed off the event thread, when the one asked for first
    /// finishes last, then it does not overwrite the newer one.
    #[test]
    fn an_older_status_never_overwrites_a_newer_one() {
        let session = "footer-order-test-session";
        let (first, second) = (ticket(), ticket());
        let mut shown = Vec::new();
        assert!(apply_in_order(session, second, || shown.push("second")));
        assert!(!apply_in_order(session, first, || shown.push("first")));
        assert_eq!(shown, ["second"]);
        let third = ticket();
        assert!(apply_in_order(session, third, || shown.push("third")));
        assert_eq!(shown, ["second", "third"]);
    }

    fn parts(identity: &str) -> StatusParts {
        StatusParts {
            identity: identity.to_owned(),
            ..StatusParts::default()
        }
    }

    #[test]
    fn a_fresh_clean_store_reads_just_now() {
        let mut given = parts("mhc-e1e16759");
        given.age_secs = 30;
        assert_eq!(compose(&given), "mem:mhc-e1e16759 just now");
    }

    #[test]
    fn every_flag_shows_when_it_applies() {
        let given = StatusParts {
            identity: "proj-12345678".to_owned(),
            age_secs: 2 * 3_600 + 59,
            dirty: true,
            backlog: 4,
            streak: 3,
            sync_blocked: false,
        };
        assert_eq!(compose(&given), "mem:proj-12345678 2h ago* (+4) !3");
    }

    #[test]
    fn small_streaks_and_an_empty_backlog_stay_hidden() {
        let mut given = parts("p");
        given.age_secs = 90;
        given.streak = 2;
        assert_eq!(compose(&given), "mem:p 1m ago");
        given.age_secs = 3 * 86_400;
        assert_eq!(compose(&given), "mem:p 3d ago");
    }

    #[test]
    fn a_failed_push_is_named_last() {
        let mut given = parts("p");
        given.sync_blocked = true;
        given.dirty = true;
        assert_eq!(compose(&given), "mem:p just now* sync blocked");
    }

    #[test]
    fn long_values_drop_the_streak_then_the_backlog_then_the_dirty_flag() {
        let given = StatusParts {
            identity: "x".repeat(32),
            age_secs: 7_200,
            dirty: true,
            backlog: 12,
            streak: 5,
            sync_blocked: true,
        };
        let full = render(&given, true, true, true);
        assert!(width(&full) > MAX_WIDTH, "the fixture must overflow");
        let composed = compose(&given);
        assert!(width(&composed) <= MAX_WIDTH, "{composed}");
        assert!(!composed.contains('!'), "{composed}");
        assert!(composed.ends_with(" sync blocked"), "{composed}");

        let longer = StatusParts {
            identity: "y".repeat(40),
            ..given.clone()
        };
        let composed = compose(&longer);
        assert!(!composed.contains("(+"), "{composed}");
        assert!(composed.ends_with(" sync blocked"), "{composed}");

        let longest = StatusParts {
            identity: "z".repeat(60),
            ..given
        };
        let composed = compose(&longest);
        assert!(!composed.contains('*'), "{composed}");
        assert!(
            composed.ends_with(" sync blocked"),
            "sync blocked is never dropped: {composed}"
        );
    }

    #[test]
    fn a_store_without_a_commit_publishes_nothing() {
        let dir = tempfile::tempdir().expect("dir");
        let store = MemoryStore::new(dir.path(), "proj-12345678");
        std::fs::create_dir_all(&store.paths.repo).expect("repo dir");
        store
            .git_ok(&store.paths.repo, &["init", "-q"])
            .expect("init");
        assert_eq!(
            status_value(&store, "s1", jiff::Timestamp::now().as_millisecond(), None),
            Ok(None)
        );
    }

    #[test]
    fn a_seeded_store_reads_just_now_and_an_untracked_file_marks_it_dirty() {
        let dir = tempfile::tempdir().expect("dir");
        let store = MemoryStore::new(dir.path(), "proj-12345678");
        store.open().expect("open");
        let now = jiff::Timestamp::now().as_millisecond();
        assert_eq!(
            status_value(&store, "s1", now, None),
            Ok(Some("mem:proj-12345678 just now".to_owned()))
        );
        std::fs::write(store.paths.repo.join("x.md"), "loose\n").expect("write");
        assert_eq!(
            status_value(&store, "s1", now, None),
            Ok(Some("mem:proj-12345678 just now*".to_owned()))
        );
        // A status the caller already read stands in for the store's own.
        assert_eq!(
            status_value(&store, "s1", now, Some(false)),
            Ok(Some("mem:proj-12345678 just now".to_owned()))
        );
    }
}
