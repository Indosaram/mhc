//! Favorites-aware relevance ranking, ported from pinned model-search-rank.ts.
use crate::model_search::ModelSearchItem;
use maho_tui::fuzzy::fuzzy_match_lower;
use std::cmp::Ordering;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedModelSearchItem {
    fields: [String; 4],
    id_utf16_len: usize,
}

impl PreparedModelSearchItem {
    pub fn from_model(model: &ModelSearchItem) -> Self {
        let id = model.id.to_lowercase();
        let provider = model.provider.to_lowercase();
        let full_id = format!("{provider}/{id}");
        let name = model.name.as_deref().unwrap_or_default().to_lowercase();
        let id_utf16_len = id.encode_utf16().count();
        Self {
            fields: [id, name, provider, full_id],
            id_utf16_len,
        }
    }

    pub fn from_parts(provider: &str, id: &str, name: &str) -> Self {
        let id = id.to_lowercase();
        let provider = provider.to_lowercase();
        let full_id = format!("{provider}/{id}");
        let name = name.to_lowercase();
        let id_utf16_len = id.encode_utf16().count();
        Self {
            fields: [id, name, provider, full_id],
            id_utf16_len,
        }
    }
}

#[derive(Clone, Copy)]
struct TokenMatch {
    tier: usize,
    field_weight: usize,
    cost: f64,
}

fn match_field(token: &str, field: &str) -> Option<(usize, f64)> {
    if field.is_empty() {
        return None;
    }
    if field == token {
        return Some((0, 0.0));
    }
    let mut best = None;
    for (index, _) in field.match_indices(token) {
        let left = index == 0 || !field.as_bytes()[index - 1].is_ascii_alphanumeric();
        let end = index + token.len();
        let right = end == field.len() || !field.as_bytes()[end].is_ascii_alphanumeric();
        let tier = if left && right {
            1
        } else if left || right {
            2
        } else {
            3
        };
        if best.is_none_or(|(previous, _)| tier < previous) {
            best = Some((tier, field[..index].encode_utf16().count() as f64));
        }
    }
    best.or_else(|| {
        let fuzzy = fuzzy_match_lower(token, field);
        fuzzy.matches.then_some((4, fuzzy.score))
    })
}

fn match_token(token: &str, fields: &[String; 4]) -> Option<TokenMatch> {
    let mut best: Option<TokenMatch> = None;
    for (index, field) in fields.iter().enumerate() {
        let Some((tier, cost)) = match_field(token, field) else {
            continue;
        };
        let field_weight = if tier == 0 {
            [1, 3, 2, 0][index]
        } else {
            index
        };
        let candidate = TokenMatch {
            tier,
            field_weight,
            cost,
        };
        if best.is_none_or(|previous| {
            (tier, field_weight)
                .cmp(&(previous.tier, previous.field_weight))
                .then_with(|| cost.total_cmp(&previous.cost))
                == Ordering::Less
        }) {
            best = Some(candidate);
        }
    }
    best
}

fn score_plan(tokens: &[&str], fields: &[String; 4]) -> Option<[f64; 7]> {
    let mut score = [0.0; 7];
    for token in tokens {
        let matched = match_token(token, fields)?;
        if matched.tier > 0 {
            score[4 - matched.tier] += 1.0;
        }
        score[4] += matched.field_weight as f64;
        score[if matched.tier == 4 { 5 } else { 6 }] += matched.cost;
    }
    Some(score)
}

fn compare_keys(a: &[f64], b: &[f64]) -> Ordering {
    a.iter()
        .zip(b)
        .map(|(a, b)| a.total_cmp(b))
        .find(|order| !order.is_eq())
        .unwrap_or_else(|| a.len().cmp(&b.len()))
}

fn prepare_query(query: &str) -> Option<(String, Vec<String>, Vec<String>)> {
    let query = query.trim().to_lowercase();
    let normalized = query
        .split('/')
        .map(str::trim)
        .collect::<Vec<_>>()
        .join("/");
    if normalized.is_empty() {
        return None;
    }
    let compound: Vec<String> = normalized.split_whitespace().map(str::to_owned).collect();
    let legacy: Vec<String> = normalized
        .split(|c: char| c.is_whitespace() || c == '/')
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .collect();
    Some((normalized, compound, legacy))
}

fn score_prepared(
    prepared: &PreparedModelSearchItem,
    index: usize,
    normalized: &str,
    compound: &[&str],
    legacy: &[&str],
    favorites_first: bool,
    is_favorite: impl FnOnce() -> bool,
) -> Option<[f64; 11]> {
    let fields = &prepared.fields;
    // PERF-DIVERGENCE(senpi model-search-rank.ts): upstream scores both token plans per item; this port scores once when the compound and legacy token lists are identical (min of equal keys is that key). Output is identical.
    let score = if compound == legacy {
        score_plan(compound, fields)
    } else {
        [score_plan(compound, fields), score_plan(legacy, fields)]
            .into_iter()
            .flatten()
            .min_by(|a, b| compare_keys(a, b))
    }?;
    // PERF-DIVERGENCE(senpi model-search-rank.ts): upstream builds a growable array key per item; this port uses a fixed [f64; 11] to avoid a heap allocation per item per keystroke. Ordering is identical.
    let mut key = [0.0_f64; 11];
    key[0] = f64::from(normalized != fields[3]);
    key[1] = f64::from(favorites_first && !is_favorite());
    key[2..9].copy_from_slice(&score);
    key[9] = prepared.id_utf16_len as f64;
    key[10] = index as f64;
    Some(key)
}

pub fn rank_prepared_model_search_indices(
    items: &[PreparedModelSearchItem],
    query: &str,
    favorites_first: bool,
    is_favorite: impl Fn(usize) -> bool,
) -> Vec<usize> {
    let Some((normalized, compound_owned, legacy_owned)) = prepare_query(query) else {
        return (0..items.len()).collect();
    };
    let compound: Vec<&str> = compound_owned.iter().map(String::as_str).collect();
    let legacy: Vec<&str> = legacy_owned.iter().map(String::as_str).collect();
    let mut ranked = Vec::new();
    for (index, item) in items.iter().enumerate() {
        if let Some(key) = score_prepared(
            item,
            index,
            &normalized,
            &compound,
            &legacy,
            favorites_first,
            || is_favorite(index),
        ) {
            ranked.push((index, key));
        }
    }
    ranked.sort_by(|(_, a), (_, b)| compare_keys(a, b));
    ranked.into_iter().map(|(index, _)| index).collect()
}

pub fn rank_model_search_items<'a, T>(
    items: &'a [T],
    query: &str,
    get_model: impl Fn(&T) -> ModelSearchItem,
    favorites_first: bool,
    is_favorite: impl Fn(&T) -> bool,
) -> Vec<&'a T> {
    let Some((normalized, compound_owned, legacy_owned)) = prepare_query(query) else {
        return items.iter().collect();
    };
    let compound: Vec<&str> = compound_owned.iter().map(String::as_str).collect();
    let legacy: Vec<&str> = legacy_owned.iter().map(String::as_str).collect();
    let mut ranked = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let prepared = PreparedModelSearchItem::from_model(&get_model(item));
        if let Some(key) = score_prepared(
            &prepared,
            index,
            &normalized,
            &compound,
            &legacy,
            favorites_first,
            || is_favorite(item),
        ) {
            ranked.push((item, key));
        }
    }
    ranked.sort_by(|(_, a), (_, b)| compare_keys(a, b));
    ranked.into_iter().map(|(item, _)| item).collect()
}
