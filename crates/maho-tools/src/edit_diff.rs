//! Exact and fuzzy disjoint replacements, and theme-free diff computation.
use crate::definition::ToolError;
use crate::line_endings::{ReplacedLines, SourceText};
use crate::text_encoding::decode_text;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::HashSet;
use unicode_normalization::UnicodeNormalization;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Edit {
    pub old_text: String,
    pub new_text: String,
}
#[derive(Debug, PartialEq, Eq)]
pub struct AppliedEditsResult {
    pub base_content: String,
    pub new_content: String,
    /// The lines of `base_content` the edits touch, in file order.
    pub replaced: Vec<ReplacedLines>,
}
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EditDiffResult {
    pub diff: String,
    pub first_changed_line: Option<usize>,
}
pub fn normalize_to_lf(content: &str) -> String {
    content.replace("\r\n", "\n").replace('\r', "\n")
}
pub fn normalize_for_fuzzy_match(content: &str) -> String {
    content
        .nfkc()
        .collect::<String>()
        .split('\n')
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
        .chars()
        .map(|c| match c {
            '\u{2018}'..='\u{201b}' => '\'',
            '\u{201c}'..='\u{201f}' => '"',
            '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
            '\u{a0}' | '\u{2002}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' => ' ',
            _ => c,
        })
        .collect()
}
#[derive(Debug)]
pub struct FuzzyMatchResult {
    pub found: bool,
    pub index: Option<usize>,
    pub match_length: usize,
    pub used_fuzzy_match: bool,
    pub content_for_replacement: String,
}
pub fn fuzzy_find_text(content: &str, old_text: &str) -> FuzzyMatchResult {
    if let Some(index) = content.find(old_text) {
        return FuzzyMatchResult {
            found: true,
            index: Some(index),
            match_length: old_text.len(),
            used_fuzzy_match: false,
            content_for_replacement: content.into(),
        };
    }
    let normalized = normalize_for_fuzzy_match(content);
    let old = normalize_for_fuzzy_match(old_text);
    match normalized.find(&old) {
        Some(index) => FuzzyMatchResult {
            found: true,
            index: Some(index),
            match_length: old.len(),
            used_fuzzy_match: true,
            content_for_replacement: normalized,
        },
        None => FuzzyMatchResult {
            found: false,
            index: None,
            match_length: 0,
            used_fuzzy_match: false,
            content_for_replacement: content.into(),
        },
    }
}
#[derive(Clone, Debug)]
pub struct TextReplacement {
    pub edit_index: usize,
    pub match_index: usize,
    pub match_length: usize,
    pub new_text: String,
}
fn apply_replacements(content: &str, replacements: &[TextReplacement], offset: usize) -> String {
    let mut result = content.to_owned();
    for replacement in replacements.iter().rev() {
        let start = replacement.match_index - offset;
        result.replace_range(
            start..start + replacement.match_length,
            &replacement.new_text,
        );
    }
    result
}
pub fn apply_replacements_preserving_unchanged_lines(
    original: &str,
    base: &str,
    replacements: &[TextReplacement],
) -> Result<(String, Vec<ReplacedLines>), ToolError> {
    // PERF-DIVERGENCE(senpi tools/edit-core.ts): when exact matching was used (`original` and
    // `base` are the same slice), avoid splitting the whole file into two `Vec<&str>` line tables
    // and a `spans` table; locate only the touched line byte ranges and splice directly into a
    // pre-sized `String`. Output and `ReplacedLines` ranges are identical.
    if std::ptr::eq(original, base) {
        let mut sorted = replacements.to_vec();
        sorted.sort_by_key(|r| r.match_index);
        let mut groups: Vec<(usize, usize, Vec<TextReplacement>)> = Vec::new();
        for replacement in sorted {
            let match_end = replacement
                .match_index
                .saturating_add(replacement.match_length);
            if replacement.match_index >= original.len() || match_end > original.len() {
                return Err(ToolError::Message(
                    "Replacement range is outside the base content.".into(),
                ));
            }
            let line_start = original[..replacement.match_index]
                .rfind('\n')
                .map_or(0, |i| i + 1);
            let line_end =
                if replacement.match_length > 0 && original.as_bytes()[match_end - 1] == b'\n' {
                    match_end
                } else {
                    original[match_end..]
                        .find('\n')
                        .map_or(original.len(), |i| match_end + i + 1)
                };
            if let Some(group) = groups.last_mut().filter(|g| line_start < g.1) {
                group.1 = group.1.max(line_end);
                group.2.push(replacement);
            } else {
                groups.push((line_start, line_end, vec![replacement]));
            }
        }
        let mut result = String::with_capacity(original.len());
        let mut replaced = Vec::with_capacity(groups.len());
        let mut byte_cursor = 0;
        let mut line_cursor = 0;
        for (line_start, line_end, replacements) in groups {
            let untouched = &original[byte_cursor..line_start];
            result.push_str(untouched);
            line_cursor += untouched.as_bytes().iter().filter(|&&b| b == b'\n').count();
            let touched = &original[line_start..line_end];
            let touched_lines = touched.split_inclusive('\n').count();
            let text = apply_replacements(touched, &replacements, line_start);
            result.push_str(&text);
            replaced.push(ReplacedLines {
                lines: line_cursor..line_cursor + touched_lines,
                text,
            });
            byte_cursor = line_end;
            line_cursor += touched_lines;
        }
        result.push_str(&original[byte_cursor..]);
        return Ok((result, replaced));
    }
    let original_lines: Vec<_> = original.split_inclusive('\n').collect();
    let base_lines: Vec<_> = base.split_inclusive('\n').collect();
    if original_lines.len() != base_lines.len() {
        return Err(ToolError::Message(
            "Cannot preserve unchanged lines because the base content has a different line count."
                .into(),
        ));
    }
    let mut spans = Vec::with_capacity(base_lines.len());
    let mut offset = 0;
    for line in &base_lines {
        spans.push((offset, offset + line.len()));
        offset += line.len();
    }
    let mut sorted = replacements.to_vec();
    sorted.sort_by_key(|r| r.match_index);
    let mut groups: Vec<(usize, usize, Vec<TextReplacement>)> = Vec::new();
    for replacement in sorted {
        let start = spans
            .iter()
            .position(|(start, end)| {
                replacement.match_index >= *start && replacement.match_index < *end
            })
            .ok_or_else(|| {
                ToolError::Message("Replacement range is outside the base content.".into())
            })?;
        let end = spans
            .iter()
            .enumerate()
            .skip(start)
            .find(|(_, (_, end))| *end >= replacement.match_index + replacement.match_length)
            .map(|(index, _)| index + 1)
            .ok_or_else(|| {
                ToolError::Message("Replacement range is outside the base content.".into())
            })?;
        if let Some(group) = groups.last_mut().filter(|g| start < g.1) {
            group.1 = group.1.max(end);
            group.2.push(replacement);
        } else {
            groups.push((start, end, vec![replacement]));
        }
    }
    let mut result = String::with_capacity(original.len());
    let mut replaced = Vec::with_capacity(groups.len());
    let mut cursor = 0;
    for (start, end, replacements) in groups {
        for line in &original_lines[cursor..start] {
            result.push_str(line);
        }
        let offset = spans[start].0;
        let text = apply_replacements(&base[offset..spans[end - 1].1], &replacements, offset);
        result.push_str(&text);
        replaced.push(ReplacedLines {
            lines: start..end,
            text,
        });
        cursor = end;
    }
    for line in &original_lines[cursor..] {
        result.push_str(line);
    }
    Ok((result, replaced))
}
/// Returns `true` when `s` is pure ASCII and no line ends with ASCII whitespace, in which case
/// [`normalize_for_fuzzy_match`] is guaranteed to return `s` unchanged.
fn is_fuzzy_normalized(s: &str) -> bool {
    let bytes = s.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b >= 0x80 {
            return false;
        }
        if matches!(b, b' ' | b'\t' | b'\x0b' | b'\x0c' | b'\r')
            && (i + 1 == bytes.len() || bytes[i + 1] == b'\n')
        {
            return false;
        }
    }
    true
}

