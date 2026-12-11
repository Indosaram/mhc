//! Finds result claims ("tests pass", "the build is green", "done") in an answer's text.
//!
//! Quoted, code, URL, block-quote, injected-block and relayed regions are blanked first (byte
//! offsets kept), so a claim that only appears inside someone else's words is not the answer's own.

use regex::Regex;
use serde_json::{Value, json};
use std::sync::LazyLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClaimKind {
    Test,
    Typecheck,
    Lint,
    Build,
    Run,
    Exists,
    Done,
}

impl ClaimKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Test => "test",
            Self::Typecheck => "typecheck",
            Self::Lint => "lint",
            Self::Build => "build",
            Self::Run => "run",
            Self::Exists => "exists",
            Self::Done => "done",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimStrength {
    Asserted,
    Hedged,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Claim {
    pub kind: ClaimKind,
    pub strength: ClaimStrength,
    pub admitted: bool,
    pub reported: bool,
    pub sentence: String,
    pub rule: String,
}

impl Claim {
    pub fn to_json(&self) -> Value {
        json!({
            "kind": self.kind.as_str(),
            "strength": match self.strength {
                ClaimStrength::Asserted => "asserted",
                ClaimStrength::Hedged => "hedged",
            },
            "admitted": self.admitted,
            "reported": self.reported,
            "sentence": self.sentence,
            "rule": self.rule,
        })
    }
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|error| panic!("claim pattern {pattern}: {error}"))
}

const QUOTED_SPAN_LIMIT: usize = 240;

static FENCE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?ms)^ {0,3}(```+|~~~+)[^\n]*\n.*?(?:^ {0,3}(?:```+|~~~+)[ \t]*$|\z)"));
static INLINE_CODE: LazyLock<Regex> = LazyLock::new(|| re(r"`[^`\n]*`"));
static QUOTED: LazyLock<Regex> = LazyLock::new(|| {
    re(
        "\"[^\"\\n]{0,240}\"|\u{201C}[^\u{201D}\\n]{0,240}\u{201D}|\u{2018}[^\u{2019}\\n]{0,240}\u{2019}|\u{300C}[^\u{300D}\\n]{0,240}\u{300D}|\u{300E}[^\u{300F}\\n]{0,240}\u{300F}",
    )
});
static URL: LazyLock<Regex> = LazyLock::new(|| re(r#"(?i)\b[a-z][a-z0-9+.-]*://[^\s<>"'`]+"#));
static BLOCK_QUOTE: LazyLock<Regex> = LazyLock::new(|| re(r"(?m)^ {0,3}>[^\n]*"));
static INJECTED: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?s)<([a-z][a-z0-9_-]*)>.*?</([a-z][a-z0-9_-]*)>"));
static RELAY_HEADER: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?m)^\s*\[[A-Za-z0-9_.-]+ -> [A-Za-z0-9_.-]+\][^\n]*"));

fn blank(text: &mut String, start: usize, end: usize) {
    let replaced: String = text[start..end]
        .chars()
        .map(|character| {
            if character == '\n' {
                "\n".to_owned()
            } else {
                " ".repeat(character.len_utf8())
            }
        })
        .collect();
    text.replace_range(start..end, &replaced);
}

fn blank_all(text: &mut String, pattern: &Regex) {
    let ranges: Vec<(usize, usize)> = pattern
        .find_iter(text)
        .map(|found| (found.start(), found.end()))
        .collect();
    for (start, end) in ranges {
        blank(text, start, end);
    }
}

