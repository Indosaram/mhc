use regex::Regex;
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, Default)]
pub struct SelectorFailure<'a> {
    pub retry_after_ms: Option<f64>,
    pub error_message: Option<&'a str>,
}

pub struct SelectorCooldowns {
    expires_at_by_selector: HashMap<String, f64>,
    wall_expires_at_by_selector: HashMap<String, f64>,
    stated_reset_at_by_selector: HashMap<String, f64>,
    now: Box<dyn Fn() -> f64 + Send + Sync>,
    random: Box<dyn Fn() -> f64 + Send + Sync>,
    wall_now: Box<dyn Fn() -> f64 + Send + Sync>,
    patterns: Vec<(Regex, f64)>,
}

impl SelectorCooldowns {
    pub fn new(
        now: impl Fn() -> f64 + Send + Sync + 'static,
        random: impl Fn() -> f64 + Send + Sync + 'static,
    ) -> Result<Self, regex::Error> {
        Self::with_wall_clock(now, random, || {
            jiff::Timestamp::now().as_millisecond() as f64
        })
    }

    pub fn with_wall_clock(
        now: impl Fn() -> f64 + Send + Sync + 'static,
        random: impl Fn() -> f64 + Send + Sync + 'static,
        wall_now: impl Fn() -> f64 + Send + Sync + 'static,
    ) -> Result<Self, regex::Error> {
        let patterns = [
            (r"usage[- ]limit|quota|insufficient_quota|billing|credits[-_ ]required|credits are required", 1_800_000.0),
            (r"rate[ -]?limit|429|too many requests", 30_000.0),
            (r"overloaded|capacity", 45_000.0),
            (r"5xx|\b5\d\d\b|server|internal error", 20_000.0),
            (r"timed? out|timeout|econnreset|econnrefused|etimedout|socket hang up|socket connection was closed|network.?error|connection.?error|connection.?refused|connection.?lost|other side closed|fetch failed|getaddrinfo|enotfound|eai_again|upstream.?connect|reset before headers|terminated|websocket.?closed|websocket.?error|ended without|stream ended before message_stop|stream ended before a terminal response event|http2 request did not get a response", 60_000.0),
        ].into_iter().map(|(pattern, duration)| Regex::new(pattern).map(|regex| (regex, duration))).collect::<Result<_, _>>()?;
        Ok(Self {
            expires_at_by_selector: HashMap::new(),
            wall_expires_at_by_selector: HashMap::new(),
            stated_reset_at_by_selector: HashMap::new(),
            now: Box::new(now),
            random: Box::new(random),
            wall_now: Box::new(wall_now),
            patterns,
        })
    }

    pub fn note(&mut self, base_selector: &str, failure: SelectorFailure<'_>) {
        let (duration, stated) = self.duration_for(failure);
        let wall_now = (self.wall_now)();
        self.expires_at_by_selector
            .insert(base_selector.to_owned(), (self.now)() + duration);
        self.wall_expires_at_by_selector
            .insert(base_selector.to_owned(), wall_now + duration);
        if stated {
            self.stated_reset_at_by_selector
                .insert(base_selector.to_owned(), wall_now + duration);
        } else {
            self.stated_reset_at_by_selector.remove(base_selector);
        }
    }

    pub fn is_suppressed(&mut self, base_selector: &str) -> bool {
        let Some(expires_at) = self.expires_at_by_selector.get(base_selector).copied() else {
            return false;
        };
        let wall_expires = self
            .wall_expires_at_by_selector
            .get(base_selector)
            .copied()
            .unwrap_or(f64::INFINITY);
        if (self.now)() < expires_at && (self.wall_now)() < wall_expires {
            return true;
        }
        self.clear(base_selector);
        false
    }

    /// When a live suppression ends, if the provider stated it; `None` for a guessed default or no suppression.
    pub fn stated_reset_at(&mut self, base_selector: &str) -> Option<f64> {
        if self.is_suppressed(base_selector) {
            self.stated_reset_at_by_selector.get(base_selector).copied()
        } else {
            None
        }
    }

    /// The injected-clock time the selector's cooldown lifts at, if one is recorded.
    pub fn expires_at(&self, base_selector: &str) -> Option<f64> {
        self.expires_at_by_selector.get(base_selector).copied()
    }

    pub fn wall_clock(&self) -> f64 {
        (self.wall_now)()
    }

    pub fn clear(&mut self, base_selector: &str) {
        self.expires_at_by_selector.remove(base_selector);
        self.wall_expires_at_by_selector.remove(base_selector);
        self.stated_reset_at_by_selector.remove(base_selector);
    }

    /// Clears `base_selector` and every rung of it (`base_selector:<thinking level>`), never another model.
    pub fn clear_model(&mut self, base_selector: &str) {
        let prefix = format!("{base_selector}:");
        let keys: Vec<String> = self
            .expires_at_by_selector
            .keys()
            .filter(|key| {
                key.as_str() == base_selector
                    || key.strip_prefix(&prefix).is_some_and(|suffix| {
                        maho_ai::types::ModelThinkingLevel::parse(suffix).is_some()
                    })
            })
            .cloned()
            .collect();
        for key in keys {
            self.clear(&key);
        }
    }

    pub fn clear_all(&mut self) {
        self.expires_at_by_selector.clear();
        self.wall_expires_at_by_selector.clear();
        self.stated_reset_at_by_selector.clear();
    }

    fn duration_for(&self, failure: SelectorFailure<'_>) -> (f64, bool) {
        if let Some(stated) = self.stated_duration_ms(failure) {
            return (stated, true);
        }
        (self.default_duration_ms(failure.error_message), false)
    }

