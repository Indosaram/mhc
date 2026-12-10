//! Arguments of `/reflect` and `/dream`: which conversations a run covers, its focus, and the
//! document a dream writes its findings into.
//!
//! Behaviour spec: `docs/cleanroom/specs/memory-surface.md` §4. Parsing only checks the grammar;
//! whether named conversations and transcripts exist is decided when the run is reserved.
use std::path::PathBuf;

use crate::reflection_lane::RunSelection;

pub const REFLECT_HINT: &str = "[--recent N | --conversation <ids>] [focus]";
pub const DREAM_HINT: &str =
    "[--auto | --recent N | --conversation <ids> | --from transcript:<path>] [--to <doc>] [focus]";

/// The scope words a notice adds after the run id.
pub fn describe(selection: &RunSelection) -> Vec<String> {
    let mut parts = Vec::new();
    if let Some(recent) = selection.recent {
        parts.push(format!("recent {recent}"));
    }
    if let Some(ids) = &selection.conversations {
        parts.push(format!("conversations {}", ids.join(", ")));
    }
    if let Some(path) = &selection.transcript {
        parts.push(format!("transcript {}", path.display()));
    }
    if let Some(doc) = &selection.target_doc {
        parts.push(format!("into {doc}"));
    }
    if let Some(focus) = &selection.focus {
        parts.push(format!("focus \"{focus}\""));
    }
    parts
}