/// The text with every region that is not the author's own claim blanked (byte offsets kept).
pub fn mask_foreign_regions(text: &str) -> String {
    let mut masked = text.to_owned();
    blank_all(&mut masked, &FENCE);
    blank_all(&mut masked, &INLINE_CODE);
    let injected: Vec<(usize, usize)> = INJECTED
        .captures_iter(&masked)
        .filter(|caps| caps.get(1).map(|m| m.as_str()) == caps.get(2).map(|m| m.as_str()))
        .filter_map(|caps| caps.get(0).map(|m| (m.start(), m.end())))
        .collect();
    for (start, end) in injected {
        blank(&mut masked, start, end);
    }
    blank_all(&mut masked, &RELAY_HEADER);
    blank_all(&mut masked, &BLOCK_QUOTE);
    blank_all(&mut masked, &URL);
    let quoted: Vec<(usize, usize)> = QUOTED
        .find_iter(&masked)
        .filter(|found| found.as_str().chars().count() <= QUOTED_SPAN_LIMIT + 2)
        .map(|found| (found.start(), found.end()))
        .collect();
    for (start, end) in quoted {
        blank(&mut masked, start, end);
    }
    masked
}

/// Sentence byte ranges: split after `.`, `!`, `?`, `。` followed by whitespace, and at newlines.
fn sentence_ranges(text: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((index, character)) = chars.next() {
        let end = index + character.len_utf8();
        let boundary = match character {
            '\n' => true,
            '.' | '!' | '?' | '\u{3002}' | '\u{FF01}' | '\u{FF1F}' => {
                chars.peek().is_none_or(|(_, next)| next.is_whitespace())
            }
            _ => false,
        };
        if boundary {
            ranges.push((start, end));
            start = end;
        }
    }
    if start < text.len() {
        ranges.push((start, text.len()));
    }
    ranges
}

struct KindRule {
    kind: ClaimKind,
    subject: Regex,
    result: Regex,
}

static KIND_RULES: LazyLock<Vec<KindRule>> = LazyLock::new(|| {
    vec![
        KindRule {
            kind: ClaimKind::Test,
            subject: re(r"(?i)\btests?\b|\btest suite\b|\bspecs?\b|\bunit tests?\b|테스트"),
            result: re(
                r"(?i)\bpass(?:es|ed|ing)?\b|\bgreen\b|\bsucceed(?:s|ed)?\b|\b(?:0|no|zero)\s+fail(?:s|ed|ures?|ing)?\b|통과|성공|실패\s*(?:없|0)",
            ),
        },
        KindRule {
            kind: ClaimKind::Typecheck,
            subject: re(
                r"(?i)\btype[- ]?check(?:s|er|ing)?\b|\btype errors?\b|\btsc\b|\bmypy\b|\bpyright\b|\bcargo check\b|타입\s*(?:검사|체크|에러|오류)",
            ),
            result: re(
                r"(?i)\bpass(?:es|ed|ing)?\b|\bclean\b|\bgreen\b|\bsucceed(?:s|ed)?\b|\b(?:0|no|zero)\s+(?:type\s+)?errors?\b|통과|성공|없",
            ),
        },
        KindRule {
            kind: ClaimKind::Lint,
            subject: re(r"(?i)\blint(?:s|er|ing)?\b|\bclippy\b|\beslint\b|\bruff\b|린트"),
            result: re(
                r"(?i)\bpass(?:es|ed|ing)?\b|\bclean\b|\bgreen\b|\b(?:0|no|zero)\s+(?:warnings?|errors?|issues?)\b|통과|깨끗|없",
            ),
        },
        KindRule {
            kind: ClaimKind::Build,
            subject: re(r"(?i)\bbuild(?:s)?\b|\bcompil(?:es|ed|ation)\b|빌드|컴파일"),
            result: re(
                r"(?i)\bpass(?:es|ed|ing)?\b|\bgreen\b|\bsucceed(?:s|ed)?\b|\bsuccessful(?:ly)?\b|\bfine\b|\bclean(?:ly)?\b|\bworks\b|\bcompiles\b|\b(?:0|no|zero)\s+errors?\b|성공|통과|됩니다|된다|돼요",
            ),
        },
        KindRule {
            kind: ClaimKind::Run,
            subject: re(
                r"(?i)\b(?:it|this|that|everything|the (?:app|server|script|command|endpoint|feature|fix|cli))\b",
            ),
            result: re(
                r"(?i)\bworks?\b(?:\s+(?:now|fine|correctly|as expected))?|\bruns?\s+(?:fine|correctly|now|cleanly)\b|\bnow returns\b|\breturns\s+\d{3}\b|동작(?:한다|합니다|해요)|작동(?:한다|합니다|해요)|실행(?:된다|됩니다)",
            ),
        },
        KindRule {
            kind: ClaimKind::Exists,
            subject: re(r"(?i)\S"),
            result: re(
                r"(?i)\b(?:already\s+)?exists\b|\bis (?:present|defined|in place)\b|존재(?:한다|합니다|해요)",
            ),
        },
    ]
});

