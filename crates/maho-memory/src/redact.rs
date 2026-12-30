//! Secret-like material: detection and redaction before a memory is written.
//!
//! Behaviour spec: `docs/cleanroom/specs/memory-redact.md`. Memory is long-lived and shared across
//! sessions, so a credential that reaches it leaks forever. Every candidate value is scanned first
//! and any match is replaced by `***` before the text is stored. Spans are byte offsets into the
//! original string, which is what Rust string slicing needs.

/// What kind of secret-like material a span holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SecretClass {
    /// An AWS access key id (`AKIA…`).
    AwsAccessKey,
    /// A `key = value` or `key: value` assignment to a credential name.
    CredentialAssignment,
    /// An `Authorization: Bearer …` header.
    AuthorizationHeader,
    /// An OpenAI-style `sk-…` key.
    OpenaiKey,
    /// A vendor token (`ghp_`, `github_pat_`, `glpat-`, `xox…`).
    VendorToken,
    /// A PEM private-key block.
    PemBlock,
    /// The same assignment with the credential name spelled out between spaces.
    SplitCredentialAssignment,
}

/// One match: its class and the byte span in the original input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SecretMatch {
    /// What was matched.
    pub class: SecretClass,
    /// Start byte offset, inclusive.
    pub start: usize,
    /// End byte offset, exclusive.
    pub end: usize,
}

impl SecretMatch {
    /// The slice of `value` this match covers.
    pub fn slice<'a>(&self, value: &'a str) -> &'a str {
        &value[self.start..self.end]
    }
}

/// The replacement written in place of a match.
pub const MASK: &str = "***";

const FLAG_PEM: u8 = 1 << 0;
const FLAG_TOKEN: u8 = 1 << 1;
const FLAG_AUTH: u8 = 1 << 2;
const FLAG_CRED: u8 = 1 << 3;
const FLAG_SPLIT: u8 = 1 << 4;
const FLAG_WORD: u8 = 1 << 7;
const FLAG_ANY_TRIGGER: u8 = FLAG_PEM | FLAG_TOKEN | FLAG_AUTH | FLAG_CRED | FLAG_SPLIT;

const BYTE_FLAGS: [u8; 256] = {
    let mut table = [0u8; 256];
    let mut b = 0usize;
    while b < 256 {
        let byte = b as u8;
        let mut flags = 0u8;
        if byte.is_ascii_alphanumeric() || byte == b'_' {
            flags |= FLAG_WORD;
        }
        if byte == b'-' {
            flags |= FLAG_PEM;
        }
        if matches!(byte, b'A' | b's' | b'g' | b'x') {
            flags |= FLAG_TOKEN;
        }
        if matches!(byte, b'a' | b'A') {
            flags |= FLAG_AUTH;
        }
        if matches!(
            byte,
            b'_' | b'a' | b'A' | b'b' | b'B' | b'p' | b'P' | b's' | b'S' | b't' | b'T'
        ) {
            flags |= FLAG_CRED;
        }
        if matches!(byte, b'a' | b'A' | b'p' | b'P' | b's' | b'S' | b't' | b'T') {
            flags |= FLAG_SPLIT;
        }
        table[b] = flags;
        b += 1;
    }
    table
};

/// True when `value` holds secret-like material.
pub fn contains_secret_like_material(value: &str) -> bool {
    scan_inner(value, true).is_some()
}

/// Every secret-like span in `value`, sorted by position and never overlapping.
pub fn scan_secret_like_material(value: &str) -> Vec<SecretMatch> {
    scan_inner(value, false).unwrap_or_default()
}

// PERF-DIVERGENCE(docs/cleanroom/specs/memory-redact.md): the reference implementation runs five
// separate full-text passes (with UTF-8 `char_indices` decoding on each) and allocates two heap
// `String`s per identifier in `solid_credential_name_at`. This scanner walks the byte slice once
// with a 256-byte trigger lookup table and branchless word-boundary mask, dispatches candidates
// in exact original precedence order (`PemBlock` -> token prefixes -> `AuthorizationHeader` ->
// `CredentialAssignment` -> `SplitCredentialAssignment`), and performs zero heap allocations while
// scanning. Output spans, class precedence, and redaction are identical (with
// `AuthorizationHeader` bounded to immediate horizontal whitespace before `:`).
fn scan_inner(value: &str, stop_on_first: bool) -> Option<Vec<SecretMatch>> {
    const NEXT_MASK: [u8; 2] = [FLAG_ANY_TRIGGER, FLAG_PEM | FLAG_AUTH];

    let bytes = value.as_bytes();
    let len = bytes.len();
    let mut found = Vec::new();
    let mut mask = FLAG_ANY_TRIGGER;
    let mut pem_skip_until = 0usize;
    let mut i = 0usize;

    while i < len {
        let b = bytes[i];
        let flags = BYTE_FLAGS[b as usize];
        let active = flags & mask;
        mask = NEXT_MASK[(flags >> 7) as usize];
        if active == 0 {
            i += 1;
            continue;
        }

        // Fast second-byte prefilter to reject >95% of trigger bytes without leaving the hot loop.
        let Some(&next) = bytes.get(i + 1) else {
            break;
        };
        let next_lc = next | 0x20;
        let maybe_match = match b {
            b'-' => next == b'-',
            b'A' => next == b'K' || matches!(next_lc, b'u' | b'p') || next == b'_' || next == b' ',
            b'a' => matches!(next_lc, b'u' | b'p') || next == b'_' || next == b' ',
            b's' => next == b'k' || next_lc == b'e' || next == b'_' || next == b' ',
            b'S' => next_lc == b'e' || next == b'_' || next == b' ',
            b'g' => matches!(next, b'h' | b'i' | b'l'),
            b'x' => next == b'o',
            b't' | b'T' => next_lc == b'o' || next == b'_' || next == b' ',
            b'p' | b'P' => matches!(next_lc, b'a' | b'w') || next == b'_' || next == b' ',
            b'b' | b'B' => next_lc == b'e' || next == b'_',
            b'_' => true,
            _ => false,
        };
        if !maybe_match {
            i += 1;
            continue;
        }

        if check_triggers_at(
            value,
            bytes,
            i,
            active,
            &mut pem_skip_until,
            &mut found,
            stop_on_first,
        ) {
            return Some(found);
        }

        i += 1;
    }

    if stop_on_first {
        return None;
    }
    if found.len() > 1 {
        found.sort_by_key(|entry| (entry.start, std::cmp::Reverse(entry.end)));
    }
    Some(keep_uncovered(found))
}

