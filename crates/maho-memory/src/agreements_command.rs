//! `/agreements`: list the standing agreements, add one in the person's words, acknowledge a
//! flagged one, or drop one.
//!
//! Behaviour spec: `docs/cleanroom/specs/memory-surface.md` §8.2. Entries are parsed and mutated by
//! [`crate::agreements`]; every change is one commit of `system/agreements.md` under the writer
//! lock, attributed to the person.
use maho_ext_api::NotificationType;

use crate::agreements::{Agreements, validate_text};
use crate::engine::{EngineConfig, MemoryStore, restore_snapshot, snapshot_files};
use crate::facts_lane::{AGREEMENTS_DESCRIPTION, AGREEMENTS_PATH};
use crate::write_guard::{SessionRole, write_refusal};

/// The command's argument hint (an interface fact).
pub const ARGUMENT_HINT: &str = "[list] | add [--project] <text> | ack <id>... | drop <id>...";

/// What the command prints and at which level.
pub type Reply = (String, NotificationType);

fn usage(problem: &str) -> Reply {
    (
        format!("/agreements: {problem}. Usage: /agreements {ARGUMENT_HINT}"),
        NotificationType::Error,
    )
}

fn unquote(text: &str) -> &str {
    let text = text.trim();
    for quote in ['"', '\''] {
        if let Some(inner) = text
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote))
        {
            return inner;
        }
    }
    text
}

/// The agreements of `store`; a file that is there and cannot be read is an error, since a write
/// would replace it.
fn read(store: &MemoryStore) -> Result<Agreements, Reply> {
    match crate::engine::text_if_there(&store.paths.repo.join(AGREEMENTS_PATH)) {
        Ok(Some(text)) => Ok(Agreements::parse(&text)),
        Ok(None) => Ok(Agreements {
            description: Some(AGREEMENTS_DESCRIPTION.to_owned()),
            ..Agreements::default()
        }),
        Err(error) => Err(failed(&error)),
    }
}

fn failed(error: &str) -> Reply {
    (format!("/agreements: {error}"), NotificationType::Error)
}

fn listing(agreements: &Agreements) -> String {
    if agreements.entries.is_empty() {
        "No agreements yet. Add one with /agreements add <text>.".to_owned()
    } else {
        agreements.listing()
    }
}

/// Write and commit the changed agreements, then return the listing after the short sha.
fn commit(
    store: &MemoryStore,
    config: &EngineConfig,
    session: Option<&str>,
    agreements: &Agreements,
    subject: &str,
    notes: &[String],
) -> Reply {
    let path = AGREEMENTS_PATH.to_owned();
    let snapshot = match snapshot_files(&store.paths.repo, &[path.clone()].into_iter().collect()) {
        Ok(snapshot) => snapshot,
        Err(error) => return failed(&error),
    };
    let mut message = format!("{subject}\n\nMemory-Writer: person");
    if let Some(session) = session.filter(|session| !session.is_empty()) {
        message.push_str(&format!("\nMemory-Session: {session}"));
    }
    let written = crate::engine::write_atomic(
        &store.paths.repo.join(AGREEMENTS_PATH),
        agreements.render().as_bytes(),
    );
    let committed = written.and_then(|()| store.commit_paths(&[path], &message));
    let mut text = String::new();
    for note in notes {
        text.push_str(note);
        text.push('\n');
    }
    match committed {
        Ok(Some(sha)) => {
            store.push_in_background(config);
            let short: String = sha.chars().take(8).collect();
            text.push_str(&format!("Committed {short}.\n\n{}", listing(agreements)));
            (text, NotificationType::Info)
        }
        Ok(None) => {
            text.push_str(&format!("Nothing changed.\n\n{}", listing(agreements)));
            (text, NotificationType::Info)
        }
        Err(error) => {
            restore_snapshot(&store.paths.repo, &snapshot);
            (
                format!("/agreements: nothing was saved: {error}"),
                NotificationType::Error,
            )
        }
    }
}