pub fn apply_edits_to_normalized_content(
    content: &str,
    edits: &[Edit],
    path: &str,
) -> Result<AppliedEditsResult, ToolError> {
    let edits: Vec<_> = edits
        .iter()
        .map(|e| Edit {
            old_text: normalize_to_lf(&e.old_text),
            new_text: normalize_to_lf(&e.new_text),
        })
        .collect();
    let count = edits.len();
    for (index, edit) in edits.iter().enumerate() {
        if edit.old_text.is_empty() {
            return Err(ToolError::Message(if count == 1 {
                format!("oldText must not be empty in {path}.")
            } else {
                format!("edits[{index}].oldText must not be empty in {path}.")
            }));
        }
    }
    // PERF-DIVERGENCE(senpi tools/edit-core.ts): upstream calls fuzzyFindText per edit and
    // unconditionally runs NFKC normalizeForFuzzyMatch on the full file even when every edit
    // matches verbatim; this port checks exact matches directly on `&str` with zero full-file
    // clone and computes NFKC normalization lazily only on a fuzzy miss or when the text
    // contains non-ASCII or trailing line whitespace. Match results and errors are identical.
    let exact_matches: Vec<Option<usize>> =
        edits.iter().map(|e| content.find(&e.old_text)).collect();
    let mut normalized_content: Option<String> = None;
    let fuzzy = if exact_matches.iter().all(Option::is_some) {
        false
    } else {
        let normalized =
            normalized_content.get_or_insert_with(|| normalize_for_fuzzy_match(content));
        edits.iter().zip(&exact_matches).any(|(edit, exact)| {
            exact.is_none() && normalized.contains(&normalize_for_fuzzy_match(&edit.old_text))
        })
    };
    let base: Cow<'_, str> = if fuzzy {
        Cow::Owned(
            normalized_content
                .take()
                .unwrap_or_else(|| normalize_for_fuzzy_match(content)),
        )
    } else {
        Cow::Borrowed(content)
    };
    let content_is_fuzzy_normalized =
        !fuzzy && normalized_content.is_none() && is_fuzzy_normalized(content);
    let normalized_base: Cow<'_, str> = if fuzzy {
        Cow::Borrowed(&base)
    } else if let Some(normalized) = normalized_content {
        Cow::Owned(normalized)
    } else if content_is_fuzzy_normalized {
        Cow::Borrowed(content)
    } else {
        Cow::Owned(normalize_for_fuzzy_match(content))
    };
    let mut matched = Vec::with_capacity(count);
    for (index, edit) in edits.iter().enumerate() {
        let (at, match_length) = if !fuzzy {
            match exact_matches[index] {
                Some(at) => (at, edit.old_text.len()),
                None => {
                    return Err(ToolError::Message(if count == 1 {
                        format!(
                            "Could not find the exact text in {path}. The old text must match exactly including all whitespace and newlines."
                        )
                    } else {
                        format!(
                            "Could not find edits[{index}] in {path}. The oldText must match exactly including all whitespace and newlines."
                        )
                    }));
                }
            }
        } else if let Some(at) = base.find(&edit.old_text) {
            (at, edit.old_text.len())
        } else {
            let normalized_old = normalize_for_fuzzy_match(&edit.old_text);
            match normalized_base.find(&normalized_old) {
                Some(at) => (at, normalized_old.len()),
                None => {
                    return Err(ToolError::Message(if count == 1 {
                        format!(
                            "Could not find the exact text in {path}. The old text must match exactly including all whitespace and newlines."
                        )
                    } else {
                        format!(
                            "Could not find edits[{index}] in {path}. The oldText must match exactly including all whitespace and newlines."
                        )
                    }));
                }
            }
        };
        let normalized_old: Cow<'_, str> = if is_fuzzy_normalized(&edit.old_text) {
            Cow::Borrowed(&edit.old_text)
        } else {
            Cow::Owned(normalize_for_fuzzy_match(&edit.old_text))
        };
        let occurrences =
            if content_is_fuzzy_normalized && normalized_old.as_ref() == edit.old_text.as_str() {
                if normalized_base[at + match_length..].contains(normalized_old.as_ref()) {
                    normalized_base.matches(normalized_old.as_ref()).count()
                } else {
                    1
                }
            } else {
                normalized_base.matches(normalized_old.as_ref()).count()
            };
        if occurrences > 1 {
            return Err(ToolError::Message(if count == 1 {
                format!(
                    "Found {occurrences} occurrences of the text in {path}. The text must be unique. Please provide more context to make it unique."
                )
            } else {
                format!(
                    "Found {occurrences} occurrences of edits[{index}] in {path}. Each oldText must be unique. Please provide more context to make it unique."
                )
            }));
        }
        matched.push(TextReplacement {
            edit_index: index,
            match_index: at,
            match_length,
            new_text: edit.new_text.clone(),
        });
    }
    matched.sort_by_key(|r| r.match_index);
    for pair in matched.windows(2) {
        if pair[0].match_index + pair[0].match_length > pair[1].match_index {
            return Err(ToolError::Message(format!(
                "edits[{}] and edits[{}] overlap in {path}. Merge them into one edit or target disjoint regions.",
                pair[0].edit_index, pair[1].edit_index
            )));
        }
    }
    let (new_content, replaced) =
        apply_replacements_preserving_unchanged_lines(content, &base, &matched)?;
    if content == new_content {
        return Err(ToolError::Message(if count == 1 {
            format!(
                "No changes made to {path}. The replacement produced identical content. This might indicate an issue with special characters or the text not existing as expected."
            )
        } else {
            format!("No changes made to {path}. The replacements produced identical content.")
        }));
    }
    Ok(AppliedEditsResult {
        base_content: content.into(),
        new_content,
        replaced,
    })
}

