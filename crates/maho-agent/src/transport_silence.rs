//! Port of senpi packages/agent/src/transport-silence.ts.
//!
//! Transport-silence bound for one provider request (senpi#4608).
//!
//! Routes that keep a thinking request alive (Anthropic `ping` events, OpenAI SSE comments, Codex SSE) do not go a
//! minute without bytes, so a request that receives none for the bound is dead and ends with a retryable stall. Every
//! route, enforced or not, reports a visible wait once bytes have stopped for [`TRANSPORT_SILENCE_NOTICE_MS`], and
//! clears it with the next byte or the end of the request.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use maho_ai::types::Model;
use maho_ai::utils::abort::AbortReason;
use maho_ai::wasm_rt::MonotonicInstant;
use tokio::sync::Notify;

pub const TRANSPORT_SILENCE_NOTICE_MS: u64 = 15_000;

/// The `name` a [`StreamTransportSilentError`] carries as an abort-signal reason.
pub const STREAM_TRANSPORT_SILENT_ERROR_NAME: &str = "StreamTransportSilentError";

/// `StreamTransportSilentError`. The wording keeps "timed out" so the retryable-error classifier treats it like the
/// other stream bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "Provider transport went silent and timed out after {timeout_ms}ms (raise transportSilenceTimeoutMs: retry.provider.transportSilenceTimeoutMs in senpi settings; 0 disables)"
)]
pub struct StreamTransportSilentError {
    pub timeout_ms: u64,
}

impl StreamTransportSilentError {
    /// The reason the request controller is aborted with when the bound expires.
    pub fn into_abort_reason(self) -> AbortReason {
        AbortReason::new(STREAM_TRANSPORT_SILENT_ERROR_NAME, self.to_string())
    }
}

/// `silent_since` is when the last byte arrived while the wait is shown, and `None` once it clears.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransportSilenceStatus {
    pub silent_since: Option<i64>,
}

pub type OnTransportSilence = Arc<dyn Fn(TransportSilenceStatus) + Send + Sync>;
pub type OnTransportSilenceExpire = Arc<dyn Fn(StreamTransportSilentError) + Send + Sync>;

/// Port of packages/ai/src/utils/transport-keep-alive-routes.ts `sendsTransportKeepAlives`.
///
/// Routes whose servers send bytes while the model is still thinking: Anthropic `ping` events, OpenAI SSE comments,
/// Codex SSE. On these, a connection that delivers nothing at all is dead, so the transport-silence bound may end the
/// attempt early (senpi#4608). An OpenAI-compatible gateway on another host may be legitimately silent before its
/// first token, so it keeps only the long stream-start bound.
pub fn sends_transport_keep_alives(model: &Model) -> bool {
    match model.api.as_str() {
        "anthropic-messages" | "openai-codex-responses" => true,
        "openai-responses" | "openai-completions" => is_native_openai_host(&model.base_url),
        _ => false,
    }
}

fn is_native_openai_host(base_url: &str) -> bool {
    if base_url.is_empty() {
        return true;
    }
    match reqwest::Url::parse(base_url) {
        Ok(url) => url.host_str().is_some_and(|hostname| {
            hostname == "api.openai.com" || hostname.ends_with(".api.openai.com")
        }),
        Err(_) => false,
    }
}

struct WatchState {
    last_activity: MonotonicInstant,
    last_activity_ms: i64,
    wait_shown: bool,
    expired: bool,
    disposed: bool,
}

struct WatchShared {
    state: Mutex<WatchState>,
    wake: Notify,
    timeout_ms: Option<u64>,
    on_expire: OnTransportSilenceExpire,
    on_status: Option<OnTransportSilence>,
}

