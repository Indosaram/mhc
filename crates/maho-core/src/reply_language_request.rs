//! Port of senpi `packages/coding-agent/src/core/reply-language-request.ts`.
//!
//! An explicit reply-language request (omo#11527). A message has a request only when, after fenced
//! code and tagged blocks are removed, it is ONE non-empty line of at most 120 characters whose
//! sentence is the directive ("영어로 답해줘", "please reply in Korean from now on"), optionally after a
//! few lead words, and the line has no mark of reported speech: no quotation mark, speaker prefix,
//! dash attribution, header or attribution verb. Any message of several lines has no request: four
//! review rounds showed that pasted or reported content across lines cannot be told apart by a list
//! of markers, a wrong request is sticky (it outranks the user's language and survives compaction),
//! and a missed one only costs the note. A directive inside a longer message is ignored by design.

use std::sync::LazyLock;

use regex::Regex;

use crate::user_prose::{QUOTE_MARK, without_tagged_blocks};

/// Languages a user can ask for by name, with their Korean names.
const REQUESTABLE_LANGUAGES: [(&str, &[&str]); 12] = [
    ("English", &["영어"]),
    ("Korean", &["한국어", "한글"]),
    ("Japanese", &["일본어"]),
    ("Chinese", &["중국어"]),
    ("French", &["프랑스어", "불어"]),
    ("German", &["독일어"]),
    ("Spanish", &["스페인어"]),
    ("Russian", &["러시아어"]),
    ("Portuguese", &["포르투갈어"]),
    ("Italian", &["이탈리아어"]),
    ("Vietnamese", &["베트남어"]),
    ("Thai", &["태국어"]),
];

pub fn requestable_language_names() -> impl Iterator<Item = &'static str> {
    REQUESTABLE_LANGUAGES.iter().map(|(language, _)| *language)
}

const LEAD_WORDS: &str = "앞으로|이제|이제부터|지금부터|다음부터|그리고|그럼|그냥|혹시|제발|꼭|아니|아니다|아니요|아뇨|음|자|ok|okay|please|and|also|so|now|no|wait|actually|from now on";
const KOREAN_ENDING: &str = "(?:해|해줘|해 줘|해주세요|해 주세요|해줄래|해요|하세요|해라|하자|해주라|해주시겠어요|부탁해|부탁해요|부탁드려요|부탁합니다)";
const KOREAN_REPLY_NOUN: &str = "(?:답변|대답|응답|답장)";

/// Each pattern spans the whole sentence; group 1 is the language.
static DIRECTIVES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    let lead = format!(r"^(?:(?:{LEAD_WORDS})\s*,?\s*)*");
    let korean_names = REQUESTABLE_LANGUAGES
        .iter()
        .flat_map(|(_, names)| names.iter().copied())
        .collect::<Vec<_>>()
        .join("|");
    let english_names = requestable_language_names().collect::<Vec<_>>().join("|");
    [
        format!(
            r"{lead}{KOREAN_REPLY_NOUN}\s*(?:은|는|도|을)?\s*(?:앞으로|이제|전부|모두|다)?\s*({korean_names})\s*(?:으로|로)\s*(?:만|좀)?\s*{KOREAN_ENDING}$"
        ),
        format!(
            r"{lead}({korean_names})\s*(?:으로|로)\s*(?:만|좀)?\s*(?:답변|대답|응답|답장|답|말|얘기|이야기|소통)\s*(?:을|좀)?\s*{KOREAN_ENDING}$"
        ),
        format!(
            r"(?i){lead}(?:(?:can|could|would|will) you\s+)?(?:please\s+)?(?:reply|respond|answer|talk|speak|communicate|chat)(?:\s+(?:to me|me|back))?\s+(?:only\s+)?in\s+({english_names})(?:\s*,?\s*(?:from now on|please|only|going forward|for now|from here on))*$"
        ),
        format!(
            r"(?i){lead}(?:please\s+)?use\s+({english_names})\s+(?:only\s+)?(?:from now on|for (?:your |all )?(?:replies|responses|answers))(?:\s*,?\s*please)?$"
        ),
    ]
    .iter()
    .map(|pattern| Regex::new(pattern).expect("directive is a valid regex"))
    .collect()
});