/// Split on whitespace; single or double quotes keep spaces inside one word.
pub fn words(raw: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut started = false;
    for ch in raw.chars() {
        match quote {
            Some(open) if ch == open => quote = None,
            Some(_) => current.push(ch),
            None if ch == '"' || ch == '\'' => {
                quote = Some(ch);
                started = true;
            }
            None if ch.is_whitespace() => {
                if started {
                    out.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            None => {
                current.push(ch);
                started = true;
            }
        }
    }
    if quote.is_some() {
        return Err("an opening quote has no closing quote".to_owned());
    }
    if started {
        out.push(current);
    }
    Ok(out)
}

fn usage(dream: bool, problem: &str) -> String {
    let (name, hint) = if dream {
        ("dream", DREAM_HINT)
    } else {
        ("reflect", REFLECT_HINT)
    };
    format!("{problem}. Usage: /{name} {hint}")
}

fn is_absolute_like(path: &str) -> bool {
    let bytes = path.as_bytes();
    path.starts_with('/')
        || path.starts_with('\\')
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
}

/// The grammar check of a `--to` document: repo-relative, no `..`, a Markdown file.
pub fn check_target_doc(doc: &str) -> Result<(), String> {
    if doc.is_empty() || is_absolute_like(doc) {
        return Err(format!(
            "--to {doc}: use a path relative to the memory repository"
        ));
    }
    if doc.split(['/', '\\']).any(|part| part == "..") {
        return Err(format!("--to {doc}: the path may not contain .."));
    }
    if !doc.ends_with(".md") {
        return Err(format!("--to {doc}: the document must be a .md file"));
    }
    Ok(())
}

/// Parse the argument string of `/reflect` (`dream = false`) or `/dream`.
pub fn parse(raw: &str, dream: bool) -> Result<RunSelection, String> {
    let words = words(raw).map_err(|error| usage(dream, &error))?;
    let mut iter = words.into_iter();
    let mut positionals = Vec::new();
    let mut selection = RunSelection::default();
    let mut chosen = 0usize;
    while let Some(word) = iter.next() {
        if word == "--" {
            positionals.extend(iter.by_ref());
            break;
        }
        let Some(flag) = word.strip_prefix("--") else {
            positionals.push(word);
            continue;
        };
        let (name, inline) = match flag.split_once('=') {
            Some((name, value)) => (name.to_owned(), Some(value.to_owned())),
            None => (flag.to_owned(), None),
        };
        let mut value = |what: &str| -> Result<String, String> {
            inline
                .clone()
                .or_else(|| iter.next())
                .filter(|value| !value.is_empty())
                .ok_or_else(|| usage(dream, &format!("--{name} needs {what}")))
        };
        match name.as_str() {
            "recent" => {
                let text = value("a number")?;
                let n = text
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| {
                        usage(
                            dream,
                            &format!("--recent needs a positive whole number, not {text}"),
                        )
                    })?;
                selection.recent = Some(n);
                chosen += 1;
            }
            "conversation" => {
                let text = value("conversation ids")?;
                let mut ids: Vec<String> = Vec::new();
                for id in text.split(',').map(str::trim).filter(|id| !id.is_empty()) {
                    if !ids.iter().any(|known| known == id) {
                        ids.push(id.to_owned());
                    }
                }
                if ids.is_empty() {
                    return Err(usage(dream, "--conversation needs at least one id"));
                }
                selection.conversations = Some(ids);
                chosen += 1;
            }
            "auto" if dream => {
                if inline.is_some() {
                    return Err(usage(dream, "--auto takes no value"));
                }
                chosen += 1;
            }
            "from" if dream => {
                let text = value("transcript:<path>")?;
                let path = text
                    .strip_prefix("transcript:")
                    .filter(|path| !path.is_empty())
                    .ok_or_else(|| {
                        usage(
                            dream,
                            &format!("--from must look like transcript:<path>, not {text}"),
                        )
                    })?;
                selection.transcript = Some(PathBuf::from(path));
                chosen += 1;
            }
            "to" if dream => {
                let doc = value("a document path")?;
                check_target_doc(&doc).map_err(|error| usage(dream, &error))?;
                selection.target_doc = Some(doc);
            }
            other => return Err(usage(dream, &format!("unknown flag --{other}"))),
        }
    }
    if chosen > 1 {
        let problem = if dream {
            "use only one of --auto, --recent, --conversation and --from"
        } else {
            "use only one of --recent and --conversation"
        };
        return Err(usage(dream, problem));
    }
    let focus = positionals.join(" ");
    selection.focus = (!focus.trim().is_empty()).then(|| focus.trim().to_owned());
    Ok(selection)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dream_over_the_three_newest_conversations_has_no_focus() {
        let selection = parse("--recent 3", true).expect("selection");
        assert_eq!(selection.recent, Some(3));
        assert_eq!(selection.focus, None);
    }

    #[test]
    fn recent_must_be_positive() {
        assert!(parse("--recent 0", true).is_err());
        assert!(parse("--recent many", false).is_err());
    }

    #[test]
    fn a_dream_takes_one_selection_only() {
        let error = parse("--auto --recent 2", true).expect_err("two selections");
        assert!(error.contains("only one"), "{error}");
        assert!(parse("--recent 2 --conversation a", false).is_err());
    }

    #[test]
    fn conversation_ids_are_trimmed_and_deduplicated_and_the_rest_is_focus() {
        let selection = parse("--conversation a,b,a hello", false).expect("selection");
        assert_eq!(
            selection.conversations,
            Some(vec!["a".to_owned(), "b".to_owned()])
        );
        assert_eq!(selection.focus.as_deref(), Some("hello"));
        assert!(parse("--conversation ,", false).is_err());
    }

    #[test]
    fn the_target_document_must_be_a_relative_markdown_path() {
        assert!(parse("--to ../x.md", true).is_err());
        assert!(parse("--to notes/x.txt", true).is_err());
        assert!(parse("--to /etc/x.md", true).is_err());
        assert!(parse("--to C:\\notes\\x.md", true).is_err());
        let selection = parse("--to notes/x.md", true).expect("selection");
        assert_eq!(selection.target_doc.as_deref(), Some("notes/x.md"));
    }

    #[test]
    fn from_needs_the_transcript_prefix() {
        assert!(parse("--from missing.jsonl", true).is_err());
        let selection = parse("--from transcript:missing.jsonl", true).expect("selection");
        assert_eq!(selection.transcript, Some(PathBuf::from("missing.jsonl")));
    }

    #[test]
    fn dream_only_flags_are_unknown_to_reflect() {
        assert!(parse("--auto", false).is_err());
        assert!(parse("--to notes/x.md", false).is_err());
        assert!(parse("--bogus", true).is_err());
    }

    #[test]
    fn quoted_focus_and_inline_values_parse() {
        let selection = parse("--recent=2 \"release tooling\" now", true).expect("selection");
        assert_eq!(selection.recent, Some(2));
        assert_eq!(selection.focus.as_deref(), Some("release tooling now"));
        assert_eq!(
            describe(&selection),
            ["recent 2", "focus \"release tooling now\""]
        );
        assert!(parse("\"unterminated", true).is_err());
    }

    #[test]
    fn auto_is_the_explicit_form_of_the_default() {
        assert_eq!(
            parse("--auto", true).expect("selection"),
            RunSelection::default()
        );
    }

    #[test]
    fn a_bare_focus_is_the_whole_argument_when_no_flag_is_given() {
        let selection = parse("tooling and releases", false).expect("selection");
        assert_eq!(selection.focus.as_deref(), Some("tooling and releases"));
        assert_eq!(selection.recent, None);
        assert_eq!(selection.conversations, None);
    }
}
