use crate::{
    rule_condition::{compile_rule_condition, prefilter_pattern},
    scope::{has_reachable_scope, matches_path_globs, matches_scope},
    types::*,
};
use std::collections::BTreeMap;
pub struct TtsrMatchContext {
    pub source: TtsrStreamSource,
    pub stream_key: String,
    pub tool_name: Option<String>,
    pub file_paths: Option<Vec<String>>,
}
pub(crate) struct SourceMap<V> {
    text: BTreeMap<String, V>,
    thinking: BTreeMap<String, V>,
    tool: BTreeMap<String, V>,
}
impl<V> Default for SourceMap<V> {
    fn default() -> Self {
        Self {
            text: BTreeMap::new(),
            thinking: BTreeMap::new(),
            tool: BTreeMap::new(),
        }
    }
}
impl<V> SourceMap<V> {
    fn map(&self, source: TtsrStreamSource) -> &BTreeMap<String, V> {
        match source {
            TtsrStreamSource::Text => &self.text,
            TtsrStreamSource::Thinking => &self.thinking,
            TtsrStreamSource::Tool => &self.tool,
        }
    }
    fn map_mut(&mut self, source: TtsrStreamSource) -> &mut BTreeMap<String, V> {
        match source {
            TtsrStreamSource::Text => &mut self.text,
            TtsrStreamSource::Thinking => &mut self.thinking,
            TtsrStreamSource::Tool => &mut self.tool,
        }
    }
    pub(crate) fn contains_key(&self, source: TtsrStreamSource, key: &str) -> bool {
        self.map(source).contains_key(key)
    }
    pub(crate) fn get(&self, source: TtsrStreamSource, key: &str) -> Option<&V> {
        self.map(source).get(key)
    }
    pub(crate) fn get_mut(&mut self, source: TtsrStreamSource, key: &str) -> Option<&mut V> {
        self.map_mut(source).get_mut(key)
    }
    pub(crate) fn insert(&mut self, source: TtsrStreamSource, key: String, value: V) {
        self.map_mut(source).insert(key, value);
    }
    pub(crate) fn clear(&mut self) {
        self.text.clear();
        self.thinking.clear();
        self.tool.clear();
    }
    fn iter_labeled(&self) -> impl Iterator<Item = (String, &V)> {
        self.text
            .iter()
            .map(|(k, v)| (format!("text:{k}"), v))
            .chain(
                self.thinking
                    .iter()
                    .map(|(k, v)| (format!("thinking:{k}"), v)),
            )
            .chain(self.tool.iter().map(|(k, v)| (format!("tool:{k}"), v)))
    }
}
struct StreamBuffer {
    utf16: Vec<u16>,
    utf8: String,
    ascii_synced: bool,
    ascii_suffix_len: usize,
}
impl Default for StreamBuffer {
    fn default() -> Self {
        Self {
            utf16: Vec::new(),
            utf8: String::new(),
            ascii_synced: true,
            ascii_suffix_len: 0,
        }
    }
}
impl StreamBuffer {
    fn push_delta(&mut self, delta: &str, delta_utf16: Option<&[u16]>, cap: usize) {
        let delta_is_ascii = delta.is_ascii();
        if let Some(units) = delta_utf16 {
            self.utf16.extend_from_slice(units);
        } else if delta_is_ascii {
            self.utf16.extend(delta.bytes().map(u16::from));
        } else {
            self.utf16.extend(delta.encode_utf16());
        }
        let excess = self.utf16.len().saturating_sub(cap);
        if excess > 0 {
            self.utf16.drain(..excess);
        }
        if delta_is_ascii {
            self.ascii_suffix_len = self.ascii_suffix_len.saturating_add(delta.len());
            if self.ascii_synced {
                self.utf8.push_str(delta);
                if excess > 0 {
                    self.utf8.drain(..excess);
                }
            } else if self.ascii_suffix_len >= self.utf16.len() {
                self.utf8.clear();
                self.utf8.reserve(self.utf16.len());
                for &unit in &self.utf16 {
                    self.utf8.push(char::from(unit as u8));
                }
                self.ascii_synced = true;
            }
        } else {
            self.ascii_suffix_len = delta.bytes().rev().take_while(u8::is_ascii).count();
            if self.ascii_suffix_len >= self.utf16.len() {
                self.utf8.clear();
                self.utf8.reserve(self.utf16.len());
                for &unit in &self.utf16 {
                    self.utf8.push(char::from(unit as u8));
                }
                self.ascii_synced = true;
            } else {
                self.ascii_synced = false;
                self.utf8.clear();
            }
        }
    }
}
struct Prefilter {
    set: Option<regex::RegexSet>,
    pattern_to_rule: Vec<usize>,
    fallback_rules: Vec<usize>,
}
struct Entry {
    rule: TtsrRule,
    conditions: Vec<regress::Regex>,
    prefilter_patterns: Vec<Option<String>>,
    matching_globs: Vec<String>,
    matching_scope: TtsrScope,
}
pub type TtsrCompileCondition =
    std::sync::Arc<dyn Fn(&str) -> Option<regress::Regex> + Send + Sync>;