impl WatchShared {
    fn lock(&self) -> MutexGuard<'_, WatchState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn activity(&self) {
        {
            let mut state = self.lock();
            if state.disposed {
                return;
            }
            state.last_activity = MonotonicInstant::now();
            state.last_activity_ms = maho_ai::wasm_rt::now_ms();
            if !state.wait_shown {
                return;
            }
            state.wait_shown = false;
        }
        if let Some(on_status) = &self.on_status {
            on_status(TransportSilenceStatus { silent_since: None });
        }
        // Re-arm the notice from this byte.
        self.wake.notify_one();
    }

    fn dispose(&self) {
        let shown = {
            let mut state = self.lock();
            if state.disposed {
                return;
            }
            state.disposed = true;
            state.wait_shown
        };
        self.wake.notify_one();
        if shown && let Some(on_status) = &self.on_status {
            on_status(TransportSilenceStatus { silent_since: None });
        }
    }

    /// The next instant a timer is due, `None` when nothing is armed, or `Err(())` once disposed.
    fn next_deadline(&self) -> Result<Option<MonotonicInstant>, ()> {
        let state = self.lock();
        if state.disposed {
            return Err(());
        }
        let notice = (self.on_status.is_some() && !state.wait_shown)
            .then(|| state.last_activity + Duration::from_millis(TRANSPORT_SILENCE_NOTICE_MS));
        let expiry = self
            .timeout_ms
            .filter(|_| !state.expired)
            .map(|timeout_ms| state.last_activity + Duration::from_millis(timeout_ms));
        Ok(match (notice, expiry) {
            (Some(notice), Some(expiry)) => Some(notice.min(expiry)),
            (notice, expiry) => notice.or(expiry),
        })
    }

    /// Timers are re-armed lazily when they fire, so a stream of bytes costs no timer churn.
    fn fire_due(&self) {
        let now = MonotonicInstant::now();
        let (notice, expire) = {
            let mut state = self.lock();
            if state.disposed {
                return;
            }
            let silent = now.saturating_duration_since(state.last_activity);
            let expire = match self.timeout_ms {
                Some(timeout_ms)
                    if !state.expired && silent >= Duration::from_millis(timeout_ms) =>
                {
                    state.expired = true;
                    Some(timeout_ms)
                }
                _ => None,
            };
            let notice = if self.on_status.is_some()
                && !state.wait_shown
                && silent >= Duration::from_millis(TRANSPORT_SILENCE_NOTICE_MS)
            {
                state.wait_shown = true;
                Some(state.last_activity_ms)
            } else {
                None
            };
            (notice, expire)
        };
        if let (Some(silent_since), Some(on_status)) = (notice, &self.on_status) {
            on_status(TransportSilenceStatus {
                silent_since: Some(silent_since),
            });
        }
        if let Some(timeout_ms) = expire {
            (self.on_expire)(StreamTransportSilentError { timeout_ms });
        }
    }
}

async fn run_watch(shared: Arc<WatchShared>) {
    loop {
        let Ok(next) = shared.next_deadline() else {
            return;
        };
        match next {
            None => {
                shared.wake.notified().await;
                continue;
            }
            Some(at) => {
                let remaining = at.saturating_duration_since(MonotonicInstant::now());
                tokio::select! {
                    () = maho_ai::wasm_rt::sleep(remaining) => {}
                    () = shared.wake.notified() => continue,
                }
            }
        }
        shared.fire_due();
    }
}

/// Re-arms the bound for every received byte; cloneable so the provider's activity callback can hold it.
#[derive(Clone)]
pub struct TransportSilenceActivity {
    shared: Arc<WatchShared>,
}

impl TransportSilenceActivity {
    pub fn activity(&self) {
        self.shared.activity();
    }
}

/// `TransportSilenceWatch`. Dropping the watch disposes it, so a request whose future is cancelled never reports a
/// late wait.
pub struct TransportSilenceWatch {
    shared: Arc<WatchShared>,
}

impl TransportSilenceWatch {
    pub fn activity(&self) {
        self.shared.activity();
    }

    pub fn activity_handle(&self) -> TransportSilenceActivity {
        TransportSilenceActivity {
            shared: Arc::clone(&self.shared),
        }
    }

    pub fn dispose(&self) {
        self.shared.dispose();
    }
}

impl Drop for TransportSilenceWatch {
    fn drop(&mut self) {
        self.shared.dispose();
    }
}

