use crate::types::HistoryEntry;
// PERF-DIVERGENCE(packages/coding-agent/src/core/extensions/builtin/history-search/filter.ts): upstream returns the matching entries themselves; we return their indices into `entries` so a keystroke never clones up to 10k entries.
pub fn filter_history(entries: &[HistoryEntry], query: &str) -> Vec<usize> {
    let query = query.trim();
    if query.is_empty() {
        return (0..entries.len()).collect();
    }
    let newest = entries
        .iter()
        .map(|entry| entry.timestamp)
        .max()
        .unwrap_or(0)
        .max(0);
    let mut scored: Vec<(usize, &HistoryEntry, f64)> = entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            let result = maho_tui::fuzzy::fuzzy_match(query, &entry.text);
            result.matches.then(|| {
                (
                    index,
                    entry,
                    result.score
                        + (newest.saturating_sub(entry.timestamp).max(0) as f64 / 86_400_000.0)
                            * 0.01,
                )
            })
        })
        .collect();
    scored.sort_by(|(_, left, ls), (_, right, rs)| {
        ls.total_cmp(rs)
            .then_with(|| right.timestamp.cmp(&left.timestamp))
    });
    scored.into_iter().map(|(index, _, _)| index).collect()
}
