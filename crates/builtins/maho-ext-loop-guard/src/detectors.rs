use crate::{policy::*, tracker::ToolCallRecord};
use std::collections::{BTreeMap, BTreeSet};
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LoopGuardKind {
    Identical,
    Similar,
    Cycle,
}
#[derive(Clone, Debug, PartialEq)]
pub enum LoopGuardDetection {
    Identical {
        tool_name: String,
        count: usize,
        fingerprint: String,
    },
    Similar {
        tool_name: String,
        count: usize,
        similarity: f64,
        fingerprint: String,
    },
    Cycle {
        period: usize,
        count: usize,
        cycle_tools: Vec<String>,
        fingerprint: String,
    },
}
impl LoopGuardDetection {
    pub const fn kind(&self) -> LoopGuardKind {
        match self {
            Self::Identical { .. } => LoopGuardKind::Identical,
            Self::Similar { .. } => LoopGuardKind::Similar,
            Self::Cycle { .. } => LoopGuardKind::Cycle,
        }
    }
    pub fn fingerprint(&self) -> &str {
        match self {
            Self::Identical { fingerprint, .. }
            | Self::Similar { fingerprint, .. }
            | Self::Cycle { fingerprint, .. } => fingerprint,
        }
    }
    pub const fn count(&self) -> usize {
        match self {
            Self::Identical { count, .. }
            | Self::Similar { count, .. }
            | Self::Cycle { count, .. } => *count,
        }
    }
    fn maximum_count(&self) -> usize {
        match self {
            Self::Identical { .. } | Self::Similar { .. } => TRACK_WINDOW,
            Self::Cycle { period, .. } => TRACK_WINDOW / period,
        }
    }
}
pub fn detect_identical_run(records: &[ToolCallRecord]) -> Option<LoopGuardDetection> {
    let last = records.last()?;
    let count = records
        .iter()
        .rev()
        .take_while(|r| r.signature == last.signature)
        .count();
    (count >= IDENTICAL_RUN_THRESHOLD).then(|| LoopGuardDetection::Identical {
        tool_name: last.tool_name.clone(),
        count,
        fingerprint: last.signature.clone(),
    })
}

