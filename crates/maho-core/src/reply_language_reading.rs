//! Port of senpi `packages/coding-agent/src/core/reply-language-reading.ts`.
//!
//! The language a user message is written in (omo#11527), read from the user's own lines only
//! (`own_lines`): code, tagged blocks, links, quoted spans and lines, and pasted log or error lines
//! do not count.

use std::sync::LazyLock;

use regex::Regex;

use crate::user_prose::own_lines;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplyLanguageReading {
    None,
    Latin,
    Language(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScriptName {
    Hangul,
    Kana,
    Han,
    Thai,
    Greek,
    Hebrew,
    Cyrillic,
    Arabic,
    Devanagari,
}

struct Script {
    name: ScriptName,
    pattern: Regex,
    spaced: bool,
}

static SCRIPTS: LazyLock<Vec<Script>> = LazyLock::new(|| {
    [
        (ScriptName::Hangul, r"\p{Script=Hangul}", true),
        (
            ScriptName::Kana,
            r"[\p{Script=Hiragana}\p{Script=Katakana}]",
            false,
        ),
        (ScriptName::Han, r"\p{Script=Han}", false),
        (ScriptName::Thai, r"\p{Script=Thai}", false),
        (ScriptName::Greek, r"\p{Script=Greek}", true),
        (ScriptName::Hebrew, r"\p{Script=Hebrew}", true),
        (ScriptName::Cyrillic, r"\p{Script=Cyrillic}", true),
        (ScriptName::Arabic, r"\p{Script=Arabic}", true),
        (ScriptName::Devanagari, r"\p{Script=Devanagari}", true),
    ]
    .into_iter()
    .map(|(name, pattern, spaced)| Script {
        name,
        pattern: Regex::new(pattern).expect("script pattern is a valid regex"),
        spaced,
    })
    .collect()
});

static LATIN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\p{Script=Latin}").expect("LATIN is a valid regex"));
static LETTER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\p{L}").expect("LETTER is a valid regex"));

/// A script shared by several languages is named by its script, never by a guessed language.
fn language_of_script(name: ScriptName) -> &'static str {
    match name {
        ScriptName::Hangul => "Korean",
        ScriptName::Kana => "Japanese",
        ScriptName::Han => "Chinese",
        ScriptName::Thai => "Thai",
        ScriptName::Greek => "Greek",
        ScriptName::Hebrew => "Hebrew",
        ScriptName::Cyrillic => "Cyrillic script",
        ScriptName::Arabic => "Arabic script",
        ScriptName::Devanagari => "Devanagari script",
    }
}

pub const SCRIPT_LANGUAGE_NAMES: [&str; 9] = [
    "Korean",
    "Japanese",
    "Thai",
    "Greek",
    "Hebrew",
    "Cyrillic script",
    "Arabic script",
    "Devanagari script",
    "Chinese",
];

/// A script that is at least this share of the words decides the language.
const SCRIPT_SHARE: f64 = 0.3;

/// Characters per word for scripts written without spaces (Chinese, Japanese, Thai).
const UNSPACED_CHARS_PER_WORD: f64 = 2.0;

fn lettered<'a>(words: impl IntoIterator<Item = &'a str>) -> usize {
    words
        .into_iter()
        .filter(|word| LETTER.is_match(word))
        .count()
}

fn read_words(text: &str) -> ReplyLanguageReading {
    // Insertion order matters: the first script to reach the top weight wins a tie, as in senpi's Map.
    let mut weights: Vec<(ScriptName, f64)> = Vec::new();
    let mut latin_words = 0.0;
    for word in text.split_whitespace() {
        if let Some(script) = SCRIPTS.iter().find(|script| script.pattern.is_match(word)) {
            let weight = if script.spaced {
                1.0
            } else {
                script.pattern.find_iter(word).count() as f64 / UNSPACED_CHARS_PER_WORD
            };
            match weights.iter_mut().find(|(name, _)| *name == script.name) {
                Some((_, total)) => *total += weight,
                None => weights.push((script.name, weight)),
            }
        } else if LATIN.is_match(word) {
            latin_words += 1.0;
        }
    }
    // Japanese mixes kana with Han characters; Han without kana is Chinese.
    let weight_of = |weights: &[(ScriptName, f64)], name: ScriptName| {
        weights
            .iter()
            .find(|(candidate, _)| *candidate == name)
            .map_or(0.0, |(_, weight)| *weight)
    };
    let kana = weight_of(&weights, ScriptName::Kana);
    if kana > 0.0 {
        let han = weight_of(&weights, ScriptName::Han);
        for (name, weight) in &mut weights {
            if *name == ScriptName::Kana {
                *weight = kana + han;
            }
        }
        weights.retain(|(name, _)| *name != ScriptName::Han);
    }
    let mut best: Option<(ScriptName, f64)> = None;
    let mut total = latin_words;
    for (name, weight) in weights {
        total += weight;
        if best.is_none_or(|(_, best_weight)| weight > best_weight) {
            best = Some((name, weight));
        }
    }
    if total == 0.0 {
        return ReplyLanguageReading::None;
    }
    match best {
        Some((name, weight)) if weight >= total * SCRIPT_SHARE => {
            ReplyLanguageReading::Language(language_of_script(name))
        }
        _ => ReplyLanguageReading::Latin,
    }
}

/// The language of the user's own words. The first line with at least two words decides, since a
/// pasted block usually follows the user's request; without such a line, all of the prose decides.
pub fn read_reply_language(text: &str) -> ReplyLanguageReading {
    let lines = own_lines(text);
    match lines
        .iter()
        .find(|line| lettered(line.split_whitespace()) >= 2)
    {
        Some(first) => read_words(first),
        None => read_words(&lines.join(" ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_script_of_the_first_prose_line() {
        assert_eq!(
            read_reply_language("이 함수 고쳐줘\nError: something failed in the parser"),
            ReplyLanguageReading::Language("Korean")
        );
        assert_eq!(
            read_reply_language("fix this function please"),
            ReplyLanguageReading::Latin
        );
        assert_eq!(
            read_reply_language("```\n코드\n```"),
            ReplyLanguageReading::None
        );
        assert_eq!(
            read_reply_language("この関数を直してください"),
            ReplyLanguageReading::Language("Japanese")
        );
        assert_eq!(
            read_reply_language("修复这个函数"),
            ReplyLanguageReading::Language("Chinese")
        );
    }
}
