use super::{
    engine::GrepEngineMatch,
    index::{FileMatch, GrepToolMatch},
};
use std::collections::{BTreeMap, BTreeSet};

pub struct ContentPage {
    pub matches: Vec<GrepToolMatch>,
    pub file_matches: Vec<FileMatch>,
    pub per_file_limit_reached: bool,
    pub total_limit_reached: bool,
}

/// Deals a content page round-robin across its files under the per-file cap, the page limit and the byte budget.
pub fn admit_content(
    rows: &[GrepEngineMatch],
    limit: u32,
    cap: u32,
    before: u32,
    after: u32,
) -> ContentPage {
    let mut groups: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (i, row) in rows.iter().enumerate().filter(|(_, r)| !r.is_context) {
        groups.entry(&row.path).or_default().push(i);
    }
    let mut admitted = BTreeSet::new();
    for round in 0..cap as usize {
        for group in groups.values() {
            if admitted.len() < limit as usize
                && let Some(i) = group.get(round)
            {
                admitted.insert(*i);
            }
        }
    }
    let per_file_limit_reached = groups.values().any(|group| group.len() > cap as usize);
    let mut total_limit_reached = groups
        .values()
        .map(|group| group.len().min(cap as usize))
        .sum::<usize>()
        > admitted.len();
    // Context belongs only to admitted matches, not to discarded matches from the second phase.
    let mut matches = Vec::new();
    let mut bytes = 0;
    for (i, row) in rows.iter().enumerate() {
        if admitted.contains(&i)
            || (row.is_context
                && admitted.iter().any(|i| {
                    let m = &rows[*i];
                    m.path == row.path
                        && row.line >= m.line.saturating_sub(before)
                        && row.line <= m.line.saturating_add(after)
                }))
        {
            bytes += format!("{}\n{}: {}\n", row.path, row.line, row.text).len();
            if bytes > crate::truncate::DEFAULT_MAX_BYTES - 2048 {
                total_limit_reached = true;
            } else {
                matches.push(GrepToolMatch::from(row));
            }
        }
    }
    let mut counts = BTreeMap::new();
    for row in matches.iter().filter(|r| !r.is_context) {
        *counts.entry(row.path.clone()).or_insert(0u32) += 1;
    }
    matches.retain(|r| counts.contains_key(&r.path));
    ContentPage {
        matches,
        file_matches: counts
            .into_iter()
            .map(|(path, count)| FileMatch {
                path,
                count: Some(count),
            })
            .collect(),
        per_file_limit_reached,
        total_limit_reached,
    }
}