/// Edits a file's bytes: matches on the decoded text and returns the LF texts for the diff with the new file bytes,
/// which keep the file's encoding, byte order mark and the ending of every line the edits do not touch.
///
/// SAFETY-DIVERGENCE(senpi tools/edit-core.ts): upstream rewrites every line with the file's first ending; mhc keeps
/// each untouched line's own ending.
pub(crate) fn edit_file_bytes(
    path: &str,
    bytes: &[u8],
    edits: &[Edit],
) -> Result<(AppliedEditsResult, Vec<u8>), ToolError> {
    let decoded = decode_text(bytes).map_err(|error| {
        ToolError::Message(format!(
            "Could not edit file: {path}. It is not valid UTF-8 (first invalid byte at offset {}), so editing it would corrupt the text. Convert it to UTF-8 or change it with a script.",
            error.valid_up_to()
        ))
    })?;
    let (bom, content) = match decoded.text.strip_prefix('\u{feff}') {
        Some(text) => ("\u{feff}", text),
        None => ("", decoded.text.as_ref()),
    };
    let applied = apply_edits_to_normalized_content(&normalize_to_lf(content), edits, path)?;
    let text = format!(
        "{bom}{}",
        SourceText::parse(content).replace_ranges(&applied.replaced)
    );
    let bytes = decoded.encoding.encode(&text).map_err(|character| {
        ToolError::Message(format!(
            "Could not edit file: {path}. It is stored as {}, which has no code for '{character}' (U+{:04X}), so nothing was written. Leave that character out or convert the file to UTF-8 first.",
            decoded.encoding.detected_name(),
            u32::from(character)
        ))
    })?;
    Ok((applied, bytes))
}

