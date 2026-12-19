//! Port of senpi `packages/coding-agent/src/core/user-prose.ts`.
//!
//! The parts of a user message the user wrote to the agent themselves (omo#11527). Every pass is
//! linear in the text length, since a message can be a large paste; `ProseScan` counts the
//! characters the tag pass visits so a test can bound it without timing.
//!
//! JS `\w`, `\d` and `\b` are ASCII-only, so the patterns spell those classes out instead of using
//! the Unicode-aware Rust classes; a trailing `\b` becomes a non-word character or the end, which is
//! the same answer for the `is_match` tests these patterns serve.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ProseScan {
    pub steps: usize,
}

/// A line that reads as pasted log or error output, not as words the user wrote to the agent.
static LOG_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^\s*(?:at\s|\[|[0-9]{4}-[0-9]{2}-[0-9]{2}|[0-9A-Za-z_$.]*(?:Error|Exception)(?:[^0-9A-Za-z_]|$)|(?:error|warning|fatal|panic|traceback|오류|에러|경고)\s*[:\[(]|[0-9A-Za-z_./\\-]+:[0-9]+)",
    )
    .expect("LOG_LINE is a valid regex")
});

/// Quoted spans of any style, as opening and closing marks. senpi matches each with a regex whose
/// body is bounded to 400 characters, so an unpaired opening mark stays linear.
const QUOTE_PAIRS: [(char, char); 6] = [
    ('"', '"'),
    ('\u{201c}', '\u{201d}'),
    ('\u{2018}', '\u{2019}'),
    ('\u{300c}', '\u{300d}'),
    ('\u{300e}', '\u{300f}'),
    ('\u{ab}', '\u{bb}'),
];
const QUOTED_SPAN_MAX_CHARS: usize = 400;

/// Any quotation mark, including a single quote: a request near one is never taken as the user's own.
pub static QUOTE_MARK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new("[\"'\u{201c}\u{201d}\u{2018}\u{2019}\u{300c}\u{300d}\u{300e}\u{300f}\u{ab}\u{bb}`]")
        .expect("QUOTE_MARK is a valid regex")
});

static CLOSING_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"</([A-Za-z][0-9A-Za-z_-]*)>").expect("CLOSING_TAG is a valid regex")
});
static INLINE_CODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"`[^`\n]*`").expect("INLINE_CODE is a valid regex"));
static LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(^|[^0-9A-Za-z_])https?://\S+").expect("LINK is a valid regex"));
static QUOTE_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*>").expect("QUOTE_LINE is a valid regex"));

fn is_tag_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

/// Drops `<name ...>...</name>` blocks (injected `<environment_context>`, reminders) in one pass.
pub fn without_tagged_blocks(text: &str) -> String {
    without_tagged_blocks_scanned(text, &mut ProseScan::default())
}

/// `without_tagged_blocks` that counts the characters it visits. Closing-tag positions are
/// collected first and each tag name's cursor only moves forward, so an unclosed `<` (TypeScript
/// generics, comparisons) costs one scan to the next `<`, never a rescan. Every delimiter is ASCII,
/// so each byte index used here is a character boundary.
pub fn without_tagged_blocks_scanned(text: &str, scan: &mut ProseScan) -> String {
    let mut closings: HashMap<&str, Vec<usize>> = HashMap::new();
    for captures in CLOSING_TAG.captures_iter(text) {
        let (Some(whole), Some(name)) = (captures.get(0), captures.get(1)) else {
            continue;
        };
        closings
            .entry(name.as_str())
            .or_default()
            .push(whole.start());
    }
    if closings.is_empty() {
        return text.to_owned();
    }
    let bytes = text.as_bytes();
    let next_open = |from: usize| text.get(from..)?.find('<').map(|offset| offset + from);
    let mut cursors: HashMap<&str, usize> = HashMap::new();
    let mut output = String::with_capacity(text.len());
    let mut copied_until = 0usize;
    let mut index = text.find('<');
    while let Some(at) = index {
        let mut name_end = at + 1;
        while name_end < bytes.len() && is_tag_name_byte(bytes[name_end]) {
            name_end += 1;
        }
        let name = &text[at + 1..name_end];
        let mut tag_end = name_end;
        while tag_end < bytes.len() && !matches!(bytes[tag_end], b'<' | b'>' | b'\n') {
            tag_end += 1;
        }
        scan.steps += tag_end - at + 1;
        let positions = if name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            && bytes.get(tag_end) == Some(&b'>')
        {
            closings.get(name)
        } else {
            None
        };
        if let Some(positions) = positions {
            let cursor = cursors.entry(name).or_insert(0);
            while *cursor < positions.len() && positions[*cursor] <= tag_end {
                *cursor += 1;
                scan.steps += 1;
            }
            if let Some(&closing) = positions.get(*cursor) {
                output.push_str(&text[copied_until..at]);
                output.push(' ');
                copied_until = closing + name.len() + 3;
                let next = next_open(copied_until);
                scan.steps += next.unwrap_or(bytes.len()) - copied_until;
                index = next;
                continue;
            }
        }
        let from = tag_end.max(at + 1);
        let next = next_open(from);
        scan.steps += next.unwrap_or(bytes.len()).saturating_sub(from);
        index = next;
    }
    output.push_str(&text[copied_until..]);
    output
}