/// Run `/agreements <raw>` against `store`; `today` is `YYYY-MM-DD`. A recall-only `role` may list
/// but not add, acknowledge or drop (`memory-surface.md` §0.4).
pub fn run(
    store: &MemoryStore,
    config: &EngineConfig,
    role: &SessionRole,
    session: Option<&str>,
    raw: &str,
    today: &str,
) -> Reply {
    let raw = raw.trim();
    let (verb, rest) = raw
        .split_once(char::is_whitespace)
        .map_or((raw, ""), |(verb, rest)| (verb, rest.trim()));
    let words: Vec<String> = rest.split_whitespace().map(str::to_owned).collect();
    match verb {
        "" | "list" => {
            if !rest.is_empty() {
                return usage("list takes no arguments");
            }
            match read(store) {
                Ok(agreements) => (listing(&agreements), NotificationType::Info),
                Err(reply) => reply,
            }
        }
        "add" | "ack" | "drop" => {
            if let Some(reason) = write_refusal(role, &format!("/agreements {verb}")) {
                return (reason, NotificationType::Error);
            }
            if store.head().is_none() {
                return (
                    "/agreements: the memory repository has no commit yet; run /memfs init first."
                        .to_owned(),
                    NotificationType::Error,
                );
            }
            let mut notes = Vec::new();
            let subject = if verb == "add" {
                let (scope, text) = match rest.strip_prefix("--project") {
                    Some(after) if after.is_empty() || after.starts_with(char::is_whitespace) => {
                        ("project", after)
                    }
                    _ => ("global", rest),
                };
                let text = unquote(text);
                if text.starts_with("--") {
                    return usage("add accepts only the --project flag");
                }
                let text = match validate_text(text) {
                    Ok(text) => text,
                    Err(problem) => return usage(&problem),
                };
                let _guard = match store.writer_lock("memory-agreements") {
                    Ok(guard) => guard,
                    Err(error) => {
                        return (format!("/agreements: {error}"), NotificationType::Error);
                    }
                };
                let mut agreements = match read(store) {
                    Ok(agreements) => agreements,
                    Err(reply) => return reply,
                };
                agreements.add_human(&text, scope, today);
                return commit(
                    store,
                    config,
                    session,
                    &agreements,
                    "agreements: add 1 agreement",
                    &notes,
                );
            } else {
                if words.is_empty() || words.iter().any(|word| word.starts_with("--")) {
                    return usage(&format!("{verb} needs one or more agreement ids"));
                }
                format!("agreements: {verb}")
            };
            let _guard = match store.writer_lock("memory-agreements") {
                Ok(guard) => guard,
                Err(error) => {
                    return (format!("/agreements: {error}"), NotificationType::Error);
                }
            };
            let mut agreements = match read(store) {
                Ok(agreements) => agreements,
                Err(reply) => return reply,
            };
            let (matched, unmatched) = if verb == "ack" {
                agreements.ack(&words, today)
            } else {
                agreements.drop_ids(&words)
            };
            if matched.is_empty() {
                return (
                    format!("/agreements: no agreement matches {}.", words.join(", ")),
                    NotificationType::Error,
                );
            }
            if !unmatched.is_empty() {
                notes.push(format!("No agreement matches {}.", unmatched.join(", ")));
            }
            let subject = format!("{subject} {}", matched.join(" "));
            commit(store, config, session, &agreements, &subject, &notes)
        }
        other => usage(&format!("unknown subcommand '{other}'")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FLAGGED: &str = "---\ndescription: agreements\n---\n- [project] Never force push <!-- id: abc123abc123; by: agent; n: 3; since: 2026-01-01; last: 2026-02-01; status: needs-human -->\n- [global] Keep the build green <!-- id: def456def456; by: agent; n: 1; since: 2026-01-01; last: 2026-01-02; status: active -->\n";

    fn store(dir: &std::path::Path) -> MemoryStore {
        let store = MemoryStore::new(dir, "proj-12345678");
        store.open().expect("open");
        std::fs::write(store.paths.repo.join(AGREEMENTS_PATH), FLAGGED).expect("write");
        store
            .commit_paths(&[AGREEMENTS_PATH.to_owned()], "seed agreements")
            .expect("commit");
        store
    }

    fn commits(store: &MemoryStore) -> String {
        store
            .git_ok(&store.paths.repo, &["rev-list", "--count", "HEAD"])
            .expect("count")
            .trim()
            .to_owned()
    }

    #[test]
    fn agreements_that_are_not_utf8_are_never_replaced() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let path = store.paths.repo.join(AGREEMENTS_PATH);
        std::fs::write(&path, b"\xff\xfe\x00\xac").expect("write");
        for command in ["add Keep it simple", "drop abc123abc123", ""] {
            let (text, level) = run(
                &store,
                &EngineConfig::default(),
                &SessionRole::default(),
                None,
                command,
                "2026-12-10",
            );
            assert!(
                matches!(level, NotificationType::Error),
                "{command}: {text}"
            );
            assert!(text.contains("not UTF-8 text"), "{command}: {text}");
            assert_eq!(std::fs::read(&path).expect("read"), b"\xff\xfe\x00\xac");
        }
    }

    #[test]
    fn a_recall_only_session_lists_but_never_changes_agreements() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let role = SessionRole::default();
        role.deny_memory_writes();
        let before = commits(&store);
        let (listed, level) = run(
            &store,
            &EngineConfig::default(),
            &role,
            None,
            "",
            "2026-12-10",
        );
        assert_eq!(level, NotificationType::Info);
        assert!(listed.contains("NEEDS-HUMAN"), "{listed}");
        for raw in [
            "add Keep the build green",
            "ack abc123abc123",
            "drop def456def456",
        ] {
            let (text, level) = run(
                &store,
                &EngineConfig::default(),
                &role,
                None,
                raw,
                "2026-12-10",
            );
            assert_eq!(level, NotificationType::Error, "{raw}");
            assert!(
                text.starts_with("memory_write_denied: /agreements "),
                "{text}"
            );
        }
        assert_eq!(commits(&store), before);
    }

    #[test]
    fn the_listing_puts_flagged_entries_first() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let (text, level) = run(
            &store,
            &EngineConfig::default(),
            &SessionRole::default(),
            None,
            "",
            "2026-12-10",
        );
        assert_eq!(level, NotificationType::Info);
        assert!(text.starts_with("abc123abc123  [project] [agent] broken x3 NEEDS-HUMAN"));
    }

    #[test]
    fn ack_resets_the_entry_in_one_commit_attributed_to_the_person() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let before = commits(&store);
        let (text, level) = run(
            &store,
            &EngineConfig::default(),
            &SessionRole::default(),
            Some("s1"),
            "ack abc123abc123",
            "2026-12-10",
        );
        assert_eq!(level, NotificationType::Info, "{text}");
        assert!(text.starts_with("Committed "), "{text}");
        assert_eq!(
            commits(&store).parse::<u32>().expect("n"),
            before.parse::<u32>().expect("n") + 1
        );
        let message = store
            .git_ok(&store.paths.repo, &["log", "-1", "--format=%B"])
            .expect("log");
        assert!(message.starts_with("agreements: ack abc123abc123"));
        assert!(message.contains("Memory-Writer: person"));
        assert!(message.contains("Memory-Session: s1"));
        let book = Agreements::parse(&store.committed_text(AGREEMENTS_PATH).expect("committed"));
        let entry = &book.entries[book.position("abc123abc123").expect("entry")];
        assert_eq!((entry.breaks, entry.status.as_str()), (0, "active"));
        assert!(entry.history_mismatch().is_none());
        assert!(book.blocking().next().is_none());
    }

    #[test]
    fn drop_removes_what_matches_and_names_the_rest() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let (text, _) = run(
            &store,
            &EngineConfig::default(),
            &SessionRole::default(),
            None,
            "drop def456def456 nothing0000",
            "2026-12-10",
        );
        assert!(text.contains("No agreement matches nothing0000."), "{text}");
        let book = Agreements::parse(&store.committed_text(AGREEMENTS_PATH).expect("committed"));
        assert!(book.position("def456def456").is_none());
    }

    #[test]
    fn nothing_matching_is_an_error_without_a_commit() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let before = commits(&store);
        let (_, level) = run(
            &store,
            &EngineConfig::default(),
            &SessionRole::default(),
            None,
            "ack zzz",
            "2026-12-10",
        );
        assert_eq!(level, NotificationType::Error);
        assert_eq!(commits(&store), before);
    }

    #[test]
    fn add_rejects_comment_markers_without_a_commit() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let before = commits(&store);
        let (text, level) = run(
            &store,
            &EngineConfig::default(),
            &SessionRole::default(),
            None,
            "add sneaky <!-- text",
            "2026-12-10",
        );
        assert_eq!(level, NotificationType::Error, "{text}");
        assert_eq!(commits(&store), before);
    }

    #[test]
    fn add_records_a_person_authored_project_agreement() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let (text, level) = run(
            &store,
            &EngineConfig::default(),
            &SessionRole::default(),
            None,
            "add --project \"Run the smoke suite before release\"",
            "2026-12-10",
        );
        assert_eq!(level, NotificationType::Info, "{text}");
        let book = Agreements::parse(&store.committed_text(AGREEMENTS_PATH).expect("committed"));
        let entry = book
            .entries
            .iter()
            .find(|entry| entry.text == "Run the smoke suite before release")
            .expect("added");
        assert_eq!(
            (entry.scope.as_str(), entry.by.as_str(), entry.breaks),
            ("project", "human", 0)
        );
    }

    #[test]
    fn writes_need_a_committed_repository() {
        let dir = tempfile::tempdir().expect("dir");
        let store = MemoryStore::new(dir.path(), "proj-12345678");
        std::fs::create_dir_all(&store.paths.repo).expect("repo");
        let (text, level) = run(
            &store,
            &EngineConfig::default(),
            &SessionRole::default(),
            None,
            "ack x",
            "2026-12-10",
        );
        assert_eq!(level, NotificationType::Error);
        assert!(text.contains("/memfs init"));
    }
}