/// `watchTransportSilence`: `timeout_ms` (already normalized) ends the request through `on_expire`; `on_status`
/// reports the wait after [`TRANSPORT_SILENCE_NOTICE_MS`] without bytes and clears it.
pub fn watch_transport_silence(
    timeout_ms: Option<u64>,
    on_expire: OnTransportSilenceExpire,
    on_status: Option<OnTransportSilence>,
) -> TransportSilenceWatch {
    let armed = timeout_ms.is_some() || on_status.is_some();
    let shared = Arc::new(WatchShared {
        state: Mutex::new(WatchState {
            last_activity: MonotonicInstant::now(),
            last_activity_ms: maho_ai::wasm_rt::now_ms(),
            wait_shown: false,
            expired: false,
            disposed: false,
        }),
        wake: Notify::new(),
        timeout_ms,
        on_expire,
        on_status,
    });
    if armed {
        maho_ai::wasm_rt::spawn_detached(run_watch(Arc::clone(&shared)));
    }
    TransportSilenceWatch { shared }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(api: &str, base_url: &str) -> Model {
        Model {
            api: api.to_owned(),
            base_url: base_url.to_owned(),
            ..crate::agent::default_model()
        }
    }

    #[test]
    fn keep_alive_routes_are_the_native_ones() {
        assert!(sends_transport_keep_alives(&model(
            "anthropic-messages",
            "https://gateway.example"
        )));
        assert!(sends_transport_keep_alives(&model(
            "openai-codex-responses",
            ""
        )));
        assert!(sends_transport_keep_alives(&model(
            "openai-responses",
            "https://api.openai.com/v1"
        )));
        assert!(sends_transport_keep_alives(&model(
            "openai-completions",
            "https://eu.api.openai.com/v1"
        )));
        assert!(sends_transport_keep_alives(&model(
            "openai-completions",
            ""
        )));
        assert!(!sends_transport_keep_alives(&model(
            "openai-completions",
            "https://gateway.example/v1"
        )));
        assert!(!sends_transport_keep_alives(&model(
            "openai-responses",
            "not a url"
        )));
        assert!(!sends_transport_keep_alives(&model(
            "google-generative-ai",
            ""
        )));
    }

    type Recorded = Arc<Mutex<Vec<(MonotonicInstant, Option<i64>)>>>;

    fn recorder() -> (Recorded, OnTransportSilence) {
        let recorded: Recorded = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&recorded);
        let on_status: OnTransportSilence = Arc::new(move |status: TransportSilenceStatus| {
            sink.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((MonotonicInstant::now(), status.silent_since));
        });
        (recorded, on_status)
    }

    fn snapshot(recorded: &Recorded) -> Vec<(MonotonicInstant, Option<i64>)> {
        recorded
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    #[tokio::test(start_paused = true)]
    async fn expiry_fires_at_the_bound_after_the_notice_and_a_byte_rearms_it() {
        let (recorded, on_status) = recorder();
        let (expired_tx, expired_rx) = tokio::sync::oneshot::channel();
        let expired_tx = Mutex::new(Some(expired_tx));
        let started = MonotonicInstant::now();
        let watch = watch_transport_silence(
            Some(60_000),
            Arc::new(move |error: StreamTransportSilentError| {
                if let Some(sender) = expired_tx
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take()
                {
                    let _ = sender.send((MonotonicInstant::now(), error));
                }
            }),
            Some(on_status),
        );
        // A byte at 10 s moves both timers: the notice to 25 s and the expiry to 70 s.
        maho_ai::wasm_rt::sleep(Duration::from_millis(10_000)).await;
        watch.activity();
        let (expired_at, error) = expired_rx.await.expect("the bound expires");
        assert_eq!(
            expired_at.saturating_duration_since(started),
            Duration::from_millis(70_000)
        );
        assert_eq!(error, StreamTransportSilentError { timeout_ms: 60_000 });
        let statuses = snapshot(&recorded);
        assert_eq!(statuses.len(), 1, "one wait shown before expiry");
        assert_eq!(
            statuses[0].0.saturating_duration_since(started),
            Duration::from_millis(25_000)
        );
        assert!(statuses[0].1.is_some());
        watch.dispose();
        let statuses = snapshot(&recorded);
        assert_eq!(statuses.len(), 2);
        assert_eq!(statuses[1].1, None, "disposing clears the shown wait");
    }

    #[tokio::test(start_paused = true)]
    async fn without_a_bound_the_wait_is_shown_and_cleared_by_the_next_byte() {
        let (recorded, on_status) = recorder();
        let started = MonotonicInstant::now();
        let watch = watch_transport_silence(
            None,
            Arc::new(|_: StreamTransportSilentError| panic!("no bound, no expiry")),
            Some(on_status),
        );
        maho_ai::wasm_rt::sleep(Duration::from_millis(120_000)).await;
        watch.activity();
        let statuses = snapshot(&recorded);
        assert_eq!(statuses.len(), 2);
        assert_eq!(
            statuses[0].0.saturating_duration_since(started),
            Duration::from_millis(TRANSPORT_SILENCE_NOTICE_MS)
        );
        assert!(statuses[0].1.is_some());
        assert_eq!(statuses[1].1, None);
        drop(watch);
        assert_eq!(snapshot(&recorded).len(), 2, "nothing left to clear");
    }
}
