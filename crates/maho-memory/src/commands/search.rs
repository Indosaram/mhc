//! `/search <query> [--include-hidden]` (`docs/cleanroom/specs/memory-surface.md` §3.8): the
//! session transcript search of `mhc memory search-sessions`, inside a session.
use std::path::Path;

use super::{Reply, parse_args};
use crate::session_provider::{SessionProvider, SessionProviderOptions};
use crate::transcript_search::{
    ParsedQuery, SearchOptions, SearchResult, parse_query, search_transcripts, searchable_text,
};

pub const GRAMMAR: &str = "/search <query> [--include-hidden]";
/// The file that marks a sessions directory as hidden.
pub const HIDDEN_MARKER: &str = ".hidden";
const EXCERPT_CHARS: usize = 180;
const RESULT_LIMIT: i64 = 10;

/// The ranked hits for `query` in `sessions_dir`.
pub fn search_sessions(
    sessions_dir: &Path,
    query: &str,
    include_hidden: bool,
) -> Vec<SearchResult> {
    let provider = SessionProvider::new(SessionProviderOptions {
        sessions_dir: sessions_dir.to_path_buf(),
        excluded_dirs: None,
        hidden_marker_file: Some(HIDDEN_MARKER.into()),
        is_hidden: None,
    });
    search_transcripts(
        &provider,
        query,
        &SearchOptions {
            limit: Some(RESULT_LIMIT),
            include_hidden: include_hidden.then_some(true),
            ..Default::default()
        },
    )
}