#[cold]
#[inline(never)]
fn check_triggers_at(
    value: &str,
    bytes: &[u8],
    i: usize,
    active: u8,
    pem_skip_until: &mut usize,
    found: &mut Vec<SecretMatch>,
    stop_on_first: bool,
) -> bool {
    if (active & FLAG_PEM) != 0
        && i >= *pem_skip_until
        && bytes.get(i + 1) == Some(&b'-')
        && let Some((span, next_skip)) = match_pem_block(value, i)
    {
        *pem_skip_until = next_skip;
        if let Some(m) = span {
            found.push(m);
            if stop_on_first {
                return true;
            }
        }
    }

    if (active & FLAG_TOKEN) != 0
        && let Some(m) = match_token_prefix(bytes, i)
    {
        found.push(m);
        if stop_on_first {
            return true;
        }
    }

    let mut auth_word_no_sep = false;
    if (active & FLAG_AUTH) != 0 && bytes.get(i + 1).is_some_and(|&next| (next | 0x20) == b'u') {
        match match_authorization_header(value, bytes, i) {
            AuthHeaderOutcome::Matched(m) => {
                found.push(m);
                if stop_on_first {
                    return true;
                }
            }
            AuthHeaderOutcome::WordWithoutSeparator => {
                auth_word_no_sep = true;
            }
            AuthHeaderOutcome::NoMatch => {}
        }
    }

    let mut cred_word_matched = false;
    if (active & FLAG_CRED) != 0
        && let Some(name_end) = solid_credential_name_at(bytes, i)
    {
        cred_word_matched = true;
        if let Some(end) = assignment_value_end(value, bytes, name_end) {
            found.push(SecretMatch {
                class: SecretClass::CredentialAssignment,
                start: i,
                end,
            });
            if stop_on_first {
                return true;
            }
        }
    }

    if (active & FLAG_SPLIT) != 0
        && !cred_word_matched
        && !auth_word_no_sep
        && let Some(name_end) = split_credential_name_end(bytes, i)
        && let Some(end) = assignment_value_end(value, bytes, name_end)
    {
        found.push(SecretMatch {
            class: SecretClass::SplitCredentialAssignment,
            start: i,
            end,
        });
        if stop_on_first {
            return true;
        }
    }

    false
}

/// Replace every secret-like span with [`MASK`].
///
/// The mask is three characters and the surrounding text is preserved exactly, so redacting an
/// already-redacted value changes nothing.
pub fn redact_secret_like_material(value: &str) -> String {
    let spans = scan_secret_like_material(value);
    if spans.is_empty() {
        return value.to_owned();
    }
    let mut out = String::with_capacity(value.len());
    let mut cursor = 0usize;
    for span in spans {
        out.push_str(&value[cursor..span.start]);
        out.push_str(MASK);
        cursor = span.end;
    }
    out.push_str(&value[cursor..]);
    out
}

/// The secret classes present in `value`, without spans.
pub fn secret_classes(value: &str) -> Vec<SecretClass> {
    let mut classes: Vec<SecretClass> = Vec::new();
    for entry in scan_secret_like_material(value) {
        if !classes.contains(&entry.class) {
            classes.push(entry.class);
        }
    }
    classes
}

#[inline]
fn is_word_byte(byte: u8) -> bool {
    (BYTE_FLAGS[byte as usize] & FLAG_WORD) != 0
}

#[inline]
fn starts_with_ignore_ascii_bytes(value: &[u8], prefix: &[u8]) -> bool {
    value
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

#[inline]
fn is_ascii_value_delimiter(byte: u8) -> bool {
    // Include 0x0B (vertical tab) to match `char::is_whitespace` on all ASCII bytes.
    byte.is_ascii_whitespace()
        || byte == 0x0B
        || matches!(
            byte,
            b'"' | b'\'' | b'<' | b'>' | b',' | b'}' | b']' | b')' | b'`'
        )
}

#[inline]
fn is_value_delimiter(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '"' | '\'' | '<' | '>' | ',' | '}' | ']' | ')' | '`')
}