pub struct TtsrManager {
    settings: TtsrSettings,
    compile_condition: TtsrCompileCondition,
    is_default_compiler: bool,
    rules: Vec<Entry>,
    prefilter: Option<Prefilter>,
    injection_records: Vec<(String, u64)>,
    buffers: SourceMap<StreamBuffer>,
    max_condition_length: usize,
    message_count: u64,
    can_match_text: bool,
    can_match_thinking: bool,
}
impl TtsrManager {
    pub fn new(settings: TtsrSettings) -> Self {
        let mut manager = Self::with_compiler(
            settings,
            std::sync::Arc::new(|pattern| compile_rule_condition(pattern).regex),
        );
        manager.is_default_compiler = true;
        manager
    }
    pub fn with_compiler(settings: TtsrSettings, compile_condition: TtsrCompileCondition) -> Self {
        Self {
            settings,
            compile_condition,
            is_default_compiler: false,
            rules: vec![],
            prefilter: None,
            injection_records: vec![],
            buffers: SourceMap::default(),
            max_condition_length: 0,
            message_count: 0,
            can_match_text: false,
            can_match_thinking: false,
        }
    }
    pub fn add_rule(&mut self, rule: TtsrRule) -> bool {
        if !self.settings.enabled
            || self.settings.disabled_rules.contains(&rule.name)
            || self.rules.iter().any(|entry| entry.rule.name == rule.name)
        {
            return false;
        }
        let mut conditions = Vec::new();
        let mut prefilter_patterns = Vec::new();
        for pattern in &rule.condition {
            if let Some(regex) = (self.compile_condition)(pattern) {
                conditions.push(regex);
                let pf = if self.is_default_compiler {
                    prefilter_pattern(pattern)
                } else {
                    None
                };
                prefilter_patterns.push(pf);
                self.max_condition_length = self
                    .max_condition_length
                    .max(pattern.encode_utf16().count());
            } else {
                maho_ext_api::diagnostic(&format!(
                    "TTSR condition has invalid regex pattern, skipping condition {{ ruleName: {:?}, pattern: {:?} }}",
                    rule.name, pattern
                ));
            }
        }
        if conditions.is_empty() {
            maho_ext_api::diagnostic(&format!(
                "TTSR rule has no valid condition, skipping rule {{ ruleName: {:?} }}",
                rule.name
            ));
            return false;
        }
        if !has_reachable_scope(&rule.scope) {
            maho_ext_api::diagnostic(&format!(
                "TTSR scope excludes all streams, skipping rule {{ ruleName: {:?} }}",
                rule.name
            ));
            return false;
        }
        let matching_globs=rule.globs.as_deref().unwrap_or(&[]).iter().filter(|glob|match crate::scope::glob_compilation_error(glob) { None=>true,Some(error)=>{ maho_ext_api::diagnostic(&format!("TTSR glob pattern is invalid, skipping glob {{ ruleName: {:?}, pattern: {:?}, error: {:?} }}",rule.name,glob,error)); false } }).cloned().collect();
        let mut matching_scope = rule.scope.clone();
        for tool in &mut matching_scope.tool_scopes {
            if let Some(glob) = tool.path_glob.as_ref()
                && let Some(error) = crate::scope::glob_compilation_error(glob)
            {
                maho_ext_api::diagnostic(&format!(
                    "TTSR glob pattern is invalid, skipping glob {{ ruleName: {:?}, pattern: {:?}, error: {:?} }}",
                    rule.name, glob, error
                ));
                tool.path_glob = None;
            }
        }
        self.can_match_text |= rule.scope.allow_text;
        self.can_match_thinking |= rule.scope.allow_thinking;
        self.rules.push(Entry {
            rule,
            conditions,
            prefilter_patterns,
            matching_globs,
            matching_scope,
        });
        self.prefilter = None;
        true
    }
    fn rebuild_prefilter(&mut self) {
        let mut candidate_patterns: Vec<String> = Vec::new();
        let mut candidate_rule_indices: Vec<usize> = Vec::new();
        let mut fallback_rules: Vec<usize> = Vec::new();
        for (rule_idx, entry) in self.rules.iter().enumerate() {
            if !self.is_default_compiler || entry.prefilter_patterns.iter().any(Option::is_none) {
                fallback_rules.push(rule_idx);
                continue;
            }
            for pat in entry.prefilter_patterns.iter().flatten() {
                candidate_patterns.push(pat.clone());
                candidate_rule_indices.push(rule_idx);
            }
        }
        if candidate_patterns.is_empty() {
            self.prefilter = Some(Prefilter {
                set: None,
                pattern_to_rule: Vec::new(),
                fallback_rules,
            });
            return;
        }
        if let Ok(set) = regex::RegexSet::new(&candidate_patterns) {
            self.prefilter = Some(Prefilter {
                set: Some(set),
                pattern_to_rule: candidate_rule_indices,
                fallback_rules,
            });
            return;
        }
        let mut valid_patterns: Vec<String> = Vec::new();
        let mut valid_rule_indices: Vec<usize> = Vec::new();
        let mut idx = 0;
        while idx < candidate_patterns.len() {
            let rule_idx = candidate_rule_indices[idx];
            let start = idx;
            while idx < candidate_patterns.len() && candidate_rule_indices[idx] == rule_idx {
                idx += 1;
            }
            let all_ok = candidate_patterns[start..idx]
                .iter()
                .all(|pat| regex::Regex::new(pat).is_ok());
            if all_ok {
                for pat in &candidate_patterns[start..idx] {
                    valid_patterns.push(pat.clone());
                    valid_rule_indices.push(rule_idx);
                }
            } else {
                fallback_rules.push(rule_idx);
            }
        }
        fallback_rules.sort_unstable();
        fallback_rules.dedup();
        let set = if valid_patterns.is_empty() {
            None
        } else {
            match regex::RegexSet::new(&valid_patterns) {
                Ok(set) => Some(set),
                Err(_) => {
                    fallback_rules.extend(valid_rule_indices.iter().copied());
                    fallback_rules.sort_unstable();
                    fallback_rules.dedup();
                    valid_rule_indices.clear();
                    None
                }
            }
        };
        self.prefilter = Some(Prefilter {
            set,
            pattern_to_rule: valid_rule_indices,
            fallback_rules,
        });
    }
    fn matches_entry(
        &self,
        entry: &Entry,
        utf16: &[u16],
        source: TtsrStreamSource,
        tool_name: Option<&str>,
        file_paths: Option<&[String]>,
    ) -> bool {
        let eligible = self
            .injection_records
            .iter()
            .find(|(name, _)| name == &entry.rule.name)
            .is_none_or(|(_, last)| {
                self.settings.repeat_mode != RepeatMode::Once
                    && self.message_count.saturating_sub(*last) >= self.settings.repeat_gap
            });
        eligible
            && matches_scope(&entry.matching_scope, source, tool_name, file_paths)
            && matches_path_globs(&entry.matching_globs, file_paths)
            && entry
                .conditions
                .iter()
                .any(|condition| condition.find_from_ucs2(utf16, 0).next().is_some())
    }
    pub fn check_delta(&mut self, delta: &str, context: &TtsrMatchContext) -> Vec<TtsrRule> {
        self.check_delta_with_units(
            delta,
            None,
            context.source,
            &context.stream_key,
            context.tool_name.as_deref(),
            context.file_paths.as_deref(),
        )
    }
    pub(crate) fn check_delta_with_units(
        &mut self,
        delta: &str,
        delta_utf16: Option<&[u16]>,
        source: TtsrStreamSource,
        stream_key: &str,
        tool_name: Option<&str>,
        file_paths: Option<&[String]>,
    ) -> Vec<TtsrRule> {
        if (source == TtsrStreamSource::Text && !self.can_match_text)
            || (source == TtsrStreamSource::Thinking && !self.can_match_thinking)
        {
            return vec![];
        }
        let cap = 1024.max(self.max_condition_length.saturating_mul(4));
        if let Some(buffer) = self.buffers.get_mut(source, stream_key) {
            buffer.push_delta(delta, delta_utf16, cap);
        } else {
            let mut buffer = StreamBuffer::default();
            buffer.push_delta(delta, delta_utf16, cap);
            self.buffers.insert(source, stream_key.to_owned(), buffer);
        }
        if !self.settings.enabled || self.rules.is_empty() {
            return vec![];
        }
        // PERF-DIVERGENCE(senpi ttsr manager.ts): upstream tests every eligible rule's JS RegExp
        // against the rolling tail string on every delta; this port prefilters ASCII tail windows
        // with a single lazy `regex::RegexSet` DFA pass over a synced UTF-8 mirror and confirms
        // every candidate (plus JS-only fallback rules and non-ASCII buffers) with `regress` on
        // the UTF-16 tail buffer, while indexing per-source maps without per-delta key `format!`.
        // Match results, ordering, scope/glob filtering, and UCS-2 semantics are identical.
        if self.prefilter.is_none() {
            self.rebuild_prefilter();
        }
        let Some(buffer) = self.buffers.get(source, stream_key) else {
            return vec![];
        };
        if buffer.ascii_synced
            && let Some(prefilter) = self.prefilter.as_ref()
            && let Some(set) = prefilter.set.as_ref()
        {
            let set_matches = set.matches(&buffer.utf8);
            if prefilter.fallback_rules.is_empty() {
                if !set_matches.matched_any() {
                    return vec![];
                }
                let mut matched = Vec::new();
                let mut last_rule: Option<usize> = None;
                for pat_idx in set_matches.iter() {
                    let rule_idx = prefilter.pattern_to_rule[pat_idx];
                    if last_rule == Some(rule_idx) {
                        continue;
                    }
                    last_rule = Some(rule_idx);
                    if let Some(entry) = self.rules.get(rule_idx)
                        && self.matches_entry(entry, &buffer.utf16, source, tool_name, file_paths)
                    {
                        matched.push(entry.rule.clone());
                    }
                }
                return matched;
            }
            let mut matched = Vec::new();
            let mut set_iter = set_matches
                .iter()
                .map(|pat_idx| prefilter.pattern_to_rule[pat_idx])
                .peekable();
            let mut fb_iter = prefilter.fallback_rules.iter().copied().peekable();
            let mut last_rule: Option<usize> = None;
            loop {
                let next_idx = match (set_iter.peek().copied(), fb_iter.peek().copied()) {
                    (Some(a), Some(b)) => {
                        if a <= b {
                            set_iter.next();
                            a
                        } else {
                            fb_iter.next();
                            b
                        }
                    }
                    (Some(a), None) => {
                        set_iter.next();
                        a
                    }
                    (None, Some(b)) => {
                        fb_iter.next();
                        b
                    }
                    (None, None) => break,
                };
                if last_rule == Some(next_idx) {
                    continue;
                }
                last_rule = Some(next_idx);
                if let Some(entry) = self.rules.get(next_idx)
                    && self.matches_entry(entry, &buffer.utf16, source, tool_name, file_paths)
                {
                    matched.push(entry.rule.clone());
                }
            }
            return matched;
        }
        self.rules
            .iter()
            .filter(|entry| self.matches_entry(entry, &buffer.utf16, source, tool_name, file_paths))
            .map(|entry| entry.rule.clone())
            .collect()
    }
    pub fn stream_buffer_lengths(&self) -> BTreeMap<String, usize> {
        self.buffers
            .iter_labeled()
            .map(|(key, value)| (key, value.utf16.len()))
            .collect()
    }
    fn record(&mut self, name: &str, at: u64) {
        if let Some((_, last)) = self
            .injection_records
            .iter_mut()
            .find(|(key, _)| key == name)
        {
            *last = at;
        } else {
            self.injection_records.push((name.into(), at));
        }
    }
    pub fn mark_injected(&mut self, rules: &[TtsrRule]) {
        for rule in rules {
            self.mark_injected_by_names(std::slice::from_ref(&rule.name));
        }
    }
    pub fn mark_injected_by_names(&mut self, names: &[String]) {
        for name in names {
            let name = maho_ai::utils::js::trim(name);
            if !name.is_empty() {
                self.record(name, self.message_count);
            }
        }
    }
    pub fn injected_rule_names(&self) -> Vec<String> {
        self.injection_records
            .iter()
            .map(|(name, _)| name.clone())
            .collect()
    }
    pub fn restore_injected(&mut self, names: &[String]) {
        for name in names {
            self.record(name, 0);
        }
    }
    pub fn reset_buffers(&mut self) {
        self.buffers.clear();
    }
    pub fn has_rules(&self) -> bool {
        self.settings.enabled && !self.rules.is_empty()
    }
    pub fn rules(&self) -> Vec<TtsrRule> {
        self.rules.iter().map(|entry| entry.rule.clone()).collect()
    }
    pub fn increment_message_count(&mut self) {
        self.message_count += 1;
    }
    pub fn message_count(&self) -> u64 {
        self.message_count
    }
    pub fn settings(&self) -> &TtsrSettings {
        &self.settings
    }
}
#[cfg(test)]
#[path = "manager_parity_tests.rs"]
mod parity_tests;
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn truncated_stream_tail_matches_surrogate_code_unit_without_replacement() {
        let mut manager = TtsrManager::new(Default::default());
        assert!(manager.add_rule(rule("surrogate", r"^\uDE00")));
        assert_eq!(
            manager.check_delta(&format!("😀{}", "x".repeat(1023)), &context("a"))[0].name,
            "surrogate"
        );
        assert_eq!(manager.stream_buffer_lengths()["text:a"], 1024);
    }
    fn rule(name: &str, condition: &str) -> TtsrRule {
        TtsrRule {
            name: name.into(),
            path: None,
            content: String::new(),
            description: None,
            globs: None,
            condition: vec![condition.into()],
            scope: crate::scope::parse_scope(&[]),
            interrupt_mode: TtsrInterruptMode::Always,
            source: RuleSource::Project,
        }
    }
    fn context(key: &str) -> TtsrMatchContext {
        TtsrMatchContext {
            source: TtsrStreamSource::Text,
            stream_key: key.into(),
            tool_name: None,
            file_paths: None,
        }
    }
    #[test]
    fn delta_matches_across_chunks_and_preserves_rule_order() {
        let mut manager = TtsrManager::new(TtsrSettings::default());
        manager.add_rule(rule("second", "needle"));
        manager.add_rule(rule("first", "needle"));
        assert!(manager.check_delta("nee", &context("a")).is_empty());
        let names = manager
            .check_delta("dle", &context("a"))
            .into_iter()
            .map(|rule| rule.name)
            .collect::<Vec<_>>();
        assert_eq!(names, ["second", "first"]);
    }
    #[test]
    fn streams_are_isolated() {
        let mut manager = TtsrManager::new(TtsrSettings::default());
        manager.add_rule(rule("test", "needle"));
        manager.check_delta("nee", &context("a"));
        let result = manager.check_delta("dle", &context("b"));
        assert!(result.is_empty());
    }
    #[test]
    fn once_injection_suppresses_future_matches() {
        let mut manager = TtsrManager::new(TtsrSettings::default());
        manager.add_rule(rule("test", "x"));
        manager.mark_injected_by_names(&["test".into()]);
        manager.increment_message_count();
        let result = manager.check_delta("x", &context("a"));
        assert!(result.is_empty());
    }
    #[test]
    fn repeat_gap_uses_message_count() {
        let mut manager = TtsrManager::new(TtsrSettings {
            repeat_mode: RepeatMode::AfterGap,
            repeat_gap: 2,
            ..Default::default()
        });
        manager.add_rule(rule("test", "x"));
        manager.mark_injected_by_names(&["test".into()]);
        manager.increment_message_count();
        assert!(manager.check_delta("x", &context("a")).is_empty());
        manager.increment_message_count();
        let result = manager.check_delta("x", &context("a"));
        assert_eq!(result.len(), 1);
    }
    #[test]
    fn buffers_are_bounded_and_reset() {
        let mut manager = TtsrManager::new(TtsrSettings::default());
        manager.add_rule(rule("test", "x"));
        manager.check_delta(&"x".repeat(10000), &context("a"));
        assert_eq!(manager.stream_buffer_lengths()["text:a"], 1024);
        manager.reset_buffers();
        assert!(manager.stream_buffer_lengths().is_empty());
    }
    #[test]
    fn invalid_and_disabled_rules_are_not_added() {
        let mut manager = TtsrManager::new(TtsrSettings {
            disabled_rules: vec!["disabled".into()],
            ..Default::default()
        });
        assert!(!manager.add_rule(rule("disabled", "x")));
        assert!(!manager.add_rule(rule("invalid", "(")));
        assert!(!manager.has_rules());
    }
    #[test]
    fn restore_preserves_injection_name_order_and_empty_names() {
        let mut manager = TtsrManager::new(TtsrSettings::default());
        manager.restore_injected(&["b".into(), "".into(), "a".into()]);
        manager.mark_injected_by_names(&["b".into()]);
        assert_eq!(manager.injected_rule_names(), ["b", "", "a"]);
    }
    #[test]
    fn injected_compiler_controls_admission_and_matching() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let capture = seen.clone();
        let mut manager = TtsrManager::with_compiler(
            TtsrSettings::default(),
            std::sync::Arc::new(move |pattern| {
                capture.lock().unwrap().push(pattern.to_owned());
                if pattern == "reject" {
                    None
                } else {
                    Some(regress::Regex::new("replacement").unwrap())
                }
            }),
        );
        assert!(!manager.add_rule(rule("rejected", "reject")));
        assert!(manager.add_rule(rule("accepted", "original")));
        assert!(manager.check_delta("original", &context("a")).is_empty());
        assert_eq!(
            manager.check_delta("replacement", &context("b"))[0].name,
            "accepted"
        );
        assert_eq!(*seen.lock().unwrap(), ["reject", "original"]);
    }
    #[test]
    fn injected_rule_names_trim_ecmascript_bom() {
        let mut manager = TtsrManager::new(Default::default());
        manager.mark_injected_by_names(&["\u{feff}test\u{feff}".into()]);
        assert_eq!(manager.injected_rule_names(), ["test"]);
    }
    #[test]
    fn invalid_glob_compilation_does_not_mutate_public_rule() {
        let mut original = rule("test", "x");
        original.globs = Some(vec!["".into()]);
        original.scope = TtsrScope {
            allow_text: false,
            allow_thinking: false,
            tool_scopes: vec![TtsrToolScope {
                tool_name: "edit".into(),
                path_glob: Some("".into()),
            }],
        };
        let mut manager = TtsrManager::new(Default::default());
        assert!(manager.add_rule(original.clone()));
        assert_eq!(manager.rules(), [original.clone()]);
        let context = TtsrMatchContext {
            source: TtsrStreamSource::Tool,
            stream_key: "edit".into(),
            tool_name: Some("edit".into()),
            file_paths: None,
        };
        assert_eq!(manager.check_delta("x", &context), [original]);
    }
    #[test]
    fn unclosed_class_is_a_valid_literal_path_constraint() {
        let mut original = rule("literal", "x");
        original.globs = Some(vec!["[".into()]);
        let mut manager = TtsrManager::new(Default::default());
        assert!(manager.add_rule(original.clone()));
        assert!(
            manager
                .check_delta("x", &context("missing-path"))
                .is_empty()
        );
        let mut matched = context("literal-path");
        matched.file_paths = Some(vec!["src/[".into()]);
        assert_eq!(manager.check_delta("x", &matched), [original]);
    }
    fn naive_manager(settings: TtsrSettings) -> TtsrManager {
        TtsrManager::with_compiler(
            settings,
            std::sync::Arc::new(|pattern| compile_rule_condition(pattern).regex),
        )
    }
    #[test]
    fn prefilter_100_rules_100kb_small_chunks_streaming() {
        let mut fast = TtsrManager::new(TtsrSettings::default());
        for i in 0..100 {
            let mut r = rule(
                &format!("rule-{i:03}"),
                &format!(r"(?i)sentinel_{i:03}_[a-z]+\d+"),
            );
            r.interrupt_mode = if i % 2 == 0 {
                TtsrInterruptMode::Always
            } else {
                TtsrInterruptMode::Never
            };
            assert!(fast.add_rule(r));
        }
        let mut payload = String::with_capacity(102_400);
        let mut expected_rules = std::collections::BTreeSet::new();
        let mut idx = 0usize;
        while payload.len() < 100_000 {
            payload.push_str("the quick brown fox jumps over the lazy dog 0123456789 ");
            if idx % 20 == 17 {
                let target = (idx / 20) % 100;
                payload.push_str(&format!("SENTINEL_{target:03}_abc42 "));
                expected_rules.insert(format!("rule-{target:03}"));
            }
            idx += 1;
        }
        let ctx = context("stream-100kb");
        let bytes = payload.as_bytes();
        let mut pos = 0;
        let mut step = 1;
        let mut seen_rules = std::collections::BTreeSet::new();
        while pos < bytes.len() {
            let len = step.min(bytes.len() - pos);
            let chunk = std::str::from_utf8(&bytes[pos..pos + len]).unwrap();
            let got = fast.check_delta(chunk, &ctx);
            for matched in &got {
                seen_rules.insert(matched.name.clone());
            }
            if !got.is_empty() {
                fast.mark_injected(&got);
            }
            pos += len;
            step = (step % 4) + 1;
        }
        assert_eq!(seen_rules, expected_rules);
        assert!(!expected_rules.is_empty());
        let pf = fast.prefilter.as_ref().unwrap();
        assert!(pf.set.is_some());
        assert!(pf.fallback_rules.is_empty());
    }
    #[test]
    fn prefilter_exact_hit_for_hit_parity_vs_naive_regress() {
        let mut fast = TtsrManager::new(TtsrSettings::default());
        let mut naive = naive_manager(TtsrSettings::default());
        for i in 0..20 {
            let mut r = rule(
                &format!("rule-{i:02}"),
                &format!(r"(?i)needle_{i:02}_[a-z]+\d+"),
            );
            r.interrupt_mode = if i % 2 == 0 {
                TtsrInterruptMode::Always
            } else {
                TtsrInterruptMode::Never
            };
            assert!(fast.add_rule(r.clone()));
            assert!(naive.add_rule(r));
        }
        let mut payload = String::with_capacity(4_096);
        let mut idx = 0usize;
        while payload.len() < 4_000 {
            payload.push_str("the quick brown fox jumps over the lazy dog 0123456789 ");
            if idx % 5 == 2 {
                let target = (idx / 5) % 20;
                payload.push_str(&format!("NEEDLE_{target:02}_xyz9 "));
            }
            idx += 1;
        }
        let ctx = context("parity-4kb");
        let bytes = payload.as_bytes();
        let mut pos = 0;
        let mut step = 1;
        let mut total_hits = 0usize;
        while pos < bytes.len() {
            let len = step.min(bytes.len() - pos);
            let chunk = std::str::from_utf8(&bytes[pos..pos + len]).unwrap();
            let got = fast.check_delta(chunk, &ctx);
            let expected = naive.check_delta(chunk, &ctx);
            assert_eq!(got, expected, "parity mismatch at byte offset {pos}");
            total_hits += got.len();
            pos += len;
            step = (step % 4) + 1;
        }
        assert!(total_hits > 0);
    }
    #[test]
    fn mixed_js_only_and_standard_rules_preserve_exact_order_and_parity() {
        let mut fast = TtsrManager::new(TtsrSettings::default());
        let mut naive = naive_manager(TtsrSettings::default());
        let specs: Vec<(&str, Vec<&str>, TtsrInterruptMode)> = vec![
            (
                "std-first",
                vec![r"(?i)alpha\d+"],
                TtsrInterruptMode::Always,
            ),
            (
                "js-lookahead",
                vec![r"foo(?=bar)"],
                TtsrInterruptMode::Never,
            ),
            (
                "js-lookbehind",
                vec![r"(?<=pre_)hit"],
                TtsrInterruptMode::Always,
            ),
            (
                "js-backref",
                vec![r"([a-z]{3})-\1"],
                TtsrInterruptMode::Never,
            ),
            (
                "js-identity-esc",
                vec![r"\qmark"],
                TtsrInterruptMode::Always,
            ),
            (
                "js-multiline-cr",
                vec![r"(?m)^crline$"],
                TtsrInterruptMode::Never,
            ),
            (
                "js-charclass-setop",
                vec![r"[a-z&&b]"],
                TtsrInterruptMode::Always,
            ),
            (
                "js-lone-surrogate",
                vec![r"\uDE00"],
                TtsrInterruptMode::Always,
            ),
            (
                "mixed-multi-cond",
                vec![r"plain_ok", r"x(?!y)z"],
                TtsrInterruptMode::Never,
            ),
            (
                "std-last",
                vec![r"(?s)start.*end"],
                TtsrInterruptMode::Always,
            ),
        ];
        for (name, conds, mode) in specs {
            let mut r = rule(name, conds[0]);
            r.condition = conds.into_iter().map(str::to_owned).collect();
            r.interrupt_mode = mode;
            assert!(fast.add_rule(r.clone()));
            assert!(naive.add_rule(r));
        }
        let stream = "ALPHA7 foobar pre_hit abc-abc qmark a\rcrline\rb a start\nend xaz";
        let ctx = context("mixed");
        for ch in stream.as_bytes().chunks(3) {
            let delta = std::str::from_utf8(ch).unwrap();
            let got = fast.check_delta(delta, &ctx);
            let expected = naive.check_delta(delta, &ctx);
            assert_eq!(got, expected, "mismatch on chunk {delta:?}");
        }
        let pf = fast.prefilter.as_ref().unwrap();
        assert!(pf.set.is_some());
        assert_eq!(pf.fallback_rules, vec![1, 2, 3, 4, 5, 6, 7, 8]);
    }
    #[test]
    fn non_ascii_cjk_emoji_and_surrogate_trim_match_naive_and_recover_to_ascii() {
        let mut fast = TtsrManager::new(TtsrSettings::default());
        let mut naive = naive_manager(TtsrSettings::default());
        for (name, cond) in [
            ("cjk", "日本語テスト"),
            ("emoji", "🚀🔥"),
            ("surrogate-head", r"^\uDE00"),
            ("ascii-after", r"(?i)recovered_needle"),
        ] {
            let r = rule(name, cond);
            assert!(fast.add_rule(r.clone()));
            assert!(naive.add_rule(r));
        }
        let ctx = context("unicode");
        let chunks = ["prefix ", "日本", "語テ", "スト ", "🚀", "🔥 ", "😀"];
        for chunk in chunks {
            assert_eq!(
                fast.check_delta(chunk, &ctx),
                naive.check_delta(chunk, &ctx)
            );
        }
        // Push enough ASCII so 😀 straddles the 1024 UTF-16 cap boundary, leaving lone \uDE00 at index 0.
        let pad_to_surrogate = "x".repeat(1023);
        assert_eq!(
            fast.check_delta(&pad_to_surrogate, &ctx),
            naive.check_delta(&pad_to_surrogate, &ctx)
        );
        // Push more ASCII so the lone surrogate drains out completely and buffer recovers to ASCII-synced mode.
        let recovery = format!("{}RECOVERED_NEEDLE", "y".repeat(32));
        for chunk in recovery.as_bytes().chunks(3) {
            let delta = std::str::from_utf8(chunk).unwrap();
            assert_eq!(
                fast.check_delta(delta, &ctx),
                naive.check_delta(delta, &ctx)
            );
        }
        let buf = fast.buffers.get(TtsrStreamSource::Text, "unicode").unwrap();
        assert!(buf.ascii_synced);
        assert_eq!(buf.utf8.len(), buf.utf16.len());
    }
    #[test]
    fn scope_glob_and_repeat_mode_parity_under_prefilter() {
        let settings = TtsrSettings {
            repeat_mode: RepeatMode::AfterGap,
            repeat_gap: 2,
            ..Default::default()
        };
        let mut fast = TtsrManager::new(settings.clone());
        let mut naive = naive_manager(settings);
        let mut r_tool = rule("tool-ts", "danger_call");
        r_tool.scope = crate::scope::parse_scope(&["tool:edit(*.ts)".into()]);
        let mut r_glob = rule("glob-rs", "danger_call");
        r_glob.globs = Some(vec!["*.rs".into()]);
        let mut r_think = rule("think-only", "danger_call");
        r_think.scope = crate::scope::parse_scope(&["thinking".into()]);
        for r in [r_tool, r_glob, r_think] {
            assert!(fast.add_rule(r.clone()));
            assert!(naive.add_rule(r));
        }
        let contexts = [
            TtsrMatchContext {
                source: TtsrStreamSource::Tool,
                stream_key: "t1".into(),
                tool_name: Some("edit".into()),
                file_paths: Some(vec!["src/app.ts".into()]),
            },
            TtsrMatchContext {
                source: TtsrStreamSource::Text,
                stream_key: "x1".into(),
                tool_name: None,
                file_paths: Some(vec!["src/lib.rs".into()]),
            },
            TtsrMatchContext {
                source: TtsrStreamSource::Thinking,
                stream_key: "th1".into(),
                tool_name: None,
                file_paths: None,
            },
        ];
        for c in &contexts {
            for chunk in ["dan", "ger_", "call"] {
                let g = fast.check_delta(chunk, c);
                let e = naive.check_delta(chunk, c);
                assert_eq!(g, e);
                if !g.is_empty() {
                    fast.mark_injected(&g);
                    naive.mark_injected(&e);
                }
            }
        }
        fast.increment_message_count();
        naive.increment_message_count();
        assert_eq!(
            fast.check_delta("danger_call", &contexts[0]),
            naive.check_delta("danger_call", &contexts[0])
        );
        fast.increment_message_count();
        naive.increment_message_count();
        assert_eq!(
            fast.check_delta("danger_call", &contexts[0]),
            naive.check_delta("danger_call", &contexts[0])
        );
    }
}
