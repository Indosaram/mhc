//! Port of components/session-selector-search.ts.
//!
//! senpi's `SessionInfo` comes from `core/session-manager.ts` (plan todo 21). This module declares
//! the exact field subset the search reads so the ranking logic can be ported and tested now; the
//! todo-35 mode converts its session records into `SessionInfo`.

use std::borrow::Borrow;
use std::sync::OnceLock;

use maho_tui::fuzzy::fuzzy_match_lower;
use regex::Regex;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub path: String,
    pub id: String,
    /// Working directory where the session was started. Empty string for old sessions.
    pub cwd: String,
    /// User-defined display name from session_info entries.
    pub name: Option<String>,
    /// Path to the parent session (if this session was forked).
    pub parent_session_path: Option<String>,
    /// Epoch milliseconds; senpi stores `Date` and compares by `getTime()`.
    pub modified_ms: i64,
    pub message_count: usize,
    pub first_message: String,
    pub all_messages_text: String,
}

/// One session's search text plus the copies matching needs, built once per row.
///
/// Upstream `getSessionSearchText` caches `{text, lower}` on a WeakMap keyed by the session
/// object and fills `normalized` on the first phrase match (senpi#2087); this carrier holds the
/// same three values for a row the picker already owns.
#[derive(Debug, Clone)]
pub(crate) struct SessionSearchText {
    text: String,
    lower: String,
    /// Filled on the first phrase token; whitespace-collapsed, lower-cased `text`.
    normalized: OnceLock<String>,
}

/// Two carriers are equal when they hold the same row text; the lazy `normalized` copy is a
/// cache, not identity.
impl PartialEq for SessionSearchText {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text && self.lower == other.lower
    }
}

impl Eq for SessionSearchText {}