// PERF-DIVERGENCE(loop-guard detectors.ts): upstream clones every `args_json`, re-parses
// target identities from JSON, and recomputes `mean_adjacent_similarity` across the full
// trailing run on every call. We check unanimity and pre-extracted target identities by
// reference and average the precomputed `prev_similarity` values in the same left-to-right
// order. Detection decisions and similarity scores are identical.
pub fn detect_similar_run(records: &[ToolCallRecord]) -> Option<LoopGuardDetection> {
    let last = records.last()?;
    let count = records
        .iter()
        .rev()
        .take_while(|r| r.tool_name == last.tool_name)
        .count();
    if count < SIMILAR_RUN_THRESHOLD {
        return None;
    }
    let run = &records[records.len() - count..];
    if run[..run.len() - 1]
        .iter()
        .all(|r| r.args_json == last.args_json)
    {
        return None;
    }
    if last.target_identity.is_some() && run.iter().all(|r| r.target_identity.is_some()) {
        let mut targets = BTreeSet::new();
        if run
            .iter()
            .all(|r| targets.insert(r.target_identity.as_deref().unwrap_or("")))
        {
            return None;
        }
    }
    let total = run[1..]
        .iter()
        .fold(0.0, |acc, r| acc + r.prev_similarity().unwrap_or(0.0));
    let similarity = total / f64::from(u32::try_from(run.len() - 1).unwrap_or(u32::MAX));
    (similarity >= SIMILARITY_THRESHOLD).then(|| LoopGuardDetection::Similar {
        tool_name: last.tool_name.clone(),
        count,
        similarity,
        fingerprint: last.tool_name.clone(),
    })
}
pub fn detect_cycle(records: &[ToolCallRecord]) -> Option<LoopGuardDetection> {
    let total = records.len();
    for period in CYCLE_MIN_PERIOD..=CYCLE_MAX_PERIOD {
        if total < period * CYCLE_REPETITION_THRESHOLD {
            continue;
        }
        let cycle = &records[total - period..];
        if cycle
            .iter()
            .map(|r| &r.signature)
            .collect::<BTreeSet<_>>()
            .len()
            < 2
        {
            continue;
        }
        let mut repetitions = 1;
        while (repetitions + 1) * period <= total {
            let start = total - (repetitions + 1) * period;
            if !records[start..start + period]
                .iter()
                .zip(cycle)
                .all(|(a, b)| a.signature == b.signature)
            {
                break;
            }
            repetitions += 1;
        }
        if repetitions >= CYCLE_REPETITION_THRESHOLD {
            return Some(LoopGuardDetection::Cycle {
                period,
                count: repetitions,
                cycle_tools: cycle.iter().map(|r| r.tool_name.clone()).collect(),
                fingerprint: cycle
                    .iter()
                    .map(|r| r.signature.as_str())
                    .collect::<Vec<_>>()
                    .join("\u{1}"),
            });
        }
    }
    None
}
struct GateEntry {
    fingerprint: String,
    last_notified_count: usize,
    saturation_notified: bool,
}
#[derive(Default)]
pub struct NoticeGate {
    entries: BTreeMap<LoopGuardKind, GateEntry>,
}
impl NoticeGate {
    pub fn admit(&mut self, detection: &LoopGuardDetection) -> bool {
        let maximum = detection.maximum_count();
        let count = detection.count();
        if let Some(existing) = self.entries.get_mut(&detection.kind())
            && existing.fingerprint == detection.fingerprint()
        {
            let saturation = !existing.saturation_notified && count >= maximum;
            if count >= existing.last_notified_count * ESCALATION_FACTOR || saturation {
                existing.last_notified_count = count;
                if saturation {
                    existing.saturation_notified = true;
                }
                return true;
            }
            return false;
        }
        self.entries.insert(
            detection.kind(),
            GateEntry {
                fingerprint: detection.fingerprint().into(),
                last_notified_count: count,
                saturation_notified: count >= maximum,
            },
        );
        true
    }
    pub fn prune(&mut self, active: &BTreeMap<LoopGuardKind, String>) {
        self.entries
            .retain(|kind, entry| active.get(kind).is_some_and(|fp| *fp == entry.fingerprint));
    }
    pub fn reset(&mut self) {
        self.entries.clear();
    }
}
pub fn detect_loop(
    records: &[ToolCallRecord],
    gate: &mut NoticeGate,
) -> Option<LoopGuardDetection> {
    let detections = [
        detect_identical_run(records),
        detect_cycle(records),
        detect_similar_run(records),
    ];
    let active = detections
        .iter()
        .flatten()
        .map(|d| (d.kind(), d.fingerprint().into()))
        .collect();
    gate.prune(&active);
    detections.into_iter().flatten().find(|d| gate.admit(d))
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::tracker::ToolCallTracker;
    fn calls(names: &[&str]) -> Vec<ToolCallRecord> {
        let mut tracker = ToolCallTracker::default();
        for name in names {
            tracker.record(name, None);
        }
        tracker.records().to_vec()
    }
    #[test]
    fn identical_below_threshold_is_absent() {
        let records = calls(&["read", "read"]);
        let result = detect_identical_run(&records);
        assert!(result.is_none());
    }
    #[test]
    fn identical_reports_full_trailing_run() {
        let records = calls(&["bash", "read", "read", "read"]);
        let result = detect_identical_run(&records).unwrap();
        assert_eq!(result.count(), 3);
    }
    #[test]
    fn identical_run_counts_key_order_insensitive_duplicates() {
        let mut tracker = ToolCallTracker::default();
        for source in [
            "{\"path\":\"a.ts\",\"limit\":50}",
            "{\"limit\":50,\"path\":\"a.ts\"}",
            "{\"path\":\"a.ts\",\"limit\":50}",
        ] {
            let args = serde_json::from_str(source).unwrap();
            tracker.record("read", Some(&args));
        }
        assert_eq!(detect_identical_run(tracker.records()).unwrap().count(), 3);
    }
    #[test]
    fn two_cycles_are_below_threshold() {
        let records = calls(&["a", "b", "a", "b"]);
        let result = detect_cycle(&records);
        assert!(result.is_none());
    }
    #[test]
    fn period_two_cycle_fires() {
        let records = calls(&["a", "b", "a", "b", "a", "b"]);
        let result = detect_cycle(&records);
        assert!(matches!(
            result,
            Some(LoopGuardDetection::Cycle {
                period: 2,
                count: 3,
                ..
            })
        ));
    }
    #[test]
    fn leading_prefix_does_not_mask_cycle() {
        let records = calls(&["seed", "a", "b", "a", "b", "a", "b"]);
        let result = detect_cycle(&records);
        assert!(result.is_some());
    }
    #[test]
    fn identical_window_is_not_cycle() {
        let records = calls(&["a"; 12]);
        let result = detect_cycle(&records);
        assert!(result.is_none());
    }
    #[test]
    fn period_three_cycle_fires() {
        let records = calls(&["a", "b", "c", "a", "b", "c", "a", "b", "c"]);
        let result = detect_cycle(&records);
        assert!(matches!(
            result,
            Some(LoopGuardDetection::Cycle {
                period: 3,
                count: 3,
                ..
            })
        ));
    }
    #[test]
    fn intermediate_counts_are_suppressed() {
        let mut gate = NoticeGate::default();
        let first = detect_loop(&calls(&["read"; 3]), &mut gate);
        let middle = detect_loop(&calls(&["read"; 5]), &mut gate);
        let doubled = detect_loop(&calls(&["read"; 6]), &mut gate);
        assert!(first.is_some());
        assert!(middle.is_none());
        assert_eq!(doubled.unwrap().count(), 6);
    }
    #[test]
    fn broken_pattern_rearms_notice() {
        let mut gate = NoticeGate::default();
        detect_loop(&calls(&["a"; 3]), &mut gate);
        detect_loop(&calls(&["a", "a", "a", "b"]), &mut gate);
        let result = detect_loop(&calls(&["a", "a", "a", "b", "a", "a", "a"]), &mut gate);
        assert!(result.is_some());
    }
    #[test]
    fn identical_is_preferred() {
        let mut gate = NoticeGate::default();
        let result = detect_loop(&calls(&["read"; 5]), &mut gate);
        assert_eq!(result.unwrap().kind(), LoopGuardKind::Identical);
    }
    #[test]
    fn distinct_read_targets_are_exempt() {
        let mut tracker = ToolCallTracker::default();
        for i in 0..6 {
            tracker.record(
                "read",
                Some(&serde_json::json!({"path":format!("src/similar-long-filename-{i}.rs")})),
            );
        }
        let result = detect_similar_run(tracker.records());
        assert!(result.is_none());
    }
    #[test]
    fn pagination_same_target_is_detected() {
        let mut tracker = ToolCallTracker::default();
        for i in 0..6 {
            tracker.record("read", Some(&serde_json::json!({"path":"src/similar-long-filename.rs", "offset":i * 200, "limit":200})));
        }
        let result = detect_similar_run(tracker.records());
        assert!(result.is_some());
    }
    #[test]
    fn saturation_notifies_once() {
        let mut gate = NoticeGate::default();
        for count in [3, 6, 12, 24, 48] {
            assert!(gate.admit(&LoopGuardDetection::Identical {
                tool_name: "read".into(),
                count,
                fingerprint: "fp".into()
            }));
        }
        let detection = LoopGuardDetection::Identical {
            tool_name: "read".into(),
            count: 64,
            fingerprint: "fp".into(),
        };
        let result = (gate.admit(&detection), gate.admit(&detection));
        assert_eq!(result, (true, false));
    }

    fn legacy_bigram_counts(text: &str) -> BTreeMap<[u16; 2], u32> {
        let units: Vec<u16> = text.encode_utf16().collect();
        let mut counts = BTreeMap::new();
        for pair in units.windows(2) {
            *counts.entry([pair[0], pair[1]]).or_default() += 1;
        }
        counts
    }

    fn legacy_dice_similarity(a: &BTreeMap<[u16; 2], u32>, b: &BTreeMap<[u16; 2], u32>) -> f64 {
        let total_a: u32 = a.values().sum();
        let total_b: u32 = b.values().sum();
        if total_a == 0 && total_b == 0 {
            return 1.0;
        }
        if total_a == 0 || total_b == 0 {
            return 0.0;
        }
        let (small, large) = if a.len() <= b.len() { (a, b) } else { (b, a) };
        let intersection: u32 = small
            .iter()
            .map(|(gram, count)| (*count).min(large.get(gram).copied().unwrap_or(0)))
            .sum();
        2.0 * f64::from(intersection) / (f64::from(total_a) + f64::from(total_b))
    }

    fn legacy_mean_adjacent_similarity(args: &[String]) -> f64 {
        if args.len() < 2 {
            return 1.0;
        }
        let grams: Vec<_> = args.iter().map(|s| legacy_bigram_counts(s)).collect();
        let (total, count) = grams.windows(2).fold((0.0, 0_u32), |(total, count), pair| {
            (
                total + legacy_dice_similarity(&pair[0], &pair[1]),
                count + 1,
            )
        });
        total / f64::from(count)
    }

    fn legacy_target_identity(record: &ToolCallRecord) -> Option<String> {
        let fields: &[&str] = match record.tool_name.as_str() {
            "read" => &["path"],
            "bash_output" => &["bash_id"],
            "task_output" => &["task_id", "name"],
            "task_update" => &["task_id"],
            "task_send" => &["to"],
            "lsp_diagnostics" => &["filePath"],
            _ => return None,
        };
        let args: serde_json::Value = serde_json::from_str(&record.args_json).ok()?;
        let object = args.as_object()?;
        fields.iter().find_map(|field| {
            object
                .get(*field)?
                .as_str()
                .filter(|s| !s.is_empty())
                .map(String::from)
        })
    }

    fn legacy_detect_similar_run(records: &[ToolCallRecord]) -> Option<LoopGuardDetection> {
        let last = records.last()?;
        let count = records
            .iter()
            .rev()
            .take_while(|r| r.tool_name == last.tool_name)
            .count();
        if count < SIMILAR_RUN_THRESHOLD {
            return None;
        }
        let run = &records[records.len() - count..];
        let args: Vec<_> = run.iter().map(|r| r.args_json.clone()).collect();
        if args.iter().collect::<BTreeSet<_>>().len() == 1 {
            return None;
        }
        if let Some(targets) = run
            .iter()
            .map(legacy_target_identity)
            .collect::<Option<BTreeSet<_>>>()
            && targets.len() == run.len()
        {
            return None;
        }
        let similarity = legacy_mean_adjacent_similarity(&args);
        (similarity >= SIMILARITY_THRESHOLD).then(|| LoopGuardDetection::Similar {
            tool_name: last.tool_name.clone(),
            count,
            similarity,
            fingerprint: last.tool_name.clone(),
        })
    }

    fn legacy_detect_loop(
        records: &[ToolCallRecord],
        gate: &mut NoticeGate,
    ) -> Option<LoopGuardDetection> {
        let detections = [
            detect_identical_run(records),
            detect_cycle(records),
            legacy_detect_similar_run(records),
        ];
        let active = detections
            .iter()
            .flatten()
            .map(|d| (d.kind(), d.fingerprint().into()))
            .collect();
        gate.prune(&active);
        detections.into_iter().flatten().find(|d| gate.admit(d))
    }

    #[derive(Default)]
    struct LegacyTracker {
        calls: Vec<ToolCallRecord>,
    }

    impl LegacyTracker {
        fn record(&mut self, tool_name: &str, args: Option<&serde_json::Value>) {
            let args_json = crate::tracker::canonicalize_args(args);
            let record = ToolCallRecord {
                tool_name: tool_name.into(),
                signature: format!("{tool_name}\0{args_json}"),
                args_json,
                target_identity: None,
                prev_similarity_bits: None,
            };
            self.calls.push(record);
            if self.calls.len() > TRACK_WINDOW {
                self.calls.drain(..self.calls.len() - TRACK_WINDOW);
            }
        }
    }

    fn assert_detection_exact_eq(
        actual: &Option<LoopGuardDetection>,
        expected: &Option<LoopGuardDetection>,
        context: &str,
    ) {
        match (actual, expected) {
            (
                Some(LoopGuardDetection::Similar {
                    tool_name: a_tool,
                    count: a_count,
                    similarity: a_sim,
                    fingerprint: a_fp,
                }),
                Some(LoopGuardDetection::Similar {
                    tool_name: e_tool,
                    count: e_count,
                    similarity: e_sim,
                    fingerprint: e_fp,
                }),
            ) => {
                assert_eq!(a_tool, e_tool, "{context}");
                assert_eq!(a_count, e_count, "{context}");
                assert_eq!(a_fp, e_fp, "{context}");
                assert_eq!(a_sim.to_bits(), e_sim.to_bits(), "{context}");
            }
            _ => assert_eq!(actual, expected, "{context}"),
        }
    }

    #[test]
    fn parity_threshold_boundary_and_eviction() {
        let mut tracker = ToolCallTracker::default();
        let mut legacy_tracker = LegacyTracker::default();
        let mut gate = NoticeGate::default();
        let mut legacy_gate = NoticeGate::default();

        // Cross TRACK_WINDOW (64) eviction with pairs oscillating near the 0.85 threshold.
        for i in 0..160_usize {
            let args = if i % 19 == 0 {
                serde_json::json!({
                    "path": "src/processor.rs",
                    "oldText": format!("fn handle_alpha_{i}() {{ let x = {i}; }}"),
                    "newText": format!("fn handle_beta_{i}() {{ let y = {}; }}", i + 1),
                })
            } else {
                serde_json::json!({
                    "path": "src/processor.rs",
                    "oldText": format!("fn process_batch(state: &mut State) {{ step({i}); }}"),
                    "newText": format!("fn process_batch(state: &mut State) {{ step({}); }}", i + 1),
                })
            };
            tracker.record("edit", Some(&args));
            legacy_tracker.record("edit", Some(&args));

            let actual_sim = detect_similar_run(tracker.records());
            let expected_sim = legacy_detect_similar_run(&legacy_tracker.calls);
            assert_detection_exact_eq(
                &actual_sim,
                &expected_sim,
                &format!("detect_similar_run mismatch at step {i}"),
            );

            let actual_loop = detect_loop(tracker.records(), &mut gate);
            let expected_loop = legacy_detect_loop(&legacy_tracker.calls, &mut legacy_gate);
            assert_detection_exact_eq(
                &actual_loop,
                &expected_loop,
                &format!("detect_loop mismatch at step {i}"),
            );
        }
    }

    #[test]
    fn parity_after_reset_and_tool_switches() {
        let mut tracker = ToolCallTracker::default();
        let mut legacy_tracker = LegacyTracker::default();
        let mut gate = NoticeGate::default();
        let mut legacy_gate = NoticeGate::default();

        let sequence: Vec<Option<(&str, serde_json::Value)>> = vec![
            // Identical calls followed by a diverging similar call (exercises lazy last_bigrams).
            Some((
                "bash",
                serde_json::json!({"command": "cargo test --workspace --nocapture"}),
            )),
            Some((
                "bash",
                serde_json::json!({"command": "cargo test --workspace --nocapture"}),
            )),
            Some((
                "bash",
                serde_json::json!({"command": "cargo test --workspace --nocapture"}),
            )),
            Some((
                "bash",
                serde_json::json!({"command": "cargo test --workspace --nocapture --quiet"}),
            )),
            Some((
                "bash",
                serde_json::json!({"command": "cargo test --workspace --nocapture --list"}),
            )),
            Some((
                "bash",
                serde_json::json!({"command": "cargo test --workspace --nocapture --exact"}),
            )),
            // Switch tools to invalidate last_bigrams.
            Some((
                "edit",
                serde_json::json!({"path": "a.rs", "oldText": "aaa", "newText": "bbb"}),
            )),
            // Explicit reset mid-session.
            None,
            // New similar run after reset.
            Some((
                "bash",
                serde_json::json!({"command": "cargo clippy --all-targets -- -D warnings 1"}),
            )),
            Some((
                "bash",
                serde_json::json!({"command": "cargo clippy --all-targets -- -D warnings 2"}),
            )),
            Some((
                "bash",
                serde_json::json!({"command": "cargo clippy --all-targets -- -D warnings 3"}),
            )),
            Some((
                "bash",
                serde_json::json!({"command": "cargo clippy --all-targets -- -D warnings 4"}),
            )),
            Some((
                "bash",
                serde_json::json!({"command": "cargo clippy --all-targets -- -D warnings 5"}),
            )),
            Some((
                "bash",
                serde_json::json!({"command": "cargo clippy --all-targets -- -D warnings 6"}),
            )),
        ];

        for (step, item) in sequence.into_iter().enumerate() {
            match item {
                None => {
                    tracker.reset();
                    legacy_tracker.calls.clear();
                    gate.reset();
                    legacy_gate.reset();
                }
                Some((tool, args)) => {
                    tracker.record(tool, Some(&args));
                    legacy_tracker.record(tool, Some(&args));
                    assert_detection_exact_eq(
                        &detect_similar_run(tracker.records()),
                        &legacy_detect_similar_run(&legacy_tracker.calls),
                        &format!("reset/switch similar mismatch at step {step}"),
                    );
                    assert_detection_exact_eq(
                        &detect_loop(tracker.records(), &mut gate),
                        &legacy_detect_loop(&legacy_tracker.calls, &mut legacy_gate),
                        &format!("reset/switch loop mismatch at step {step}"),
                    );
                }
            }
        }
    }

    #[test]
    fn parity_target_identity_exemption_all_tools() {
        let cases: Vec<(&str, Vec<serde_json::Value>)> = vec![
            (
                "read",
                (0..6)
                    .map(|i| serde_json::json!({"path": format!("src/long_module_name_{i}.rs"), "limit": 200}))
                    .collect(),
            ),
            (
                "bash_output",
                (0..6)
                    .map(|i| serde_json::json!({"bash_id": format!("shell-session-{i}"), "tail": 100}))
                    .collect(),
            ),
            (
                "task_output",
                (0..6)
                    .map(|i| {
                        if i % 2 == 0 {
                            serde_json::json!({"task_id": format!("task-id-{i}"), "wait": true})
                        } else {
                            serde_json::json!({"task_id": "", "name": format!("task-name-{i}"), "wait": true})
                        }
                    })
                    .collect(),
            ),
            (
                "task_update",
                (0..6)
                    .map(|i| serde_json::json!({"task_id": format!("update-id-{i}"), "status": "running"}))
                    .collect(),
            ),
            (
                "task_send",
                (0..6)
                    .map(|i| serde_json::json!({"to": format!("agent-{i}"), "body": "please report progress"}))
                    .collect(),
            ),
            (
                "lsp_diagnostics",
                (0..6)
                    .map(|i| serde_json::json!({"filePath": format!("crates/app/src/file_{i}.rs")}))
                    .collect(),
            ),
            // Missing or empty target field disables exemption even on read.
            (
                "read",
                vec![
                    serde_json::json!({"path": "src/long_module_name_0.rs", "limit": 200}),
                    serde_json::json!({"path": "src/long_module_name_1.rs", "limit": 200}),
                    serde_json::json!({"path": "src/long_module_name_2.rs", "limit": 200}),
                    serde_json::json!({"path": "", "limit": 200}),
                    serde_json::json!({"path": "src/long_module_name_4.rs", "limit": 200}),
                    serde_json::json!({"path": "src/long_module_name_5.rs", "limit": 200}),
                ],
            ),
        ];

        for (case_idx, (tool, args_list)) in cases.into_iter().enumerate() {
            let mut tracker = ToolCallTracker::default();
            let mut legacy_tracker = LegacyTracker::default();
            for (step, args) in args_list.iter().enumerate() {
                tracker.record(tool, Some(args));
                legacy_tracker.record(tool, Some(args));
                assert_detection_exact_eq(
                    &detect_similar_run(tracker.records()),
                    &legacy_detect_similar_run(&legacy_tracker.calls),
                    &format!("target_identity case {case_idx} ({tool}) step {step}"),
                );
            }
        }
    }

    #[test]
    fn parity_unicode_and_edge_strings() {
        let samples = [
            "",
            "a",
            "ab",
            "😀",
            "😀😀",
            "😀a😀b",
            "한글 테스트 문자열 123",
            "한글 테스트 문자열 124",
            "{\"path\":\"src/αβγ.rs\",\"text\":\"🚀🔥✨\"}",
            "{\"path\":\"src/αβγ.rs\",\"text\":\"🚀🔥⚡\"}",
        ];
        for a in samples {
            for b in samples {
                let actual = crate::similarity::dice_similarity(
                    &crate::similarity::bigram_counts(a),
                    &crate::similarity::bigram_counts(b),
                );
                let expected =
                    legacy_dice_similarity(&legacy_bigram_counts(a), &legacy_bigram_counts(b));
                assert_eq!(actual.to_bits(), expected.to_bits(), "pair=({a:?}, {b:?})");
            }
        }
    }

    #[test]
    fn parity_mixed_session_with_cycles_identical_and_similar() {
        let mut tracker = ToolCallTracker::default();
        let mut legacy_tracker = LegacyTracker::default();
        let mut gate = NoticeGate::default();
        let mut legacy_gate = NoticeGate::default();

        for step in 0..200_usize {
            let (tool, args) = match step {
                0..=11 => ("read", serde_json::json!({"path": "same.rs"})),
                12..=29 => {
                    if step % 2 == 0 {
                        ("grep", serde_json::json!({"pattern": "foo"}))
                    } else {
                        ("bash", serde_json::json!({"command": "cargo check"}))
                    }
                }
                30..=120 => (
                    "edit",
                    serde_json::json!({
                        "path": "src/lib.rs",
                        "oldText": format!("let count = compute_total(items, {step});"),
                        "newText": format!("let count = compute_total(items, {});", step + 1),
                    }),
                ),
                121..=145 => (
                    "read",
                    serde_json::json!({
                        "path": format!("src/module_{step:03}.rs"),
                        "offset": 0,
                        "limit": 100,
                    }),
                ),
                _ => (
                    "read",
                    serde_json::json!({
                        "path": "src/paginated.rs",
                        "offset": step * 100,
                        "limit": 100,
                    }),
                ),
            };
            tracker.record(tool, Some(&args));
            legacy_tracker.record(tool, Some(&args));
            assert_detection_exact_eq(
                &detect_loop(tracker.records(), &mut gate),
                &legacy_detect_loop(&legacy_tracker.calls, &mut legacy_gate),
                &format!("mixed session mismatch at step {step}"),
            );
        }
    }

    fn make_bench_workload(
        tool_name: &'static str,
        count: usize,
        payload_bytes: usize,
        distinct_read_paths: bool,
    ) -> Vec<(&'static str, serde_json::Value)> {
        let padding =
            "let value = compute_step(state, cursor, limit);\n".repeat((payload_bytes / 48).max(1));
        (0..count)
            .map(|i| {
                let args = if distinct_read_paths {
                    serde_json::json!({
                        "path": format!("src/modules/service_handler_{i:04}.rs"),
                        "offset": 0,
                        "limit": 200,
                        "note": &padding[..padding.len().min(payload_bytes)],
                    })
                } else if tool_name == "bash" {
                    serde_json::json!({
                        "command": format!(
                            "cargo test -p example-crate --test integration_suite_{:03} -- --nocapture {}",
                            i % 97,
                            &padding[..padding.len().min(payload_bytes.saturating_sub(72))]
                        )
                    })
                } else {
                    let half = (payload_bytes / 2).max(16).min(padding.len());
                    serde_json::json!({
                        "path": "src/processor.rs",
                        "oldText": format!("{}// step {i}", &padding[..half]),
                        "newText": format!("{}// step {}", &padding[..half], i + 1),
                    })
                };
                (tool_name, args)
            })
            .collect()
    }

    #[test]
    #[ignore = "manual performance benchmark; run with --release -- --ignored --nocapture"]
    fn bench_loop_guard_similar_run() {
        let workloads = [
            ("normal_200x120B_bash", "bash", 200, 120, false),
            ("medium_500x1KB_edit", "edit", 500, 1024, false),
            ("large_1000x2KB_edit", "edit", 1000, 2048, false),
            ("huge_2000x2KB_edit", "edit", 2000, 2048, false),
            ("distinct_500x200B_read", "read", 500, 200, true),
        ];
        for (label, tool_name, count, payload_bytes, distinct_read_paths) in workloads {
            let calls = make_bench_workload(tool_name, count, payload_bytes, distinct_read_paths);

            let before_start = std::time::Instant::now();
            let mut legacy_tracker = LegacyTracker::default();
            let mut legacy_gate = NoticeGate::default();
            let mut before_detections = Vec::new();
            for (name, args) in &calls {
                legacy_tracker.record(name, Some(args));
                if let Some(d) = legacy_detect_loop(&legacy_tracker.calls, &mut legacy_gate) {
                    before_detections.push(d);
                }
            }
            let before_ms = before_start.elapsed().as_secs_f64() * 1000.0;

            let after_start = std::time::Instant::now();
            let mut tracker = ToolCallTracker::default();
            let mut gate = NoticeGate::default();
            let mut after_detections = Vec::new();
            for (name, args) in &calls {
                tracker.record(name, Some(args));
                if let Some(d) = detect_loop(tracker.records(), &mut gate) {
                    after_detections.push(d);
                }
            }
            let after_ms = after_start.elapsed().as_secs_f64() * 1000.0;

            assert_eq!(
                after_detections, before_detections,
                "parity mismatch on {label}"
            );
            println!(
                "{label}: before={before_ms:.2} ms after={after_ms:.2} ms speedup={:.1}x (detections={})",
                before_ms / after_ms,
                after_detections.len()
            );
        }
    }
}