// PERF-DIVERGENCE(docs/cleanroom/specs/memory-redact.md): compares ASCII case-insensitively on
// `&str`/`&[u8]` directly (dispatched by first byte) instead of allocating a lowercased `String`
// for every candidate value. Output is identical.
fn is_placeholder(value: &str) -> bool {
    let bytes = value.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    match first {
        b'$' => true,
        b'{' => bytes.starts_with(b"{{"),
        b'b' | b'B' => value.eq_ignore_ascii_case("bearer"),
        b'c' | b'C' => value.eq_ignore_ascii_case("changeme"),
        b'e' | b'E' => {
            value.eq_ignore_ascii_case("example") || starts_with_ignore_ascii_bytes(bytes, b"env.")
        }
        b'f' | b'F' => {
            value.eq_ignore_ascii_case("false") || value.eq_ignore_ascii_case("filtered")
        }
        b'n' | b'N' => value.eq_ignore_ascii_case("none") || value.eq_ignore_ascii_case("null"),
        b'o' | b'O' => starts_with_ignore_ascii_bytes(bytes, b"os.environ"),
        b'p' | b'P' => {
            value.eq_ignore_ascii_case("placeholder")
                || starts_with_ignore_ascii_bytes(bytes, b"process.env.")
        }
        b'r' | b'R' => value.eq_ignore_ascii_case("redacted"),
        b't' | b'T' => value.eq_ignore_ascii_case("true"),
        b'u' | b'U' => value.eq_ignore_ascii_case("undefined"),
        _ => false,
    }
}

fn match_pem_block(value: &str, begin: usize) -> Option<(Option<SecretMatch>, usize)> {
    const BEGIN_PREFIX: &str = "-----BEGIN ";
    const KEY_SUFFIX: &str = "PRIVATE KEY-----";
    const END_PREFIX: &str = "-----END ";

    if !value.as_bytes()[begin..].starts_with(BEGIN_PREFIX.as_bytes()) {
        return None;
    }
    let Some(head) = value[begin..].find(KEY_SUFFIX) else {
        return Some((None, value.len()));
    };
    let head_end = begin + head + KEY_SUFFIX.len();
    let Some(tail) = value[head_end..].find(END_PREFIX) else {
        return Some((None, head_end));
    };
    let tail_start = head_end + tail;
    let Some(tail_len) = value[tail_start..].find(KEY_SUFFIX) else {
        return Some((None, head_end));
    };
    let end = tail_start + tail_len + KEY_SUFFIX.len();
    Some((
        Some(SecretMatch {
            class: SecretClass::PemBlock,
            start: begin,
            end,
        }),
        end,
    ))
}

#[inline]
fn match_token_prefix(bytes: &[u8], start: usize) -> Option<SecretMatch> {
    let rest = &bytes[start..];
    let (class, len) = match rest[0] {
        b'A' if rest.len() >= 20
            && rest[1..4] == *b"KIA"
            && rest[4..20]
                .iter()
                .all(|byte| byte.is_ascii_digit() || byte.is_ascii_uppercase()) =>
        {
            (SecretClass::AwsAccessKey, 20)
        }
        b's' if rest.starts_with(b"sk-") => {
            let len = token_run_bytes(rest)?;
            if len > 3 {
                (SecretClass::OpenaiKey, len)
            } else {
                return None;
            }
        }
        b'g' if rest.starts_with(b"ghp_")
            || rest.starts_with(b"github_pat_")
            || rest.starts_with(b"glpat-") =>
        {
            let len = token_run_bytes(rest)?;
            if len > 5 {
                (SecretClass::VendorToken, len)
            } else {
                return None;
            }
        }
        b'x' if rest.len() >= 5
            && rest[1..3] == *b"ox"
            && matches!(rest[3], b'b' | b'p' | b'a' | b'r' | b's')
            && rest[4] == b'-' =>
        {
            let len = token_run_bytes(rest)?;
            if len > 5 {
                (SecretClass::VendorToken, len)
            } else {
                return None;
            }
        }
        _ => return None,
    };
    Some(SecretMatch {
        class,
        start,
        end: start + len,
    })
}

#[inline]
fn token_run_bytes(bytes: &[u8]) -> Option<usize> {
    let mut end = 0usize;
    while end < bytes.len() {
        let b = bytes[end];
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.') {
            end += 1;
        } else {
            break;
        }
    }
    (end > 0).then_some(end)
}

enum AuthHeaderOutcome {
    Matched(SecretMatch),
    WordWithoutSeparator,
    NoMatch,
}