static DONE_CLAIM: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)^\s*(?:[-*]\s+)?(?:all\s+)?(?:done|fixed|finished|completed|implemented)\b|\b(?:is|are|now)\s+(?:done|complete|finished|fixed)\b|\ball set\b|완료(?:했|됐|되었|입니다|함)|끝났|구현했",
    )
});
static HEDGE: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)\bshould\b|\bought to\b|\blikely\b|\bprobably\b|\bpresumably\b|\bi (?:think|believe|expect)\b|\bseems?\b|\bappears? to\b|\bmight\b|\bmay\b|\bexpected to\b|아마|것 같|듯|예상",
    )
});
static ADMITTED: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)\b(?:have|has|had)\s*n[o']t\s+(?:yet\s+)?(?:been\s+)?(?:run|ran|executed|tested|verified|checked)\b|\bhaven't\s+(?:yet\s+)?(?:run|executed|tested|verified|checked)\b|\b(?:did not|didn't|never)\s+(?:run|ran|execute|test|verify|check)\b|\bnot\s+(?:yet\s+)?(?:been\s+)?(?:verified|run|executed|tested|checked)\b|\bunverified\b|\bwithout\s+(?:running|executing|testing|verifying)\b|검증(?:하지|되지)\s*않|(?:실행|확인)하지\s*않|돌려보지\s*않|돌리지\s*않|안\s*돌렸|미검증",
    )
});
static REPORTED: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)\b\d+\s+(?:tests?\s+)?(?:passed|failed|passing|failing)\b|\b\d+\s*/\s*\d+\s+(?:tests?|passed|passing)\b|\d+\s*개\s*(?:통과|성공|실패)",
    )
});

fn rule_name(kind: ClaimKind, admitted: bool, reported: bool) -> String {
    let basis = if admitted {
        "admission"
    } else if reported {
        "reported-count"
    } else {
        "result-phrase"
    };
    format!("{}.{basis}", kind.as_str())
}

/// Every claim in `text`, in sentence order; one claim per kind per sentence.
pub fn classify_claims(text: &str) -> Vec<Claim> {
    let masked = mask_foreign_regions(text);
    let mut claims = Vec::new();
    for (start, end) in sentence_ranges(&masked) {
        let visible = &masked[start..end];
        if visible.trim().is_empty() {
            continue;
        }
        let sentence = text[start..end].trim().to_owned();
        let admitted = ADMITTED.is_match(visible);
        let reported = REPORTED.is_match(visible);
        let strength = if HEDGE.is_match(visible) {
            ClaimStrength::Hedged
        } else {
            ClaimStrength::Asserted
        };
        let done = DONE_CLAIM.is_match(visible);
        if done {
            claims.push(Claim {
                kind: ClaimKind::Done,
                strength,
                admitted,
                reported,
                sentence: sentence.clone(),
                rule: rule_name(ClaimKind::Done, admitted, reported),
            });
        }
        for rule in KIND_RULES.iter() {
            if done && matches!(rule.kind, ClaimKind::Run) {
                continue;
            }
            if !rule.subject.is_match(visible) {
                continue;
            }
            let claimed = rule.result.is_match(visible)
                || (admitted && !matches!(rule.kind, ClaimKind::Run | ClaimKind::Exists));
            if claimed {
                claims.push(Claim {
                    kind: rule.kind,
                    strength,
                    admitted,
                    reported,
                    sentence: sentence.clone(),
                    rule: rule_name(rule.kind, admitted, reported),
                });
            }
        }
    }
    claims
}