/// A message with a request is one line of at most this many characters.
const MAX_REQUEST_CHARS: usize = 120;

/// Anything that marks reported speech; one match means the line is not the user's own directive.
/// senpi's ASCII `\b` is spelled out as a non-word character (or the edge) around each word.
static REPORTED_CONTENT: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"(?m)[:：]\s*$",
        r"(?m)^\s*[^\s:：][^:：\n]{0,30}[:：]\s*\S",
        r"(?m)^\s*>",
        r"(?im)-{2,}\s*(?:forwarded|original)(?:[^0-9A-Za-z_]|$)|(?:^|[^0-9A-Za-z_])(?:forwarded message|original message)(?:[^0-9A-Za-z_]|$)|^\s*(?:from|sent|to|subject|date)\s*[:：]|전달된\s*메시지|원본\s*메시지|원문",
        r"(?i)(?:^|[^0-9A-Za-z_])(?:said|says|wrote|writes|asked|asks|told|tells|replied|commented|quoted|mentioned|mentions|according to)(?:[^0-9A-Za-z_]|$)|라고|이라고|말했|말하길|말씀하셨|말씀하시길|요청하셨|그러시|썼|적었|했대|하래|하랬|달래|하더라|하네|그러더라|그랬|에\s*따르면",
        r"[—–]|(?:^|\s)-{1,2}\s*\p{L}",
    ]
    .iter()
    .map(|pattern| Regex::new(pattern).expect("reported-content marker is a valid regex"))
    .collect()
});

static SENTENCE_END: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[.!?。！？~]+").expect("SENTENCE_END is a valid regex"));

fn without_fenced_code(text: &str) -> String {
    text.split("```").step_by(2).collect::<Vec<_>>().join("\n")
}

fn language_of(name: &str) -> Option<&'static str> {
    REQUESTABLE_LANGUAGES
        .iter()
        .find(|(_, names)| names.contains(&name))
        .map(|(language, _)| *language)
        .or_else(|| {
            requestable_language_names().find(|language| language.eq_ignore_ascii_case(name))
        })
}

/// The language the last whole-sentence directive on a line asks for.
fn line_directive(line: &str) -> Option<&'static str> {
    let mut requested = None;
    for sentence in SENTENCE_END.split(line) {
        let trimmed = sentence.trim();
        for directive in DIRECTIVES.iter() {
            if let Some(name) = directive
                .captures(trimmed)
                .and_then(|captures| captures.get(1))
            {
                requested = language_of(name.as_str()).or(requested);
            }
        }
    }
    requested
}

/// The reply language the user explicitly asks for, if the whole message is a one-line directive.
pub fn read_reply_language_request(text: &str) -> Option<&'static str> {
    let message = without_fenced_code(&without_tagged_blocks(text));
    let mut lines = message
        .trim()
        .split('\n')
        .filter(|line| !line.trim().is_empty());
    let line = lines.next()?;
    if lines.next().is_some() || line.trim().encode_utf16().count() > MAX_REQUEST_CHARS {
        return None;
    }
    if QUOTE_MARK.is_match(line) || REPORTED_CONTENT.iter().any(|marker| marker.is_match(line)) {
        return None;
    }
    line_directive(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_one_line_directive_is_a_request() {
        assert_eq!(
            read_reply_language_request("영어로 답해줘"),
            Some("English")
        );
        assert_eq!(
            read_reply_language_request("앞으로 답변은 한국어로 해주세요"),
            Some("Korean")
        );
        assert_eq!(
            read_reply_language_request("please reply in Korean from now on"),
            Some("Korean")
        );
    }

    #[test]
    fn reported_or_multi_line_text_is_no_request() {
        assert_eq!(
            read_reply_language_request("he said: reply in English"),
            None
        );
        assert_eq!(read_reply_language_request("\"영어로 답해줘\""), None);
        assert_eq!(
            read_reply_language_request("영어로 답해줘\n그리고 이것도 봐줘"),
            None
        );
        assert_eq!(read_reply_language_request("이 버그 고쳐줘"), None);
    }
}