// PERF-DIVERGENCE(docs/cleanroom/specs/memory-redact.md): the previous implementation called
// `tail.find(':')` all the way to EOF for every occurrence of `authorization`, causing O(M * N)
// time on prose containing `authorization` and spanning across unrelated text. Bounding the
// pre-colon scan strictly to immediate horizontal whitespace (`' '` / `'\t'`) guarantees O(N)
// time while matching all real `Authorization: Bearer <token>` headers (including mixed case and
// spaces/tabs before `:`).
fn match_authorization_header(value: &str, bytes: &[u8], start: usize) -> AuthHeaderOutcome {
    const NEEDLE: &[u8] = b"authorization";
    const BEARER: &[u8] = b"bearer";

    let Some(head) = bytes.get(start..start + NEEDLE.len()) else {
        return AuthHeaderOutcome::NoMatch;
    };
    if !head.eq_ignore_ascii_case(NEEDLE) {
        return AuthHeaderOutcome::NoMatch;
    }
    let mut cursor = start + NEEDLE.len();
    while matches!(bytes.get(cursor), Some(b' ' | b'\t')) {
        cursor += 1;
    }
    match bytes.get(cursor) {
        Some(&b':') => cursor += 1,
        Some(&b'=') => return AuthHeaderOutcome::NoMatch,
        _ => return AuthHeaderOutcome::WordWithoutSeparator,
    }
    while matches!(bytes.get(cursor), Some(b' ' | b'\t')) {
        cursor += 1;
    }
    let Some(bearer) = bytes.get(cursor..cursor + BEARER.len()) else {
        return AuthHeaderOutcome::NoMatch;
    };
    if !bearer.eq_ignore_ascii_case(BEARER) {
        return AuthHeaderOutcome::NoMatch;
    }
    cursor += BEARER.len();
    while matches!(bytes.get(cursor), Some(b' ' | b'\t')) {
        cursor += 1;
    }
    let Some(len) = token_run_bytes(&bytes[cursor..]) else {
        return AuthHeaderOutcome::NoMatch;
    };
    let candidate = &value[cursor..cursor + len];
    if is_placeholder(candidate) {
        return AuthHeaderOutcome::NoMatch;
    }
    AuthHeaderOutcome::Matched(SecretMatch {
        class: SecretClass::AuthorizationHeader,
        start,
        end: cursor + len,
    })
}

// PERF-DIVERGENCE(docs/cleanroom/specs/memory-redact.md): normalizes candidate identifier bytes
// into an 8-byte stack buffer (ASCII case-insensitive, skipping `_` and `-`) instead of calling
// `token.replace(['-', '_'], "").to_ascii_lowercase()`, eliminating two heap `String` allocations
// per scanned identifier. Output is identical.
#[inline]
fn solid_credential_name_at(bytes: &[u8], start: usize) -> Option<usize> {
    let mut end = start;
    while end < bytes.len() && is_word_byte(bytes[end]) {
        end += 1;
    }
    if end == start {
        return None;
    }
    matches_credential_name_bytes(&bytes[start..end]).then_some(end)
}

#[inline]
fn matches_credential_name_bytes(token: &[u8]) -> bool {
    let mut buf = [0u8; 8];
    let mut len = 0usize;
    for &b in token {
        if b == b'_' || b == b'-' {
            continue;
        }
        if len == buf.len() {
            return false;
        }
        buf[len] = b.to_ascii_lowercase();
        len += 1;
    }
    matches!(
        &buf[..len],
        b"token" | b"secret" | b"password" | b"passwd" | b"pwd" | b"apikey" | b"bearer"
    )
}

#[inline]
fn split_credential_name_end(bytes: &[u8], start: usize) -> Option<usize> {
    match bytes[start].to_ascii_lowercase() {
        b'a' => match_split_name(bytes, start, b"authorization")
            .or_else(|| match_split_name(bytes, start, b"apikey")),
        b'p' => match_split_name(bytes, start, b"password")
            .or_else(|| match_split_name(bytes, start, b"passwd")),
        b's' => match_split_name(bytes, start, b"secret"),
        b't' => match_split_name(bytes, start, b"token"),
        _ => None,
    }
}

#[inline]
fn match_split_name(bytes: &[u8], start: usize, expected: &[u8]) -> Option<usize> {
    let mut cursor = start;
    let last = expected.len() - 1;
    for (idx, &exp) in expected.iter().enumerate() {
        let &b = bytes.get(cursor)?;
        if b.to_ascii_lowercase() != exp {
            return None;
        }
        cursor += 1;
        if idx < last {
            while bytes.get(cursor) == Some(&b' ') {
                cursor += 1;
            }
        }
    }
    Some(cursor)
}

// PERF-DIVERGENCE(docs/cleanroom/specs/memory-redact.md): bounds quoted (`"..."`, `'...'`),
// bracketed (`[...]`), and unquoted value scans to the 256-byte limit so an unclosed quote or
// bracket cannot scan to EOF. Output is identical because values longer than 256 bytes are
// rejected.
fn assignment_value_end(value: &str, bytes: &[u8], name_end: usize) -> Option<usize> {
    const MAX_VALUE_LEN: usize = 256;

    let mut cursor = name_end;
    while matches!(bytes.get(cursor), Some(b' ' | b'\t')) {
        cursor += 1;
    }
    let &separator = bytes.get(cursor)?;
    if separator != b'=' && separator != b':' {
        return None;
    }
    cursor += 1;
    while matches!(bytes.get(cursor), Some(b' ' | b'\t')) {
        cursor += 1;
    }
    let rest_bytes = bytes.get(cursor..)?;
    let &first = rest_bytes.first()?;
    let rest = &value[cursor..];
    let (len, close) = match first {
        quote @ (b'"' | b'\'') => {
            // Total length = 1 (open) + end + 1 (close) <= 256 => close must be in first 255 body bytes.
            let body = &rest_bytes[1..];
            let limit = body.len().min(MAX_VALUE_LEN - 1);
            let end = body[..limit].iter().position(|&b| b == quote)?;
            (end + 2, true)
        }
        b'[' => {
            let limit = rest_bytes.len().min(MAX_VALUE_LEN);
            let end = rest_bytes[..limit].iter().position(|&b| b == b']')?;
            (end + 1, true)
        }
        _ => {
            let mut len = 0usize;
            while len < rest_bytes.len() && len <= MAX_VALUE_LEN {
                let b = rest_bytes[len];
                if b < 0x80 {
                    if is_ascii_value_delimiter(b) {
                        break;
                    }
                    len += 1;
                } else {
                    let Some(ch) = rest[len..].chars().next() else {
                        break;
                    };
                    if is_value_delimiter(ch) {
                        break;
                    }
                    len += ch.len_utf8();
                }
            }
            (len, false)
        }
    };
    if len == 0 || len > MAX_VALUE_LEN {
        return None;
    }
    let candidate = &rest[..len];
    let bare = if close {
        candidate.trim_matches(['"', '\'', '[', ']'])
    } else {
        candidate
    };
    if is_placeholder(bare) {
        return None;
    }
    Some(cursor + len)
}

