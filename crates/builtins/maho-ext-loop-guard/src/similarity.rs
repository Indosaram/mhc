use std::cmp::Ordering;

// PERF-DIVERGENCE(loop-guard similarity.ts): upstream builds a Map<string, number> of UTF-16
// bigrams; we sort and run-length encode UTF-16 bigram pairs in a Vec and merge-join them in
// linear time. Bigram counts and Dice similarity scores are bit-for-bit identical.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BigramCounts {
    counts: Vec<([u16; 2], u32)>,
    total: u32,
}

impl BigramCounts {
    pub fn values(&self) -> impl Iterator<Item = &u32> {
        self.counts.iter().map(|(_, count)| count)
    }

    pub const fn total(&self) -> u32 {
        self.total
    }
}

pub fn bigram_counts(text: &str) -> BigramCounts {
    let mut units = text.encode_utf16();
    let Some(mut prev) = units.next() else {
        return BigramCounts::default();
    };
    let mut bigrams = Vec::with_capacity(text.len().saturating_sub(1));
    for unit in units {
        bigrams.push([prev, unit]);
        prev = unit;
    }
    if bigrams.is_empty() {
        return BigramCounts::default();
    }
    let total = u32::try_from(bigrams.len()).unwrap_or(u32::MAX);
    bigrams.sort_unstable();
    let mut counts = Vec::with_capacity(bigrams.len().min(256));
    let mut iter = bigrams.into_iter();
    if let Some(mut current) = iter.next() {
        let mut run = 1_u32;
        for gram in iter {
            if gram == current {
                run += 1;
            } else {
                counts.push((current, run));
                current = gram;
                run = 1;
            }
        }
        counts.push((current, run));
    }
    BigramCounts { counts, total }
}

pub fn dice_similarity(a: &BigramCounts, b: &BigramCounts) -> f64 {
    let total_a = a.total;
    let total_b = b.total;
    if total_a == 0 && total_b == 0 {
        return 1.0;
    }
    if total_a == 0 || total_b == 0 {
        return 0.0;
    }
    let mut i = 0_usize;
    let mut j = 0_usize;
    let mut intersection = 0_u32;
    while i < a.counts.len() && j < b.counts.len() {
        let (ga, ca) = a.counts[i];
        let (gb, cb) = b.counts[j];
        match ga.cmp(&gb) {
            Ordering::Less => i += 1,
            Ordering::Greater => j += 1,
            Ordering::Equal => {
                intersection += ca.min(cb);
                i += 1;
                j += 1;
            }
        }
    }
    2.0 * f64::from(intersection) / (f64::from(total_a) + f64::from(total_b))
}
pub fn mean_adjacent_similarity(args: &[String]) -> f64 {
    if args.len() < 2 {
        return 1.0;
    }
    let grams: Vec<_> = args.iter().map(|s| bigram_counts(s)).collect();
    let (total, count) = grams.windows(2).fold((0.0, 0_u32), |(total, count), pair| {
        (total + dice_similarity(&pair[0], &pair[1]), count + 1)
    });
    total / f64::from(count)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn identical_strings_score_one() {
        let grams = bigram_counts("abcdef");
        let result = dice_similarity(&grams, &grams);
        assert!((result - 1.0).abs() < f64::EPSILON);
    }
    #[test]
    fn disjoint_strings_score_zero() {
        let a = bigram_counts("aaaa");
        let b = bigram_counts("zzzz");
        let result = dice_similarity(&a, &b);
        assert!(result.abs() < f64::EPSILON);
    }
    #[test]
    fn unicode_counts_utf16_bigrams() {
        let text = "😀😀";
        let result = bigram_counts(text);
        assert_eq!(result.values().sum::<u32>(), 3);
    }
    #[test]
    fn pagination_separates_from_distinct_queries() {
        let pagination = [
            "{\"path\":\"src/app.ts\",\"offset\":1,\"limit\":200}",
            "{\"path\":\"src/app.ts\",\"offset\":201,\"limit\":200}",
            "{\"path\":\"src/app.ts\",\"offset\":401,\"limit\":200}",
        ]
        .map(String::from);
        let queries = [
            "{\"query\":\"tool call loop detection\"}",
            "{\"query\":\"typescript vitest fake timers\"}",
            "{\"query\":\"kubernetes pod eviction policy\"}",
        ]
        .map(String::from);
        let result = (
            mean_adjacent_similarity(&pagination),
            mean_adjacent_similarity(&queries),
        );
        assert!(result.0 >= 0.85);
        assert!(result.1 < 0.85);
    }
}