    fn stated_duration_ms(&self, failure: SelectorFailure<'_>) -> Option<f64> {
        let reset_ms = failure
            .error_message
            .and_then(|text| {
                crate::credential_pool::reset_time::usage_limit_reset_ms(
                    text,
                    (self.wall_now)() as i64,
                )
            })
            .map_or(0.0, |ms| ms as f64);
        let retry_ms = failure
            .retry_after_ms
            .filter(|n| n.is_finite() && *n > 0.0)
            .unwrap_or(0.0);
        let hinted_ms = reset_ms.max(retry_ms);
        (hinted_ms > 0.0).then(|| {
            hinted_ms.min(crate::credential_pool::failover_consts::MAX_SLOT_BLOCK_MS as f64)
        })
    }

    fn default_duration_ms(&self, error_message: Option<&str>) -> f64 {
        let message = error_message.unwrap_or_default().to_lowercase();
        for (index, (pattern, duration)) in self.patterns.iter().enumerate() {
            if pattern.is_match(&message) {
                return duration
                    + if index == 2 {
                        ((self.random)().clamp(0.0, 1.0) * 30_000.0).round()
                    } else {
                        0.0
                    };
            }
        }
        300_000.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    };

    fn clock(jitter: f64) -> (Arc<AtomicU32>, SelectorCooldowns) {
        let time = Arc::new(AtomicU32::new(0));
        let read = Arc::clone(&time);
        let cooldowns = SelectorCooldowns::new(
            move || f64::from(read.load(Ordering::SeqCst)),
            move || jitter,
        )
        .unwrap();
        (time, cooldowns)
    }

    #[test]
    fn positive_retry_after_precedes_quota() {
        let (time, mut cooldowns) = clock(0.0);
        time.store(1_000, Ordering::SeqCst);
        cooldowns.note(
            "a/m",
            SelectorFailure {
                retry_after_ms: Some(5_000.0),
                error_message: Some("quota exceeded"),
            },
        );
        time.store(5_999, Ordering::SeqCst);
        assert!(cooldowns.is_suppressed("a/m"));
        time.store(6_000, Ordering::SeqCst);
        assert!(!cooldowns.is_suppressed("a/m"));
    }

    #[test]
    fn duration_classes_expire_at_their_boundaries() {
        for (message, duration) in [
            ("usage limit reached", 1_800_000),
            ("insufficient_quota", 1_800_000),
            ("Billing limit reached", 1_800_000),
            ("429 Usage credits are required for this model.", 1_800_000),
            ("429 credits_required", 1_800_000),
            ("rate limit exceeded", 30_000),
            ("HTTP 429", 30_000),
            ("Too Many Requests", 30_000),
            ("service overloaded", 45_000),
            ("capacity unavailable", 45_000),
            ("HTTP 503", 20_000),
            ("server error", 20_000),
            ("internal error", 20_000),
            ("Request timed out.", 60_000),
            ("fetch failed", 60_000),
            ("Network connection lost.", 60_000),
            ("getaddrinfo ENOTFOUND", 60_000),
            ("HTTP 500 internal error - request timed out", 20_000),
            ("Stream ended without finish_reason", 60_000),
            ("Anthropic stream ended before message_stop", 60_000),
            ("stream ended before a terminal response event", 60_000),
            ("http2 request did not get a response", 60_000),
            ("weird provider hiccup", 300_000),
            ("", 300_000),
        ] {
            let (time, mut cooldowns) = clock(0.0);
            cooldowns.note(
                "a/m",
                SelectorFailure {
                    error_message: Some(message),
                    ..Default::default()
                },
            );
            time.store(duration - 1, Ordering::SeqCst);
            assert!(cooldowns.is_suppressed("a/m"), "{message}");
            time.store(duration, Ordering::SeqCst);
            assert!(!cooldowns.is_suppressed("a/m"), "{message}");
        }
    }

    #[test]
    fn capacity_jitter_reaches_thirty_seconds() {
        let (time, mut cooldowns) = clock(1.0);
        cooldowns.note(
            "a/m",
            SelectorFailure {
                error_message: Some("capacity exhausted"),
                ..Default::default()
            },
        );
        time.store(74_999, Ordering::SeqCst);
        assert!(cooldowns.is_suppressed("a/m"));
        time.store(75_000, Ordering::SeqCst);
        assert!(!cooldowns.is_suppressed("a/m"));
    }

    #[test]
    fn expired_selectors_are_evicted() {
        let (time, mut cooldowns) = clock(0.0);
        cooldowns.note(
            "a/m",
            SelectorFailure {
                retry_after_ms: Some(100.0),
                ..Default::default()
            },
        );
        time.store(99, Ordering::SeqCst);
        assert!(cooldowns.is_suppressed("a/m"));
        time.store(100, Ordering::SeqCst);
        assert!(!cooldowns.is_suppressed("a/m"));
        assert!(!cooldowns.is_suppressed("a/m"));
    }

    #[test]
    fn clear_one_or_all_selectors() {
        let (_, mut cooldowns) = clock(0.0);
        for selector in ["a/m", "b/m"] {
            cooldowns.note(
                selector,
                SelectorFailure {
                    retry_after_ms: Some(100.0),
                    ..Default::default()
                },
            );
        }
        cooldowns.clear("a/m");
        assert!(!cooldowns.is_suppressed("a/m"));
        assert!(cooldowns.is_suppressed("b/m"));
        cooldowns.clear_all();
        assert!(!cooldowns.is_suppressed("b/m"));
    }
}