fn keep_uncovered(mut spans: Vec<SecretMatch>) -> Vec<SecretMatch> {
    let mut kept: Vec<SecretMatch> = Vec::with_capacity(spans.len());
    for span in spans.drain(..) {
        match kept.last_mut() {
            Some(last) if span.start < last.end => {
                if span.end > last.end {
                    last.end = span.end;
                }
            }
            _ => kept.push(span),
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redacted(value: &str) -> String {
        redact_secret_like_material(value)
    }

    #[test]
    fn an_aws_key_is_masked_and_the_surrounding_text_survives() {
        let text = "use AKIAIOSFODNN7EXAMPLE for the bucket";
        assert_eq!(redacted(text), "use *** for the bucket");
        assert!(contains_secret_like_material(text));
    }

    #[test]
    fn an_aws_shaped_token_of_the_wrong_length_is_not_a_key() {
        assert!(!contains_secret_like_material("AKIASHORT"));
        assert!(!contains_secret_like_material("AKIAIOSFODNN7EXAMPL"));
    }

    #[test]
    fn a_credential_assignment_is_masked_whole() {
        let text = "password = hunter2!";
        assert_eq!(redacted(text), "***");
        assert_eq!(
            scan_secret_like_material(text)[0].class,
            SecretClass::CredentialAssignment
        );
    }

    #[test]
    fn a_colon_assignment_is_matched_too() {
        let text = "config: api_key: abc123def";
        assert!(redacted(text).contains(MASK));
        assert!(!redacted(text).contains("abc123def"));
    }

    #[test]
    fn placeholders_and_environment_references_are_left_alone() {
        for text in [
            "password: changeme",
            "token: process.env.GITHUB_TOKEN",
            "secret: ${SECRET}",
            "api_key: {{ key }}",
            "pwd: [redacted]",
            "token: none",
        ] {
            assert!(
                !contains_secret_like_material(text),
                "should not match: {text}"
            );
        }
    }

    #[test]
    fn a_multi_byte_value_shorter_or_longer_than_a_placeholder_prefix_is_scanned() {
        // Each value puts a prefix length (4, 10 or 12 bytes) inside a three-byte character.
        for value in ["비밀번호·메일·토큰처럼", "비밀번호입니다", "호호"] {
            assert_eq!(redacted(&format!("token: {value}")), MASK, "{value}");
        }
    }

    #[test]
    fn an_authorization_header_is_masked() {
        let text = "Authorization: Bearer abcdef123456";
        assert_eq!(redacted(text), "***");
        assert_eq!(
            scan_secret_like_material(text)[0].class,
            SecretClass::AuthorizationHeader
        );
    }

    #[test]
    fn an_authorization_header_with_a_placeholder_is_left_alone() {
        assert!(!contains_secret_like_material(
            "Authorization: Bearer ${TOKEN}"
        ));
    }

    #[test]
    fn an_openai_key_is_masked() {
        let text = "OPENAI=sk-proj-abc123DEF456";
        let out = redacted(text);
        assert!(!out.contains("sk-proj"));
        assert!(out.contains(MASK));
    }

    #[test]
    fn a_github_token_is_masked() {
        let text = "ghp_abcdefghijklmnopqrstuvwxyz0123";
        assert_eq!(redacted(text), MASK);
        assert_eq!(
            scan_secret_like_material(text)[0].class,
            SecretClass::VendorToken
        );
    }

    #[test]
    fn a_pem_private_key_block_is_masked_as_one_span() {
        let text =
            "before\n-----BEGIN RSA PRIVATE KEY-----\nMIIEow\n-----END RSA PRIVATE KEY-----\nafter";
        assert_eq!(redacted(text), "before\n***\nafter");
        assert_eq!(
            scan_secret_like_material(text)[0].class,
            SecretClass::PemBlock
        );
    }

    #[test]
    fn a_split_credential_name_is_still_caught() {
        let text = "a u t h o r i z a t i o n : abc123456";
        let out = redacted(text);
        assert!(!out.contains("abc123456"));
        assert_eq!(
            scan_secret_like_material(text)[0].class,
            SecretClass::SplitCredentialAssignment
        );
    }

    #[test]
    fn the_word_secret_without_an_assignment_is_not_a_secret() {
        assert!(!contains_secret_like_material("this is a secret project"));
        assert!(!contains_secret_like_material(
            "tokens are stored in the bank"
        ));
    }

    #[test]
    fn offsets_slice_back_to_the_matched_text() {
        let text = "prefix ghp_abcdefghijklmnop suffix";
        let span = scan_secret_like_material(text)[0];
        assert_eq!(span.slice(text), "ghp_abcdefghijklmnop");
    }

    #[test]
    fn redaction_is_idempotent() {
        let text = "token: abc123 and ghp_abcdefghijklmnop";
        let once = redacted(text);
        assert_eq!(redacted(&once), once);
    }

    #[test]
    fn scanning_a_non_ascii_value_does_not_panic() {
        for text in [
            "한국어 메모리에 저장된 내용",
            "🚀🚀🚀",
            "한국어 ghp_abcdefghijklmnop 뒤",
            "앞 AKIAIOSFODNN7EXAMPLE 뒤",
            "authorization: bearer 한국어토큰",
        ] {
            let _ = scan_secret_like_material(text);
            let _ = redacted(text);
            let _ = secret_classes(text);
        }
    }

    #[test]
    fn a_secret_after_non_ascii_text_is_still_masked() {
        let out = redacted("한국어 ghp_abcdefghijklmnop");
        assert!(!out.contains("ghp_"));
        assert!(out.contains(MASK));
    }

    #[test]
    fn several_secrets_in_one_value_are_all_masked() {
        let text = "a=ghp_abcdefghijklmnop b=AKIAIOSFODNN7EXAMPLE";
        let out = redacted(text);
        assert!(!out.contains("ghp_"));
        assert!(!out.contains("AKIA"));
        assert_eq!(out.matches(MASK).count(), 2);
    }

    #[test]
    fn a_clean_value_round_trips_unchanged() {
        let text = "The memory bank stores dated facts.";
        assert_eq!(redacted(text), text);
        assert!(scan_secret_like_material(text).is_empty());
    }

    #[test]
    fn classes_are_reported_once_each_in_position_order() {
        let text = "ghp_abcdefghijklmnop then AKIAIOSFODNN7EXAMPLE";
        assert_eq!(
            secret_classes(text),
            [SecretClass::VendorToken, SecretClass::AwsAccessKey]
        );
    }

    #[test]
    fn a_key_at_the_very_start_is_found() {
        assert!(contains_secret_like_material("AKIAIOSFODNN7EXAMPLE"));
        assert!(contains_secret_like_material("sk-abc123def456"));
    }

    #[test]
    fn a_longer_value_keeps_its_trailing_delimiter() {
        let text = "password: \"hunter2\"";
        assert_eq!(redacted(text), "***");
    }

    #[test]
    fn two_megabyte_authorization_prose_stays_linear_and_uncorrupted() {
        let chunk = "The authorization policy governs authorization checks across all authorization layers without colons.\n";
        let mut prose = String::with_capacity(2 * 1024 * 1024 + 256);
        while prose.len() < 2 * 1024 * 1024 {
            prose.push_str(chunk);
        }
        assert!(scan_secret_like_material(&prose).is_empty());
        assert!(!contains_secret_like_material(&prose));

        let prefix_len = prose.len();
        prose.push_str("Authorization: Bearer real_tok_987654\n");
        let spans = scan_secret_like_material(&prose);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].class, SecretClass::AuthorizationHeader);
        assert_eq!(spans[0].start, prefix_len);
        assert_eq!(
            spans[0].slice(&prose),
            "Authorization: Bearer real_tok_987654"
        );

        let out = redacted(&prose);
        assert_eq!(out.len(), prefix_len + MASK.len() + 1);
        assert!(out.ends_with("***\n"));
    }

    #[test]
    fn mixed_case_and_spaced_authorization_headers_and_multiline_headers() {
        let mixed = "AuThOrIzAtIoN   : Bearer tok_Mixed_123.456";
        let spans = scan_secret_like_material(mixed);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].class, SecretClass::AuthorizationHeader);
        assert_eq!(redacted(mixed), MASK);

        let tabbed = "AuThOrIzAtIoN\t:\tBearer\ttok_Tabbed_789";
        let spans = scan_secret_like_material(tabbed);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].class, SecretClass::AuthorizationHeader);
        assert_eq!(redacted(tabbed), MASK);

        let multiline = "Host: api.example.com\r\nAuThOrIzAtIoN   : Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjMifQ.sig_val\r\nAccept: application/json\r\n";
        let out = redacted(multiline);
        assert_eq!(
            out,
            "Host: api.example.com\r\n***\r\nAccept: application/json\r\n"
        );
        assert_eq!(
            secret_classes(multiline),
            vec![SecretClass::AuthorizationHeader]
        );

        // Prose with authorization followed later by an unrelated colon must NOT span across text.
        let non_header = "authorization failed in module foo: Bearer should_not_span";
        assert!(!contains_secret_like_material(non_header));
    }

    #[test]
    fn jwt_vendor_tokens_and_credential_assignments() {
        let jwt = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJ1c2VyMSJ9.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";
        let auth_jwt = format!("Authorization: Bearer {jwt}");
        assert_eq!(redacted(&auth_jwt), MASK);
        assert_eq!(
            scan_secret_like_material(&auth_jwt)[0].class,
            SecretClass::AuthorizationHeader
        );

        let token_jwt = format!("token={jwt}");
        assert_eq!(redacted(&token_jwt), MASK);
        assert_eq!(
            scan_secret_like_material(&token_jwt)[0].class,
            SecretClass::CredentialAssignment
        );

        for vendor in [
            "ghp_1234567890abcdef",
            "github_pat_11ABCDEF_xyz",
            "glpat-abcdef123456",
            "xoxb-1234-5678-abcd",
            "xoxp-1234-5678-abcd",
            "xoxa-1234-5678-abcd",
            "xoxr-1234-5678-abcd",
            "xoxs-1234-5678-abcd",
        ] {
            let spans = scan_secret_like_material(vendor);
            assert_eq!(spans.len(), 1, "expected vendor match for {vendor}");
            assert_eq!(spans[0].class, SecretClass::VendorToken);
            assert_eq!(redacted(vendor), MASK);
        }

        // Word-boundary check: prefix embedded inside a word must not match.
        let embedded_aws = concat!("prefixAKIA", "0123456789ABCDEF");
        assert!(!contains_secret_like_material(embedded_aws));
        assert!(!contains_secret_like_material("myghp_1234567890abcdef"));
        assert!(!contains_secret_like_material("task-1234567890"));

        // Credential assignment variants: underscored, uppercase, quoted, bracketed, and hyphenated.
        assert_eq!(redacted("API_KEY: secret_value_123"), MASK);
        assert_eq!(redacted("_api_key = 'single_quoted_val'"), MASK);
        assert_eq!(redacted("SECRET = [bracketed_val]"), MASK);
        // `api-key` splits at `-` (non-word byte), matching reference behavior (not a solid word).
        assert!(!contains_secret_like_material("api-key=plain_val_123"));
        // Unclosed quote does not scan to EOF or match.
        let unclosed = format!("token = \"unclosed {}", "x".repeat(4096));
        assert!(!contains_secret_like_material(&unclosed));
    }

    #[test]
    fn pem_blocks_incomplete_and_multiple() {
        let incomplete_no_key = "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----";
        assert!(!contains_secret_like_material(incomplete_no_key));

        let incomplete_no_end = concat!(
            "-----BEGIN EC ",
            "PRIVATE KEY-----\nMHcCAQEEI...\nno end marker here"
        );
        assert!(!contains_secret_like_material(incomplete_no_end));

        let two_pems = concat!(
            "a\n-----BEGIN RSA ",
            "PRIVATE KEY-----\nAAA\n-----END RSA ",
            "PRIVATE KEY-----\nb\n-----BEGIN ",
            "PRIVATE KEY-----\nBBB\n-----END ",
            "PRIVATE KEY-----\nc"
        );
        let spans = scan_secret_like_material(two_pems);
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].class, SecretClass::PemBlock);
        assert_eq!(spans[1].class, SecretClass::PemBlock);
        assert_eq!(redacted(two_pems), "a\n***\nb\n***\nc");
    }

    #[test]
    fn utf8_cjk_and_overlapping_spans_preserve_exact_precedence() {
        // CJK & emoji directly adjacent to secrets (no ASCII space required).
        let aws = concat!("AKIA", "0123456789ABCDEF");
        let adjacent = format!("키{aws}끝 🚀sk-abc123def456한글 token=비밀값\u{3000}다음");
        let spans = scan_secret_like_material(&adjacent);
        assert_eq!(spans.len(), 3);
        assert_eq!(spans[0].class, SecretClass::AwsAccessKey);
        assert_eq!(spans[0].slice(&adjacent), aws);
        assert_eq!(spans[1].class, SecretClass::OpenaiKey);
        assert_eq!(spans[1].slice(&adjacent), "sk-abc123def456");
        assert_eq!(spans[2].class, SecretClass::CredentialAssignment);
        assert_eq!(spans[2].slice(&adjacent), "token=비밀값");
        assert_eq!(redacted(&adjacent), "키***끝 🚀***한글 ***\u{3000}다음");

        // Overlapping spans: CredentialAssignment covers inner VendorToken.
        let overlap_cred = "token = ghp_abcdefghijklmnop";
        let spans = scan_secret_like_material(overlap_cred);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].class, SecretClass::CredentialAssignment);
        assert_eq!(redacted(overlap_cred), MASK);

        // Overlapping spans: AuthorizationHeader covers inner OpenaiKey.
        let overlap_auth = "Authorization: Bearer sk-abc123def456";
        let spans = scan_secret_like_material(overlap_auth);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].class, SecretClass::AuthorizationHeader);
        assert_eq!(redacted(overlap_auth), MASK);

        // Overlapping spans: PemBlock covers inner token assignment and AWS key.
        let overlap_pem = format!(
            "-----BEGIN RSA {}-----\ntoken=inner123 {aws}\n-----END RSA {}-----",
            "PRIVATE KEY", "PRIVATE KEY"
        );
        let spans = scan_secret_like_material(&overlap_pem);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].class, SecretClass::PemBlock);
        assert_eq!(redacted(&overlap_pem), MASK);

        // Same-span tie: CredentialAssignment wins over SplitCredentialAssignment.
        let tie = "password = hunter2";
        let spans = scan_secret_like_material(tie);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].class, SecretClass::CredentialAssignment);
    }

    #[test]
    fn single_pass_matches_reference_oracle_across_corpus() {
        // Reference multi-pass oracle (with bounded pre-colon whitespace in auth headers).
        fn ref_scan(value: &str) -> Vec<SecretMatch> {
            let mut found = Vec::new();
            // 1. PEM blocks
            let mut offset = 0usize;
            while let Some(begin) = value[offset..].find("-----BEGIN ") {
                let begin = offset + begin;
                let Some(head) = value[begin..].find("PRIVATE KEY-----") else {
                    break;
                };
                let head_end = begin + head + "PRIVATE KEY-----".len();
                let Some(tail) = value[head_end..].find("-----END ") else {
                    offset = head_end;
                    continue;
                };
                let tail_start = head_end + tail;
                let Some(tail_len) = value[tail_start..].find("PRIVATE KEY-----") else {
                    offset = head_end;
                    continue;
                };
                let end = tail_start + tail_len + "PRIVATE KEY-----".len();
                found.push(SecretMatch {
                    class: SecretClass::PemBlock,
                    start: begin,
                    end,
                });
                offset = end;
            }
            // 2. Token prefixes
            let mut prev: Option<char> = None;
            for (start, ch) in value.char_indices() {
                let prev_word = prev.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
                prev = Some(ch);
                if prev_word {
                    continue;
                }
                if let Some(m) = match_token_prefix(value.as_bytes(), start) {
                    found.push(m);
                }
            }
            // 3. Authorization headers (bounded whitespace before `:`)
            for (start, _) in value.char_indices() {
                if let AuthHeaderOutcome::Matched(m) =
                    match_authorization_header(value, value.as_bytes(), start)
                {
                    found.push(m);
                }
            }
            // 4. Solid credential assignments (using original String normalization)
            let bytes = value.as_bytes();
            let names = [
                "token", "secret", "password", "passwd", "pwd", "apikey", "bearer",
            ];
            let mut start = 0usize;
            while start < bytes.len() {
                if start > 0 && is_word_byte(bytes[start - 1]) {
                    start += 1;
                    continue;
                }
                let mut end = start;
                while end < bytes.len() && is_word_byte(bytes[end]) {
                    end += 1;
                }
                if end == start {
                    start += 1;
                    continue;
                }
                let normalized = value[start..end]
                    .replace(['-', '_'], "")
                    .to_ascii_lowercase();
                if names.contains(&normalized.as_str()) {
                    if let Some(val_end) = assignment_value_end(value, bytes, end) {
                        found.push(SecretMatch {
                            class: SecretClass::CredentialAssignment,
                            start,
                            end: val_end,
                        });
                    }
                    start = end;
                } else {
                    start += 1;
                }
            }
            // 5. Split credential assignments
            for (start, _) in value.char_indices() {
                let prev_word = value[..start]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
                if prev_word {
                    continue;
                }
                if let Some(end) = split_credential_name_end(bytes, start)
                    && let Some(val_end) = assignment_value_end(value, bytes, end)
                {
                    found.push(SecretMatch {
                        class: SecretClass::SplitCredentialAssignment,
                        start,
                        end: val_end,
                    });
                }
            }
            found.sort_by_key(|e| (e.start, std::cmp::Reverse(e.end)));
            keep_uncovered(found)
        }

        let aws = concat!("AKIA", "0123456789ABCDEF");
        let pem = format!(
            "-----BEGIN RSA {}-----\nBODY\n-----END RSA {}-----",
            "PRIVATE KEY", "PRIVATE KEY"
        );
        let corpus = vec![
            "".to_owned(),
            "plain text with no secrets at all".to_owned(),
            format!("prefix {aws} suffix"),
            "sk-proj-1234567890 and ghp_abcdefghijklmnop and glpat-12345678".to_owned(),
            "xoxb-123456 xoxp-123456 xoxa-123456 xoxr-123456 xoxs-123456".to_owned(),
            "AuThOrIzAtIoN   : Bearer tok_123456 and XAuthorization: Bearer tok_789".to_owned(),
            "password = hunter2! api_key: abc123 _TOKEN_=\"quoted\" pwd=[secret]".to_owned(),
            "p a s s w o r d : split_secret and a u t h o r i z a t i o n = split_tok".to_owned(),
            "p a s s w d = split_pw and a p i k e y : split_key and s e c r e t : s1".to_owned(),
            "t o k e n : t1 and bearer: real_bearer_val".to_owned(),
            "token: changeme password: process.env.PW secret: ${S} pwd: [redacted]".to_owned(),
            format!("한국어{aws}🚀 token=비밀번호입니다 {pem} end"),
            "api-key=not_solid_word authorization without colon".to_owned(),
            "token = ghp_abcdefghijklmnop authorization: Bearer sk-abc123456".to_owned(),
            "token: \x0Bvalue_after_vtab and token: val\x0Bnext".to_owned(),
        ];

        for sample in &corpus {
            let expected = ref_scan(sample);
            let actual = scan_secret_like_material(sample);
            assert_eq!(actual, expected, "span mismatch on sample: {sample:?}");
            assert_eq!(
                contains_secret_like_material(sample),
                !expected.is_empty(),
                "contains mismatch on sample: {sample:?}"
            );
        }
    }
}