/// One forward Myers step `d` over `v`; returns true when the end point is reached.
fn myers_step(v: &mut [usize], d: usize, offset: usize, a: &[&str], b: &[&str]) -> bool {
    for step in (0..=2 * d).step_by(2) {
        let k = offset + step - d;
        let mut x = if step == 0 || (step != 2 * d && v[k - 1] < v[k + 1]) {
            v[k + 1]
        } else {
            v[k - 1] + 1
        };
        let mut y = x + d - step;
        while x < a.len() && y < b.len() && a[x] == b[y] {
            x += 1;
            y += 1;
        }
        v[k] = x;
        if x == a.len() && y == b.len() {
            return true;
        }
    }
    false
}
/// Myers shortest edit script over newline-preserving tokens. Deletions precede additions.
///
/// The backtrack needs the `v` state before every step. Instead of keeping all D snapshots
/// (O(D*(N+M)) memory), only every `interval`-th snapshot band is kept and each block is
/// replayed during the backtrack; the replay is deterministic, so the script is unchanged.
pub fn diff_lines<'a>(old: &'a str, new: &'a str) -> Vec<(char, &'a str)> {
    // PERF-DIVERGENCE(senpi jsdiff diffLines): upstream runs full Myers over all lines on every
    // input; this port short-circuits empty sides, strips common prefixes, handles pure
    // insertions/deletions with a common suffix in O(N+M) via the exact Myers boundary diagonal,
    // and short-circuits disjoint large remainders (>= 256 lines) via a HashSet. Output matches
    // full-trace Myers identically for all inputs.
    if old.is_empty() {
        return new.split_inclusive('\n').map(|line| ('+', line)).collect();
    }
    if new.is_empty() {
        return old.split_inclusive('\n').map(|line| ('-', line)).collect();
    }
    let a_all: Vec<_> = old.split_inclusive('\n').collect();
    let b_all: Vec<_> = new.split_inclusive('\n').collect();
    let prefix = a_all.iter().zip(&b_all).take_while(|(x, y)| x == y).count();
    let a = &a_all[prefix..];
    let b = &b_all[prefix..];
    if a.is_empty() && b.is_empty() {
        return a_all.into_iter().map(|line| (' ', line)).collect();
    }
    if a.is_empty() {
        let mut edits = Vec::with_capacity(b_all.len());
        edits.extend(a_all[..prefix].iter().map(|&line| (' ', line)));
        edits.extend(b.iter().map(|&line| ('+', line)));
        return edits;
    }
    if b.is_empty() {
        let mut edits = Vec::with_capacity(a_all.len());
        edits.extend(a_all[..prefix].iter().map(|&line| (' ', line)));
        edits.extend(a.iter().map(|&line| ('-', line)));
        return edits;
    }
    let suffix = a
        .iter()
        .rev()
        .zip(b.iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    if suffix == a.len() {
        let mut edits = Vec::with_capacity(b_all.len());
        edits.extend(a_all[..prefix].iter().map(|&line| (' ', line)));
        let mut x = 0;
        for &b_line in b {
            if x < a.len() && a[x] == b_line {
                edits.push((' ', b_line));
                x += 1;
            } else {
                edits.push(('+', b_line));
            }
        }
        return edits;
    }
    if suffix == b.len() {
        let mut edits = Vec::with_capacity(a_all.len());
        edits.extend(a_all[..prefix].iter().map(|&line| (' ', line)));
        let mut y = 0;
        for &a_line in a {
            if y < b.len() && b[y] == a_line {
                edits.push((' ', a_line));
                y += 1;
            } else {
                edits.push(('-', a_line));
            }
        }
        return edits;
    }
    if a.len() + b.len() >= 256 {
        let disjoint = if a.len() <= b.len() {
            let set: HashSet<&str> = a.iter().copied().collect();
            b.iter().all(|line| !set.contains(line))
        } else {
            let set: HashSet<&str> = b.iter().copied().collect();
            a.iter().all(|line| !set.contains(line))
        };
        if disjoint {
            let mut edits = Vec::with_capacity(prefix + a.len() + b.len());
            edits.extend(a_all[..prefix].iter().map(|&line| (' ', line)));
            edits.extend(a.iter().map(|&line| ('-', line)));
            edits.extend(b.iter().map(|&line| ('+', line)));
            return edits;
        }
    }
    let max = a.len() + b.len();
    let offset = max + 1;
    // Before step d only diagonals offset-d+1..=offset+d-1 are written; the backtrack reads one past each edge.
    let band = |v: &[usize], d: usize| v[offset - d - 1..=offset + d + 1].to_vec();
    let mut interval = 1;
    while interval * interval < max + 1 {
        interval += 1;
    }
    let mut v = vec![0usize; 2 * max + 3];
    let mut checkpoints = Vec::new();
    let mut distance = 0;
    for d in 0..=max {
        if d % interval == 0 {
            checkpoints.push(band(&v, d));
        }
        if myers_step(&mut v, d, offset, a, b) {
            distance = d;
            break;
        }
    }
    let (mut x, mut y) = (a.len(), b.len());
    let mut edits = Vec::with_capacity(prefix + a.len() + b.len());
    for (block, checkpoint) in checkpoints.iter().enumerate().rev() {
        let start = block * interval;
        let end = (start + interval - 1).min(distance);
        v.fill(0);
        v[offset - start - 1..=offset + start + 1].copy_from_slice(checkpoint);
        let mut trace = Vec::with_capacity(end - start + 1);
        for d in start..=end {
            trace.push(band(&v, d));
            if d < end {
                myers_step(&mut v, d, offset, a, b);
            }
        }
        for d in (start..=end).rev() {
            let snapshot = &trace[d - start];
            let lo = offset - d - 1;
            let at = |index: usize| snapshot[index - lo];
            let k = offset + x - y;
            let previous_k = if k == offset - d || (k != offset + d && at(k - 1) < at(k + 1)) {
                k + 1
            } else {
                k - 1
            };
            let previous_x = at(previous_k);
            let previous_y = if previous_k >= offset {
                previous_x.saturating_sub(previous_k - offset)
            } else {
                previous_x + offset - previous_k
            };
            while x > previous_x && y > previous_y {
                x -= 1;
                y -= 1;
                edits.push((' ', a[x]));
            }
            if d > 0 {
                if x == previous_x {
                    y -= 1;
                    edits.push(('+', b[y]));
                } else {
                    x -= 1;
                    edits.push(('-', a[x]));
                }
            }
        }
    }
    edits.extend(a_all[..prefix].iter().rev().map(|&line| (' ', line)));
    edits.reverse();
    // jsdiff groups removals before additions within each changed block.
    let mut index = prefix;
    while index < edits.len() {
        if edits[index].0 == ' ' {
            index += 1;
            continue;
        }
        let end = edits[index..]
            .iter()
            .position(|e| e.0 == ' ')
            .map_or(edits.len(), |n| index + n);
        edits[index..end].sort_by_key(|e| if e.0 == '-' { 0 } else { 1 });
        index = end;
    }
    edits
}
pub fn generate_diff_string(old: &str, new: &str, context: usize) -> EditDiffResult {
    generate_diff_string_from_rows(&diff_lines(old, new), old, new, context)
}
/// [`generate_diff_string`] over rows already computed by [`diff_lines`] for the same inputs.
pub(crate) fn generate_diff_string_from_rows(
    rows: &[(char, &str)],
    old: &str,
    new: &str,
    context: usize,
) -> EditDiffResult {
    let width = old
        .split('\n')
        .count()
        .max(new.split('\n').count())
        .to_string()
        .len();
    let mut output = Vec::new();
    let (mut old_line, mut new_line) = (1, 1);
    let mut first = None;
    let mut index = 0;
    while index < rows.len() {
        let (kind, line) = rows[index];
        if kind != ' ' {
            first.get_or_insert(new_line);
            let number = if kind == '+' { new_line } else { old_line };
            output.push(format!(
                "{kind}{number:>width$} {}",
                line.strip_suffix('\n').unwrap_or(line)
            ));
            if kind == '+' {
                new_line += 1;
            } else {
                old_line += 1;
            }
            index += 1;
            continue;
        }
        let end = rows[index..]
            .iter()
            .position(|r| r.0 != ' ')
            .map_or(rows.len(), |n| index + n);
        let leading = index > 0;
        let trailing = end < rows.len();
        let length = end - index;
        let mut elided = false;
        for (relative, (_, line)) in rows[index..end].iter().enumerate() {
            let show = (leading && relative < context)
                || (trailing && relative >= length.saturating_sub(context));
            if show {
                output.push(format!(
                    " {old_line:>width$} {}",
                    line.strip_suffix('\n').unwrap_or(line)
                ));
                elided = false;
            } else if (leading || trailing) && !elided {
                output.push(format!(" {:>width$} ...", ""));
                elided = true;
            }
            old_line += 1;
            new_line += 1;
        }
        index = end;
    }
    EditDiffResult {
        diff: output.join("\n"),
        first_changed_line: first,
    }
}
pub fn generate_unified_patch(path: &str, old: &str, new: &str, context: usize) -> String {
    crate::unified_diff::create_unified_patch(path, path, old, new, context)
}

#[cfg(test)]
mod tests {
    use super::diff_lines;

    /// The previous full-trace implementation, kept as the oracle for `diff_lines`.
    fn reference_diff_lines<'a>(old: &'a str, new: &'a str) -> Vec<(char, &'a str)> {
        let a: Vec<_> = old.split_inclusive('\n').collect();
        let b: Vec<_> = new.split_inclusive('\n').collect();
        let max = a.len() + b.len();
        let offset = max + 1;
        let mut v = vec![0usize; 2 * max + 3];
        let mut trace = Vec::new();
        let mut distance = 0;
        'search: for d in 0..=max {
            trace.push(v.clone());
            for step in (0..=2 * d).step_by(2) {
                let k = offset + step - d;
                let mut x = if step == 0 || (step != 2 * d && v[k - 1] < v[k + 1]) {
                    v[k + 1]
                } else {
                    v[k - 1] + 1
                };
                let mut y = x + d - step;
                while x < a.len() && y < b.len() && a[x] == b[y] {
                    x += 1;
                    y += 1;
                }
                v[k] = x;
                if x == a.len() && y == b.len() {
                    distance = d;
                    break 'search;
                }
            }
        }
        let (mut x, mut y) = (a.len(), b.len());
        let mut edits = Vec::new();
        for d in (0..=distance).rev() {
            let v = &trace[d];
            let k = offset + x - y;
            let previous_k = if k == offset - d || (k != offset + d && v[k - 1] < v[k + 1]) {
                k + 1
            } else {
                k - 1
            };
            let previous_x = v[previous_k];
            let previous_y = if previous_k >= offset {
                previous_x.saturating_sub(previous_k - offset)
            } else {
                previous_x + offset - previous_k
            };
            while x > previous_x && y > previous_y {
                x -= 1;
                y -= 1;
                edits.push((' ', a[x]));
            }
            if d > 0 {
                if x == previous_x {
                    y -= 1;
                    edits.push(('+', b[y]));
                } else {
                    x -= 1;
                    edits.push(('-', a[x]));
                }
            }
        }
        edits.reverse();
        let mut index = 0;
        while index < edits.len() {
            if edits[index].0 == ' ' {
                index += 1;
                continue;
            }
            let end = edits[index..]
                .iter()
                .position(|e| e.0 == ' ')
                .map_or(edits.len(), |n| index + n);
            edits[index..end].sort_by_key(|e| if e.0 == '-' { 0 } else { 1 });
            index = end;
        }
        edits
    }

    fn pseudo_random_text(seed: u64, lines: usize, alphabet: u64) -> String {
        let mut state = seed;
        (0..lines)
            .map(|_| {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                format!("line {}\n", (state >> 33) % alphabet)
            })
            .collect()
    }

    #[test]
    fn checkpointed_diff_matches_full_trace_reference() {
        let full_old: String = (0..200).map(|i| format!("old {i}\n")).collect();
        let full_new: String = (0..150).map(|i| format!("new {i}\n")).collect();
        let mut cases: Vec<(String, String)> = vec![
            (String::new(), String::new()),
            (String::new(), "a\nb".into()),
            ("a\nb".into(), String::new()),
            ("a\n".into(), "a\na\n".into()),
            ("a\nb\nc\n".into(), "a\nx\nc\n".into()),
            ("a\nb\nc".into(), "a\nb\nc\n".into()),
            (full_old.clone(), full_new.clone()),
            (full_old, String::new()),
            (String::new(), full_new),
        ];
        for seed in 0..24 {
            let old = pseudo_random_text(seed, 40 + (seed as usize * 7) % 90, 3 + seed % 6);
            let new =
                pseudo_random_text(seed + 1000, 30 + (seed as usize * 11) % 100, 3 + seed % 6);
            cases.push((old, new));
        }
        for (old, new) in &cases {
            assert_eq!(
                diff_lines(old, new),
                reference_diff_lines(old, new),
                "old={old:?} new={new:?}"
            );
        }
    }

    #[test]
    fn diff_lines_fast_paths_match_reference_on_randomized_and_edge_cases() {
        // Specific tie-breaking cases where naive suffix stripping would diverge from Myers.
        let tricky = [
            ("b\na\n", "x\nb\nb\na\n"),
            ("b\na\nb\n", "a\nb\nb\n"),
            ("a\nb\nb\n", "b\na\nb\n"),
            ("x\nb\nb\na\n", "b\na\n"),
            ("b\nc\na\n", "z\nb\nx\nb\nc\na\n"),
            ("z\nb\nx\nb\nc\na\n", "b\nc\na\n"),
            ("a\r\nb\r\nc\r\n", "a\r\nx\r\nc\r\n"),
            ("a\r\nb\r\n", "a\r\nb"),
            ("\n\n\n", "\n\n\n\n"),
            ("dup\ndup\ndup\n", "x\ndup\ndup\ndup\n"),
            ("x\ndup\ndup\ndup\n", "dup\ndup\ndup\n"),
        ];
        for (old, new) in tricky {
            assert_eq!(
                diff_lines(old, new),
                reference_diff_lines(old, new),
                "old={old:?} new={new:?}"
            );
        }

        // Randomized pure insertions, pure deletions, prefix/suffix, and general diffs.
        for seed in 0..80u64 {
            let prefix = pseudo_random_text(seed + 10, (seed as usize * 3) % 25, 4);
            let suffix = pseudo_random_text(seed + 20, (seed as usize * 5) % 25, 4);
            let inserted = pseudo_random_text(seed + 30, 1 + (seed as usize * 7) % 20, 4);
            let a_ins = format!("{prefix}{suffix}");
            let b_ins = format!("{prefix}{inserted}{suffix}");
            assert_eq!(
                diff_lines(&a_ins, &b_ins),
                reference_diff_lines(&a_ins, &b_ins),
                "pure insert seed={seed}"
            );
            assert_eq!(
                diff_lines(&b_ins, &a_ins),
                reference_diff_lines(&b_ins, &a_ins),
                "pure delete seed={seed}"
            );

            let mid_a = pseudo_random_text(seed + 40, 1 + (seed as usize * 9) % 30, 3 + seed % 5);
            let mid_b = pseudo_random_text(seed + 50, 1 + (seed as usize * 11) % 30, 3 + seed % 5);
            let old = format!("{prefix}{mid_a}{suffix}");
            let new = format!("{prefix}{mid_b}{suffix}");
            assert_eq!(
                diff_lines(&old, &new),
                reference_diff_lines(&old, &new),
                "general seed={seed}"
            );
        }

        // Disjoint large remainder (>= 256 lines) with shared prefix.
        let shared_prefix: String = (0..20).map(|i| format!("same {i}\n")).collect();
        let disjoint_old: String = format!(
            "{shared_prefix}{}",
            (0..200)
                .map(|i| format!("old_only_{i}\n"))
                .collect::<String>()
        );
        let disjoint_new: String = format!(
            "{shared_prefix}{}",
            (0..180)
                .map(|i| format!("new_only_{i}\n"))
                .collect::<String>()
        );
        assert_eq!(
            diff_lines(&disjoint_old, &disjoint_new),
            reference_diff_lines(&disjoint_old, &disjoint_new)
        );
    }

    #[test]
    fn diff_lines_large_scale_fast_paths() {
        let lines_20k: String = (0..20_000).map(|i| format!("line {i:05}\n")).collect();
        // 20k new file
        let added = diff_lines("", &lines_20k);
        assert_eq!(added.len(), 20_000);
        assert!(added.iter().all(|(k, _)| *k == '+'));
        // 20k delete
        let deleted = diff_lines(&lines_20k, "");
        assert_eq!(deleted.len(), 20_000);
        assert!(deleted.iter().all(|(k, _)| *k == '-'));
        // 2k disjoint rewrite
        let old_2k: String = (0..2_000).map(|i| format!("old_{i}\n")).collect();
        let new_2k: String = (0..2_000).map(|i| format!("new_{i}\n")).collect();
        let rewritten = diff_lines(&old_2k, &new_2k);
        assert_eq!(rewritten.len(), 4_000);
        assert!(rewritten[..2_000].iter().all(|(k, _)| *k == '-'));
        assert!(rewritten[2_000..].iter().all(|(k, _)| *k == '+'));
        // 2k mid-file insert in 20k file
        let prefix: String = (0..10_000).map(|i| format!("line {i:05}\n")).collect();
        let middle: String = (0..2_000).map(|i| format!("ins {i:04}\n")).collect();
        let suffix: String = (10_000..20_000).map(|i| format!("line {i:05}\n")).collect();
        let with_insert = format!("{prefix}{middle}{suffix}");
        let inserted = diff_lines(&lines_20k, &with_insert);
        assert_eq!(inserted.len(), 22_000);
        assert!(inserted[..10_000].iter().all(|(k, _)| *k == ' '));
        assert!(inserted[10_000..12_000].iter().all(|(k, _)| *k == '+'));
        assert!(inserted[12_000..].iter().all(|(k, _)| *k == ' '));
        // 2k mid-file delete from 22k file
        let removed = diff_lines(&with_insert, &lines_20k);
        assert_eq!(removed.len(), 22_000);
        assert!(removed[..10_000].iter().all(|(k, _)| *k == ' '));
        assert!(removed[10_000..12_000].iter().all(|(k, _)| *k == '-'));
        assert!(removed[12_000..].iter().all(|(k, _)| *k == ' '));
    }

    #[test]
    fn is_fuzzy_normalized_matches_normalize_for_fuzzy_match() {
        for byte in 0u8..128 {
            let ch = char::from(byte);
            let single = ch.to_string();
            assert_eq!(
                super::is_fuzzy_normalized(&single),
                super::normalize_for_fuzzy_match(&single) == single,
                "byte={byte:#x}"
            );
            let before_nl = format!("x{ch}\ny");
            assert_eq!(
                super::is_fuzzy_normalized(&before_nl),
                super::normalize_for_fuzzy_match(&before_nl) == before_nl,
                "before_nl byte={byte:#x}"
            );
        }
        assert!(!super::is_fuzzy_normalized("“smart”\n"));
        assert!(!super::is_fuzzy_normalized("trailing \n"));
        assert!(!super::is_fuzzy_normalized("trailing\t"));
        assert!(super::is_fuzzy_normalized("plain ascii\nline 2\n"));
        assert!(super::is_fuzzy_normalized(""));
    }

    #[test]
    fn apply_edits_exact_fuzzy_mixed_crlf_bom_and_ambiguity() {
        use super::{Edit, apply_edits_to_normalized_content, edit_file_bytes};

        // Mixed exact + fuzzy edits
        let mixed = apply_edits_to_normalized_content(
            "exact line\n“smart”  \nkeep  \n",
            &[
                Edit {
                    old_text: "exact line".into(),
                    new_text: "EXACT LINE".into(),
                },
                Edit {
                    old_text: "\"smart\"".into(),
                    new_text: "SMART".into(),
                },
            ],
            "mixed.txt",
        )
        .expect("mixed exact+fuzzy");
        assert_eq!(mixed.new_content, "EXACT LINE\nSMART\nkeep  \n");

        // Exact match that becomes ambiguous under fuzzy normalization
        let ambig = apply_edits_to_normalized_content(
            "‘a’\n'a'\n",
            &[Edit {
                old_text: "'a'".into(),
                new_text: "b".into(),
            }],
            "ambig.txt",
        )
        .expect_err("fuzzy ambiguity must still error");
        assert!(ambig.to_string().contains("Found 2 occurrences"));

        // Content is fuzzy-normalized (no trailing line whitespace), but old_text has trailing space
        let old_trailing = apply_edits_to_normalized_content(
            "a  b\na\n",
            &[Edit {
                old_text: "a  ".into(),
                new_text: "x  ".into(),
            }],
            "trailing.txt",
        )
        .expect_err("normalized old_text 'a' occurs twice");
        assert!(old_trailing.to_string().contains("Found 2 occurrences"));

        // CRLF + UTF-8 BOM preserved on untouched lines
        let bom_crlf = "\u{feff}line1\r\nline2\r\nline3\r\n";
        let (applied, bytes) = edit_file_bytes(
            "bom.txt",
            bom_crlf.as_bytes(),
            &[Edit {
                old_text: "line2".into(),
                new_text: "LINE2".into(),
            }],
        )
        .expect("bom crlf edit");
        assert_eq!(applied.new_content, "line1\nLINE2\nline3\n");
        assert_eq!(
            String::from_utf8(bytes).expect("utf8"),
            "\u{feff}line1\r\nLINE2\r\nline3\r\n"
        );

        // Empty file edit fails cleanly
        let empty_err = apply_edits_to_normalized_content(
            "",
            &[Edit {
                old_text: "missing".into(),
                new_text: "x".into(),
            }],
            "empty.txt",
        )
        .expect_err("missing in empty file");
        assert!(empty_err.to_string().contains("Could not find"));
    }

    #[test]
    #[ignore = "10WH release microbenchmark"]
    fn bench_10wh_diff_and_edit_before_vs_after() {
        use super::{
            Edit, TextReplacement, apply_edits_to_normalized_content,
            apply_replacements_preserving_unchanged_lines, fuzzy_find_text, myers_step,
            normalize_for_fuzzy_match, normalize_to_lf,
        };
        use std::hint::black_box;
        use std::time::Instant;

        fn baseline_checkpointed_diff_lines<'a>(
            old: &'a str,
            new: &'a str,
        ) -> Vec<(char, &'a str)> {
            let a: Vec<_> = old.split_inclusive('\n').collect();
            let b: Vec<_> = new.split_inclusive('\n').collect();
            let max = a.len() + b.len();
            let offset = max + 1;
            let band = |v: &[usize], d: usize| v[offset - d - 1..=offset + d + 1].to_vec();
            let mut interval = 1;
            while interval * interval < max + 1 {
                interval += 1;
            }
            let mut v = vec![0usize; 2 * max + 3];
            let mut checkpoints = Vec::new();
            let mut distance = 0;
            for d in 0..=max {
                if d % interval == 0 {
                    checkpoints.push(band(&v, d));
                }
                if myers_step(&mut v, d, offset, &a, &b) {
                    distance = d;
                    break;
                }
            }
            let (mut x, mut y) = (a.len(), b.len());
            let mut edits = Vec::new();
            for (block, checkpoint) in checkpoints.iter().enumerate().rev() {
                let start = block * interval;
                let end = (start + interval - 1).min(distance);
                v.fill(0);
                v[offset - start - 1..=offset + start + 1].copy_from_slice(checkpoint);
                let mut trace = Vec::with_capacity(end - start + 1);
                for d in start..=end {
                    trace.push(band(&v, d));
                    if d < end {
                        myers_step(&mut v, d, offset, &a, &b);
                    }
                }
                for d in (start..=end).rev() {
                    let snapshot = &trace[d - start];
                    let lo = offset - d - 1;
                    let at = |index: usize| snapshot[index - lo];
                    let k = offset + x - y;
                    let previous_k =
                        if k == offset - d || (k != offset + d && at(k - 1) < at(k + 1)) {
                            k + 1
                        } else {
                            k - 1
                        };
                    let previous_x = at(previous_k);
                    let previous_y = if previous_k >= offset {
                        previous_x.saturating_sub(previous_k - offset)
                    } else {
                        previous_x + offset - previous_k
                    };
                    while x > previous_x && y > previous_y {
                        x -= 1;
                        y -= 1;
                        edits.push((' ', a[x]));
                    }
                    if d > 0 {
                        if x == previous_x {
                            y -= 1;
                            edits.push(('+', b[y]));
                        } else {
                            x -= 1;
                            edits.push(('-', a[x]));
                        }
                    }
                }
            }
            edits.reverse();
            let mut index = 0;
            while index < edits.len() {
                if edits[index].0 == ' ' {
                    index += 1;
                    continue;
                }
                let end = edits[index..]
                    .iter()
                    .position(|e| e.0 == ' ')
                    .map_or(edits.len(), |n| index + n);
                edits[index..end].sort_by_key(|e| if e.0 == '-' { 0 } else { 1 });
                index = end;
            }
            edits
        }

        fn baseline_apply_edits(content: &str, edits: &[Edit]) -> String {
            let edits: Vec<_> = edits
                .iter()
                .map(|e| Edit {
                    old_text: normalize_to_lf(&e.old_text),
                    new_text: normalize_to_lf(&e.new_text),
                })
                .collect();
            let fuzzy = edits
                .iter()
                .any(|e| fuzzy_find_text(content, &e.old_text).used_fuzzy_match);
            let base = if fuzzy {
                normalize_for_fuzzy_match(content)
            } else {
                content.into()
            };
            let normalized_base = normalize_for_fuzzy_match(&base);
            let mut matched = Vec::new();
            for (index, edit) in edits.iter().enumerate() {
                let found = fuzzy_find_text(&base, &edit.old_text);
                let at = found.index.expect("match");
                let occurrences = normalized_base
                    .matches(&normalize_for_fuzzy_match(&edit.old_text))
                    .count();
                assert_eq!(occurrences, 1);
                matched.push(TextReplacement {
                    edit_index: index,
                    match_index: at,
                    match_length: found.match_length,
                    new_text: edit.new_text.clone(),
                });
            }
            apply_replacements_preserving_unchanged_lines(content, &base, &matched)
                .expect("apply")
                .0
        }

        let lines_20k: String = (0..20_000)
            .map(|i| format!("let value_{i:05} = {i};\n"))
            .collect();
        let old_2k: String = (0..2_000).map(|i| format!("old_line_{i:04}\n")).collect();
        let new_2k: String = (0..2_000).map(|i| format!("new_line_{i:04}\n")).collect();
        let prefix: String = (0..10_000)
            .map(|i| format!("let value_{i:05} = {i};\n"))
            .collect();
        let middle: String = (0..2_000)
            .map(|i| format!("let inserted_{i:04} = {i};\n"))
            .collect();
        let suffix: String = (10_000..20_000)
            .map(|i| format!("let value_{i:05} = {i};\n"))
            .collect();
        let with_insert = format!("{prefix}{middle}{suffix}");

        // 1. write_new_20k
        let t0 = Instant::now();
        let b1 = black_box(baseline_checkpointed_diff_lines("", &lines_20k));
        let before_write_20k = t0.elapsed();
        let iters = 20;
        let t1 = Instant::now();
        for _ in 0..iters {
            black_box(diff_lines("", &lines_20k));
        }
        let after_write_20k = t1.elapsed() / iters;
        assert_eq!(b1, diff_lines("", &lines_20k));

        // 2. delete_20k
        let t0 = Instant::now();
        let b2 = black_box(baseline_checkpointed_diff_lines(&lines_20k, ""));
        let before_delete_20k = t0.elapsed();
        let t1 = Instant::now();
        for _ in 0..iters {
            black_box(diff_lines(&lines_20k, ""));
        }
        let after_delete_20k = t1.elapsed() / iters;
        assert_eq!(b2, diff_lines(&lines_20k, ""));

        // 3. rewrite_2k
        let t0 = Instant::now();
        let b3 = black_box(baseline_checkpointed_diff_lines(&old_2k, &new_2k));
        let before_rewrite_2k = t0.elapsed();
        let iters_r = 50;
        let t1 = Instant::now();
        for _ in 0..iters_r {
            black_box(diff_lines(&old_2k, &new_2k));
        }
        let after_rewrite_2k = t1.elapsed() / iters_r;
        assert_eq!(b3, diff_lines(&old_2k, &new_2k));

        // 4. insert_2k_in_20k
        let t0 = Instant::now();
        let b4 = black_box(baseline_checkpointed_diff_lines(&lines_20k, &with_insert));
        let before_insert_2k = t0.elapsed();
        let t1 = Instant::now();
        for _ in 0..iters {
            black_box(diff_lines(&lines_20k, &with_insert));
        }
        let after_insert_2k = t1.elapsed() / iters;
        assert_eq!(b4, diff_lines(&lines_20k, &with_insert));

        // 5. edit_500L_1edit
        let lines_500: String = (0..500)
            .map(|i| format!("let value_{i:05} = {i};\n"))
            .collect();
        let edit_500 = [Edit {
            old_text: "let value_00250 = 250;".into(),
            new_text: "let value_00250 = 999;".into(),
        }];
        let iters_500 = 200;
        let t0 = Instant::now();
        for _ in 0..iters_500 {
            black_box(baseline_apply_edits(&lines_500, &edit_500));
        }
        let before_edit_500 = t0.elapsed() / iters_500;
        let t1 = Instant::now();
        for _ in 0..iters_500 {
            black_box(
                apply_edits_to_normalized_content(&lines_500, &edit_500, "f.rs").expect("edit"),
            );
        }
        let after_edit_500 = t1.elapsed() / iters_500;

        // 6. edit_20kL_1edit
        let edit_20k = [Edit {
            old_text: "let value_10000 = 10000;".into(),
            new_text: "let value_10000 = 99999;".into(),
        }];
        let iters_20k = 20;
        let t0 = Instant::now();
        for _ in 0..iters_20k {
            black_box(baseline_apply_edits(&lines_20k, &edit_20k));
        }
        let before_edit_20k = t0.elapsed() / iters_20k;
        let t1 = Instant::now();
        for _ in 0..iters_20k {
            black_box(
                apply_edits_to_normalized_content(&lines_20k, &edit_20k, "f.rs").expect("edit"),
            );
        }
        let after_edit_20k = t1.elapsed() / iters_20k;

        println!("=== 10WH maho-tools BEFORE vs AFTER (--release) ===");
        println!(
            "write_new_20k:    before={:?} after={:?} speedup={:.1}x",
            before_write_20k,
            after_write_20k,
            before_write_20k.as_secs_f64() / after_write_20k.as_secs_f64()
        );
        println!(
            "delete_20k:       before={:?} after={:?} speedup={:.1}x",
            before_delete_20k,
            after_delete_20k,
            before_delete_20k.as_secs_f64() / after_delete_20k.as_secs_f64()
        );
        println!(
            "rewrite_2k:       before={:?} after={:?} speedup={:.1}x",
            before_rewrite_2k,
            after_rewrite_2k,
            before_rewrite_2k.as_secs_f64() / after_rewrite_2k.as_secs_f64()
        );
        println!(
            "insert_2k_in_20k: before={:?} after={:?} speedup={:.1}x",
            before_insert_2k,
            after_insert_2k,
            before_insert_2k.as_secs_f64() / after_insert_2k.as_secs_f64()
        );
        println!(
            "edit_500L_1edit:  before={:?} after={:?} speedup={:.1}x",
            before_edit_500,
            after_edit_500,
            before_edit_500.as_secs_f64() / after_edit_500.as_secs_f64()
        );
        println!(
            "edit_20kL_1edit:  before={:?} after={:?} speedup={:.1}x",
            before_edit_20k,
            after_edit_20k,
            before_edit_20k.as_secs_f64() / after_edit_20k.as_secs_f64()
        );
    }
}
