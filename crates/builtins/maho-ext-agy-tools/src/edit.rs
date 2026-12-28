//! `edit_file`: exact-text replacement with agy's rules and messages.

use serde::Deserialize;

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
pub struct Edit {
    pub target: String,
    pub replacement: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Edited {
    pub content: String,
    pub replacements: usize,
    pub first_line: usize,
}

const NOT_FOUND: &str = "target content not found in the file; the Target must exactly match existing file text, including whitespace";

fn line_at(content: &str, offset: usize) -> usize {
    content[..offset].matches('\n').count() + 1
}

/// Replaces every occurrence of one Target.
pub fn apply_single(content: &str, edit: &Edit) -> Result<Edited, String> {
    let first = (!edit.target.is_empty())
        .then(|| content.find(&edit.target))
        .flatten()
        .ok_or(NOT_FOUND)?;
    Ok(Edited {
        content: content.replace(&edit.target, &edit.replacement),
        replacements: content.matches(&edit.target).count(),
        first_line: line_at(content, first),
    })
}

/// Locates every Target in the content as it was before the call; one failure applies nothing and
/// every failing edit is reported.
pub fn apply_all(content: &str, edits: &[Edit]) -> Result<Edited, String> {
    if let Some(empty) = edits.iter().position(|edit| edit.target.is_empty()) {
        return Err(format!("Edits[{empty}].Target must not be empty"));
    }
    let mut problems = Vec::new();
    let mut spans: Vec<(usize, usize, usize)> = Vec::new();
    for (index, edit) in edits.iter().enumerate() {
        if let Some(earlier) = edits[..index].iter().position(|e| e.target == edit.target) {
            if edits[earlier].replacement != edit.replacement {
                problems.push(format!(
                    "edits {} and {} have the same Target but different Replacements; keep one",
                    earlier + 1,
                    index + 1
                ));
            }
            continue;
        }
        let before = spans.len();
        spans.extend(
            content
                .match_indices(&edit.target)
                .map(|(start, text)| (start, start + text.len(), index)),
        );
        if spans.len() == before {
            problems.push(format!("edit {}: {NOT_FOUND}", index + 1));
        }
    }
    spans.sort_by_key(|&(start, end, _)| (start, std::cmp::Reverse(end)));
    let mut reported = Vec::new();
    let mut outer: Option<(usize, usize, usize)> = None;
    for &span in &spans {
        if let Some((_, end, holder)) = outer
            && span.0 < end
        {
            let pair = (span.2, holder);
            if !reported.contains(&pair) {
                reported.push(pair);
                let (inner, holder, line) = (span.2 + 1, holder + 1, line_at(content, span.0));
                problems.push(if span.1 <= end {
                    format!("edit {inner}'s Target is inside edit {holder}'s Target (line {line}); make edit {inner}'s change in edit {holder}'s Replacement and remove edit {inner}")
                } else {
                    format!("edits {holder} and {inner} overlap at line {line}; combine them into one edit")
                });
            }
            continue;
        }
        outer = Some(span);
    }
    if !problems.is_empty() {
        return Err(format!(
            "no edits were applied; fix these and send all the edits again:\n- {}",
            problems.join("\n- ")
        ));
    }
    let mut result = String::with_capacity(content.len());
    let mut cursor = 0;
    for &(start, end, index) in &spans {
        result.push_str(&content[cursor..start]);
        result.push_str(&edits[index].replacement);
        cursor = end;
    }
    result.push_str(&content[cursor..]);
    Ok(Edited {
        content: result,
        replacements: spans.len(),
        first_line: spans.first().map_or(1, |span| line_at(content, span.0)),
    })
}

fn counted(count: usize, noun: &str) -> String {
    format!("{count} {noun}{}", if count == 1 { "" } else { "s" })
}

pub fn single_summary(path: &str, edited: &Edited, added: usize, removed: usize) -> String {
    format!(
        "Made {} in {path} starting at line {} (+{added}/-{removed} lines).",
        counted(edited.replacements, "replacement"),
        edited.first_line
    )
}

pub fn batch_summary(
    path: &str,
    edits: usize,
    edited: &Edited,
    added: usize,
    removed: usize,
) -> String {
    format!(
        "Applied {} ({}) in {path} (+{added}/-{removed} lines).",
        counted(edits, "edit"),
        counted(edited.replacements, "replacement")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(target: &str, replacement: &str) -> Edit {
        Edit {
            target: target.into(),
            replacement: replacement.into(),
        }
    }

    #[test]
    fn a_single_target_replaces_every_occurrence() {
        let edited = apply_single("a\nx\nx\n", &edit("x", "y")).expect("applied");
        assert_eq!(edited.content, "a\ny\ny\n");
        assert_eq!(
            single_summary("/f", &edited, 2, 2),
            "Made 2 replacements in /f starting at line 2 (+2/-2 lines)."
        );
    }

    #[test]
    fn a_batch_reads_targets_from_the_original_text() {
        let edited =
            apply_all("one two", &[edit("one", "two"), edit("two", "three")]).expect("applied");
        assert_eq!(edited.content, "two three");
        assert_eq!(
            batch_summary("/f", 2, &edited, 1, 1),
            "Applied 2 edits (2 replacements) in /f (+1/-1 lines)."
        );
    }

    #[test]
    fn a_failed_batch_reports_every_failing_edit() {
        let error = apply_all(
            "alpha beta",
            &[
                edit("alpha beta", "x"),
                edit("beta", "y"),
                edit("gone", "z"),
                edit("gone", "w"),
            ],
        )
        .expect_err("refused");
        assert_eq!(
            error,
            format!(
                "no edits were applied; fix these and send all the edits again:\n- edit 3: {NOT_FOUND}\n- edits 3 and 4 have the same Target but different Replacements; keep one\n- edit 2's Target is inside edit 1's Target (line 1); make edit 2's change in edit 1's Replacement and remove edit 2"
            )
        );
    }
}