impl SessionSearchText {
    /// Empty carrier for a row that arrived without loaded text; it matches no non-empty query.
    pub(crate) fn empty() -> &'static Self {
        static EMPTY: SessionSearchText = SessionSearchText {
            text: String::new(),
            lower: String::new(),
            normalized: OnceLock::new(),
        };
        &EMPTY
    }

    pub(crate) fn new(text: String) -> Self {
        let lower = text.to_lowercase();
        Self {
            text,
            lower,
            normalized: OnceLock::new(),
        }
    }

    fn text(&self) -> &str {
        &self.text
    }

    fn lower(&self) -> &str {
        &self.lower
    }

    fn normalized(&self) -> &str {
        self.normalized
            .get_or_init(|| normalize_whitespace_lower(&self.text))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortMode {
    Threaded,
    Recent,
    Relevance,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameFilter {
    All,
    Named,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    Fuzzy,
    Phrase,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchToken {
    pub kind: TokenKind,
    pub value: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchMode {
    Tokens,
    Regex,
}

#[derive(Debug, Clone)]
pub struct ParsedSearchQuery {
    pub mode: SearchMode,
    pub tokens: Vec<SearchToken>,
    pub regex: Option<Regex>,
    /// If set, parsing failed and the query should be treated as non-matching.
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MatchResult {
    pub matches: bool,
    /// Lower is better; only meaningful when `matches` is true.
    pub score: f64,
}

fn normalize_whitespace_lower(text: &str) -> String {
    // PERF-DIVERGENCE(senpi session-selector-search.ts): upstream lowercases and joins per word; this port lowercases once and joins into one pre-sized String instead of allocating per word. Output is identical (whitespace never affects lowercasing context).
    let lower = text.to_lowercase();
    let mut out = String::with_capacity(lower.len());
    for word in lower.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

pub(crate) fn get_session_search_text(session: &SessionInfo) -> String {
    let id = match maho_core::session_manager::session_file_name_id(&session.path) {
        Some(file_id) if file_id != session.id => format!("{} {file_id}", session.id),
        _ => session.id.clone(),
    };
    format!(
        "{} {} {} {}",
        id,
        session.name.clone().unwrap_or_default(),
        session.all_messages_text,
        session.cwd
    )
}

pub fn has_session_name(session: &SessionInfo) -> bool {
    session
        .name
        .as_deref()
        .is_some_and(|name| !name.trim().is_empty())
}

fn matches_name_filter(session: &SessionInfo, filter: NameFilter) -> bool {
    match filter {
        NameFilter::All => true,
        NameFilter::Named => has_session_name(session),
    }
}

pub fn parse_search_query(query: &str) -> ParsedSearchQuery {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return ParsedSearchQuery {
            mode: SearchMode::Tokens,
            tokens: Vec::new(),
            regex: None,
            error: None,
        };
    }

    // Regex mode: re:<pattern>
    if let Some(rest) = trimmed.strip_prefix("re:") {
        let pattern = rest.trim();
        if pattern.is_empty() {
            return ParsedSearchQuery {
                mode: SearchMode::Regex,
                tokens: Vec::new(),
                regex: None,
                error: Some("Empty regex".to_owned()),
            };
        }
        return match Regex::new(&format!("(?i){pattern}")) {
            Ok(regex) => ParsedSearchQuery {
                mode: SearchMode::Regex,
                tokens: Vec::new(),
                regex: Some(regex),
                error: None,
            },
            Err(error) => ParsedSearchQuery {
                mode: SearchMode::Regex,
                tokens: Vec::new(),
                regex: None,
                error: Some(error.to_string()),
            },
        };
    }

    // Token mode with quote support. Example: foo "node cve" bar
    let mut tokens: Vec<SearchToken> = Vec::new();
    let mut buf = String::new();
    let mut in_quote = false;

    fn flush(buf: &mut String, tokens: &mut Vec<SearchToken>, kind: TokenKind) {
        let value = buf.trim().to_owned();
        buf.clear();
        if !value.is_empty() {
            tokens.push(SearchToken { kind, value });
        }
    }

    for ch in trimmed.chars() {
        if ch == '"' {
            if in_quote {
                flush(&mut buf, &mut tokens, TokenKind::Phrase);
                in_quote = false;
            } else {
                flush(&mut buf, &mut tokens, TokenKind::Fuzzy);
                in_quote = true;
            }
            continue;
        }
        if !in_quote && ch.is_whitespace() {
            flush(&mut buf, &mut tokens, TokenKind::Fuzzy);
            continue;
        }
        buf.push(ch);
    }

    // If quotes were unbalanced, fall back to plain whitespace tokenization.
    if in_quote {
        return ParsedSearchQuery {
            mode: SearchMode::Tokens,
            tokens: trimmed
                .split_whitespace()
                .filter(|token| !token.is_empty())
                .map(|token| SearchToken {
                    kind: TokenKind::Fuzzy,
                    value: token.to_owned(),
                })
                .collect(),
            regex: None,
            error: None,
        };
    }

    flush(&mut buf, &mut tokens, TokenKind::Fuzzy);
    ParsedSearchQuery {
        mode: SearchMode::Tokens,
        tokens,
        regex: None,
        error: None,
    }
}

pub fn match_session(session: &SessionInfo, parsed: &ParsedSearchQuery) -> MatchResult {
    let search_text = SessionSearchText::new(get_session_search_text(session));
    match_session_text(&search_text, parsed, &prepare_tokens(parsed))
}

/// A query token folded once per filter call (upstream `prepareTokens`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum PreparedToken {
    Fuzzy { lower: String },
    Phrase { normalized: String },
}

/// Upstream `prepareTokens`: lower-case fuzzy values and whitespace-normalize phrases once.
fn prepare_tokens(parsed: &ParsedSearchQuery) -> Vec<PreparedToken> {
    parsed
        .tokens
        .iter()
        .map(|token| match token.kind {
            TokenKind::Phrase => PreparedToken::Phrase {
                normalized: normalize_whitespace_lower(&token.value),
            },
            TokenKind::Fuzzy => PreparedToken::Fuzzy {
                lower: token.value.to_lowercase(),
            },
        })
        .collect()
}

/// [`match_session`] against a precomputed row carrier and prepared query tokens.
fn match_session_text(
    search_text: &SessionSearchText,
    parsed: &ParsedSearchQuery,
    tokens: &[PreparedToken],
) -> MatchResult {
    if parsed.mode == SearchMode::Regex {
        let Some(regex) = &parsed.regex else {
            return MatchResult {
                matches: false,
                score: 0.0,
            };
        };
        return match regex.find(search_text.text()) {
            Some(found) => MatchResult {
                matches: true,
                score: found.start() as f64 * 0.1,
            },
            None => MatchResult {
                matches: false,
                score: 0.0,
            },
        };
    }

    if tokens.is_empty() {
        return MatchResult {
            matches: true,
            score: 0.0,
        };
    }

    let mut total_score = 0.0;

    for token in tokens {
        match token {
            PreparedToken::Phrase { normalized: phrase } => {
                if phrase.is_empty() {
                    continue;
                }
                let normalized = search_text.normalized();
                let Some(index) = normalized.find(phrase.as_str()) else {
                    return MatchResult {
                        matches: false,
                        score: 0.0,
                    };
                };
                total_score += normalized[..index].chars().count() as f64 * 0.1;
            }
            PreparedToken::Fuzzy { lower } => {
                let matched = fuzzy_match_lower(lower, search_text.lower());
                if !matched.matches {
                    return MatchResult {
                        matches: false,
                        score: 0.0,
                    };
                }
                total_score += matched.score;
            }
        }
    }

    MatchResult {
        matches: true,
        score: total_score,
    }
}

pub fn filter_and_sort_sessions(
    sessions: &[SessionInfo],
    query: &str,
    sort_mode: SortMode,
    name_filter: NameFilter,
) -> Vec<SessionInfo> {
    let name_filtered = sessions
        .iter()
        .filter(|session| matches_name_filter(session, name_filter));
    if query.trim().is_empty() {
        return name_filtered.cloned().collect();
    }
    let texts: Vec<(&SessionInfo, SessionSearchText)> = name_filtered
        .map(|session| {
            (
                session,
                SessionSearchText::new(get_session_search_text(session)),
            )
        })
        .collect();
    let candidates: Vec<(&SessionInfo, &SessionSearchText)> = texts
        .iter()
        .map(|(session, search_text)| (*session, search_text))
        .collect();
    filter_and_sort_sessions_with_text(candidates, query, sort_mode)
        .into_iter()
        .cloned()
        .collect()
}

/// [`filter_and_sort_sessions`] over already name-filtered sessions paired with their search
/// carriers, returning borrowed sessions in result order.
pub(crate) fn filter_and_sort_sessions_with_text<'a, S: Borrow<SessionInfo>>(
    candidates: Vec<(&'a S, &SessionSearchText)>,
    query: &str,
    sort_mode: SortMode,
) -> Vec<&'a S> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return candidates.into_iter().map(|(session, _)| session).collect();
    }

    let parsed = parse_search_query(query);
    if parsed.error.is_some() {
        return Vec::new();
    }
    let tokens = prepare_tokens(&parsed);

    // Recent mode: filter only, keep incoming order.
    if sort_mode == SortMode::Recent {
        return candidates
            .into_iter()
            .filter(|(_, search_text)| match_session_text(search_text, &parsed, &tokens).matches)
            .map(|(session, _)| session)
            .collect();
    }

    // Relevance mode: sort by score, tie-break by modified desc.
    let mut scored: Vec<(&S, f64)> = candidates
        .into_iter()
        .filter_map(|(session, search_text)| {
            let result = match_session_text(search_text, &parsed, &tokens);
            result.matches.then_some((session, result.score))
        })
        .collect();

    scored.sort_by(|(a, a_score), (b, b_score)| {
        a_score.total_cmp(b_score).then_with(|| {
            let (a, b): (&SessionInfo, &SessionInfo) = ((*a).borrow(), (*b).borrow());
            b.modified_ms.cmp(&a.modified_ms)
        })
    });

    scored.into_iter().map(|(session, _)| session).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mixed_case_session() -> SessionInfo {
        SessionInfo {
            path: "/s/mixed.jsonl".to_owned(),
            id: "MixedID".to_owned(),
            cwd: "/Work/Dir".to_owned(),
            name: Some("ResumePicker   LATENCY".to_owned()),
            parent_session_path: None,
            modified_ms: 1,
            message_count: 1,
            first_message: "ResumePicker   LATENCY".to_owned(),
            all_messages_text: "ALPHA βeta GAMMA AB1 ready".to_owned(),
        }
    }

    #[test]
    fn mixed_case_fuzzy_tokens_match_on_the_lower_cased_carrier() {
        let session = mixed_case_session();
        let carrier = SessionSearchText::new(get_session_search_text(&session));
        for query in ["RESUME", "resumepicker", "aLpHa", "WORKDIR", "1aB"] {
            let parsed = parse_search_query(query);
            let tokens = prepare_tokens(&parsed);
            let via_carrier = match_session_text(&carrier, &parsed, &tokens);
            let via_public = match_session(&session, &parsed);
            assert!(
                via_carrier.matches,
                "{query} must match through the lower-cased carrier"
            );
            assert_eq!(via_carrier, via_public, "{query} score");
        }
        let parsed = parse_search_query("ABSENT");
        assert!(!match_session_text(&carrier, &parsed, &prepare_tokens(&parsed)).matches);
    }

    #[test]
    fn phrase_matching_caches_the_normalized_carrier() {
        let session = mixed_case_session();
        let carrier = SessionSearchText::new(get_session_search_text(&session));
        assert!(carrier.normalized.get().is_none());
        let parsed = parse_search_query("\"ResumePicker   LATENCY\"");
        assert!(
            match_session_text(&carrier, &parsed, &prepare_tokens(&parsed)).matches,
            "collapsed phrase must match across the padded name"
        );
        let cached_ptr = carrier
            .normalized
            .get()
            .expect("first phrase match fills normalized")
            .as_ptr();
        let later = parse_search_query("\"gamma ab1\"");
        assert!(match_session_text(&carrier, &later, &prepare_tokens(&later)).matches);
        assert_eq!(
            carrier.normalized.get().expect("still cached").as_ptr(),
            cached_ptr,
            "later phrase queries must reuse the cached normalized text"
        );
    }
}
