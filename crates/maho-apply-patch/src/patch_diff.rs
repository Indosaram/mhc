#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PatchDiff {
    pub diff: String,
    pub added: usize,
    pub removed: usize,
}
pub fn create_patch_diff(old: &str, new: &str) -> PatchDiff {
    let rows = maho_tools::edit_diff::diff_lines(old, new);
    create_patch_diff_from_rows(&rows, old, new)
}

/// [`create_patch_diff`] over rows already computed by [`maho_tools::edit_diff::diff_lines`]
/// for the same `(old, new)` pair.
pub(crate) fn create_patch_diff_from_rows(
    rows: &[(char, &str)],
    old: &str,
    new: &str,
) -> PatchDiff {
    // PERF-DIVERGENCE(senpi gpt-apply-patch/preview.ts): upstream builds a full-context unified
    // patch string and re-parses it line by line; this port formats directly from the already
    // computed `diff_lines` rows, avoiding both the redundant diff pass and intermediate string.
    // Output and added/removed counts are identical.
    let width = old
        .split('\n')
        .count()
        .max(new.split('\n').count())
        .to_string()
        .len();
    let (mut old_line, mut new_line, mut added, mut removed) = (1, 1, 0, 0);
    let mut output = Vec::with_capacity(rows.len());
    for &(kind, line) in rows {
        let value = line.strip_suffix('\n').unwrap_or(line);
        match kind {
            '+' => {
                output.push(format!("+{new_line:>width$} {value}"));
                new_line += 1;
                added += 1;
            }
            '-' => {
                output.push(format!("-{old_line:>width$} {value}"));
                old_line += 1;
                removed += 1;
            }
            ' ' => {
                output.push(format!(" {old_line:>width$} {value}"));
                old_line += 1;
                new_line += 1;
            }
            _ => {}
        }
    }
    PatchDiff {
        diff: output.join("\n"),
        added,
        removed,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn numbered_diff_preserves_carriage_returns() {
        let result = create_patch_diff("old\r\n", "new\r\n");
        assert_eq!(result.diff, "-1 old\r\n+1 new\r");
        assert_eq!((result.added, result.removed), (1, 1));
    }
    #[test]
    fn numbered_replacement_preserves_context() {
        assert_eq!(
            create_patch_diff("same\nold\n", "same\nnew\n"),
            PatchDiff {
                diff: " 1 same\n-2 old\n+2 new".into(),
                added: 1,
                removed: 1
            }
        );
    }
    #[test]
    fn identical_content_is_not_elided() {
        assert_eq!(
            create_patch_diff("a\nb", "a\nb"),
            PatchDiff {
                diff: " 1 a\n 2 b".into(),
                added: 0,
                removed: 0
            }
        );
        assert!(create_patch_diff("", "").diff.is_empty());
    }
    #[test]
    fn newline_only_change_counts_both_lines() {
        assert_eq!(create_patch_diff("a", "a\n").diff, "-1 a\n+1 a");
    }
}