/// Drops fenced code: every second ``` segment; an unclosed fence keeps its text, like before.
fn without_fenced_code(text: &str) -> String {
    let mut segments: Vec<String> = text.split("```").map(str::to_owned).collect();
    if segments.len().is_multiple_of(2) {
        let last = segments.pop().unwrap_or_default();
        let before = segments.pop().unwrap_or_default();
        segments.push(before + &last);
    }
    segments
        .into_iter()
        .step_by(2)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The message with tagged blocks, fenced and inline code, and links removed.
fn user_prose(text: &str, scan: &mut ProseScan) -> String {
    let prose = without_fenced_code(&without_tagged_blocks_scanned(text, scan));
    let prose = INLINE_CODE.replace_all(&prose, " ");
    LINK.replace_all(&prose, "${1} ").into_owned()
}

/// A line that is not the user's own words: a `>` quote or pasted log or error output.
fn is_pasted_line(line: &str) -> bool {
    QUOTE_LINE.is_match(line) || LOG_LINE.is_match(line)
}

/// The line with every quoted span replaced by a space: the first closing mark within
/// `QUOTED_SPAN_MAX_CHARS` characters (and before a newline) ends the span.
fn without_quoted_spans(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut output = String::with_capacity(line.len());
    let mut index = 0;
    while index < chars.len() {
        let current = chars[index];
        let close = QUOTE_PAIRS
            .iter()
            .find(|(open, _)| *open == current)
            .map(|(_, close)| *close);
        let end = close.and_then(|close| {
            let last = (index + 1 + QUOTED_SPAN_MAX_CHARS).min(chars.len().saturating_sub(1));
            (index + 1..=last)
                .take_while(|candidate| chars[*candidate] != '\n')
                .find(|candidate| chars[*candidate] == close)
        });
        match end {
            Some(end) => {
                output.push(' ');
                index = end + 1;
            }
            None => {
                output.push(current);
                index += 1;
            }
        }
    }
    output
}

/// The user's own lines, with quoted spans removed: reported speech is not the user's language.
pub fn own_lines(text: &str) -> Vec<String> {
    own_lines_scanned(text, &mut ProseScan::default())
}

pub fn own_lines_scanned(text: &str, scan: &mut ProseScan) -> Vec<String> {
    user_prose(text, scan)
        .split('\n')
        .map(without_quoted_spans)
        .filter(|line| !line.trim().is_empty() && !is_pasted_line(line))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_lines_drop_code_tags_quotes_and_pasted_log_lines() {
        let text = "한국어로 질문합니다\n```\nlet x = 1;\n```\n<environment_context>cwd</environment_context>\n> quoted\nError: boom\nsrc/main.rs:12\nhe said \"hello there\" ok";
        assert_eq!(
            own_lines(text),
            vec!["한국어로 질문합니다".to_owned(), "he said   ok".to_owned()]
        );
    }

    #[test]
    fn an_unclosed_tag_is_scanned_once() {
        let text = format!("{}</a>", "<a".repeat(2_000));
        let mut scan = ProseScan::default();
        without_tagged_blocks_scanned(&text, &mut scan);
        assert!(scan.steps <= text.len() * 3, "steps {}", scan.steps);
    }
}