/// The query text: positionals joined, a word holding spaces kept as one quoted phrase.
fn query_text(words: &[String]) -> String {
    words
        .iter()
        .map(|word| {
            if word.contains(char::is_whitespace) {
                format!("\"{word}\"")
            } else {
                word.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// `/search` (§3.8).
pub fn search(sessions_dir: Option<&Path>, raw: &str) -> Reply {
    let args = match parse_args(raw, &["include-hidden"], &[]) {
        Ok(args) => args,
        Err(error) => return Reply::usage(GRAMMAR, &error),
    };
    let query = query_text(&args.positionals);
    if query.trim().is_empty() {
        return Reply::usage(GRAMMAR, "Nothing to search for.");
    }
    let Some(dir) = sessions_dir.filter(|dir| dir.is_dir()) else {
        return Reply::error(format!(
            "The sessions directory {} does not exist.",
            sessions_dir.map_or_else(|| "(unknown)".to_owned(), |dir| dir.display().to_string())
        ));
    };
    let results = search_sessions(dir, &query, args.has("include-hidden"));
    if results.is_empty() {
        return Reply::info(format!("No session messages match \"{query}\"."));
    }
    let parsed = parse_query(&query);
    let mut lines = vec![format!(
        "{} session messages match \"{query}\":",
        results.len()
    )];
    for (index, result) in results.iter().enumerate() {
        lines.push(format!(
            "{}. session {} at {} ({})",
            index + 1,
            result.conversation_id,
            result.created_at,
            result.document.message_type.as_deref().unwrap_or("message")
        ));
        lines.push(format!(
            "   {}",
            excerpt(&searchable_text(&result.document), &parsed)
        ));
        lines.push(format!("   entry {}", result.message_id));
    }
    Reply::info(lines.join("\n"))
}

fn needles(query: &ParsedQuery) -> Vec<Vec<char>> {
    let mut needles: Vec<Vec<char>> = query
        .phrases
        .iter()
        .chain(query.terms.iter())
        .filter(|needle| !needle.is_empty())
        .map(|needle| needle.to_lowercase().chars().collect())
        .collect();
    needles.sort_by_key(|needle| std::cmp::Reverse(needle.len()));
    needles
}

fn matches_at(haystack: &[char], at: usize, needle: &[char]) -> bool {
    at + needle.len() <= haystack.len() && haystack[at..at + needle.len()] == *needle
}

/// About [`EXCERPT_CHARS`] characters around the first match, every match wrapped in `**`.
pub fn excerpt(text: &str, query: &ParsedQuery) -> String {
    let chars: Vec<char> = text
        .chars()
        .map(|ch| if ch.is_whitespace() { ' ' } else { ch })
        .collect();
    let lower: Vec<char> = chars
        .iter()
        .map(|ch| ch.to_lowercase().next().unwrap_or(*ch))
        .collect();
    let needles = needles(query);
    let first = (0..lower.len())
        .find(|&at| needles.iter().any(|needle| matches_at(&lower, at, needle)))
        .unwrap_or(0);
    let start = first.saturating_sub(EXCERPT_CHARS / 3);
    let end = (start + EXCERPT_CHARS).min(chars.len());
    let mut out = String::new();
    if start > 0 {
        out.push_str("...");
    }
    let mut at = start;
    while at < end {
        match needles
            .iter()
            .find(|needle| at + needle.len() <= end && matches_at(&lower, at, needle))
        {
            Some(needle) => {
                out.push_str("**");
                out.extend(&chars[at..at + needle.len()]);
                out.push_str("**");
                at += needle.len();
            }
            None => {
                out.push(chars[at]);
                at += 1;
            }
        }
    }
    if end < chars.len() {
        out.push_str("...");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(dir: &Path, project: &str, id: &str, text: &str) {
        let folder = dir.join(project);
        std::fs::create_dir_all(&folder).expect("mkdir");
        let header = serde_json::json!({
            "type": "session",
            "id": id,
            "timestamp": "2026-12-01T10:00:00.000Z",
            "cwd": "/w",
        });
        let message = serde_json::json!({
            "type": "message",
            "id": format!("{id}-m1"),
            "timestamp": "2026-12-01T10:00:01.000Z",
            "message": {"role": "user", "content": text},
        });
        std::fs::write(
            folder.join(format!("{id}.jsonl")),
            format!("{header}\n{message}\n"),
        )
        .expect("write");
    }

    #[test]
    fn one_matching_message_is_numbered_and_highlighted() {
        let dir = tempfile::tempdir().expect("dir");
        session(
            dir.path(),
            "proj",
            "s-one",
            "We deploy with the zebra pipeline on Fridays.",
        );
        session(dir.path(), "proj", "s-two", "Nothing related here.");
        let reply = search(Some(dir.path()), "zebra");
        assert_eq!(reply.level, super::super::Level::Info, "{}", reply.text);
        assert!(reply.text.contains("1. session s-one"), "{}", reply.text);
        assert!(!reply.text.contains("2. "));
        assert!(reply.text.contains("**zebra**"), "{}", reply.text);
        assert!(reply.text.contains("entry s-one-m1"));
    }

    #[test]
    fn hidden_sessions_need_the_flag() {
        let dir = tempfile::tempdir().expect("dir");
        session(dir.path(), "secret", "s-hidden", "the walrus plan");
        std::fs::write(dir.path().join("secret").join(HIDDEN_MARKER), "").expect("marker");
        assert!(
            search(Some(dir.path()), "walrus")
                .text
                .starts_with("No session")
        );
        assert!(
            search(Some(dir.path()), "walrus --include-hidden")
                .text
                .contains("s-hidden")
        );
    }

    #[test]
    fn empty_query_and_missing_directory_are_errors() {
        let dir = tempfile::tempdir().expect("dir");
        assert_eq!(
            search(Some(dir.path()), "  ").level,
            super::super::Level::Error
        );
        let missing = dir.path().join("nope");
        let reply = search(Some(&missing), "x");
        assert_eq!(reply.level, super::super::Level::Error);
        assert!(reply.text.contains("nope"));
    }

    #[test]
    fn long_text_is_cut_around_the_first_match() {
        let text = format!("{} needle {}", "a".repeat(300), "b".repeat(300));
        let cut = excerpt(&text, &parse_query("needle"));
        assert!(cut.starts_with("...") && cut.ends_with("..."));
        assert!(cut.contains("**needle**"));
        assert!(cut.chars().count() < 200);
    }

    #[test]
    fn a_quoted_word_stays_one_phrase() {
        assert_eq!(
            query_text(&["fish shell".to_owned(), "config".to_owned()]),
            "\"fish shell\" config"
        );
    }
}
