//! Port of senpi packages/ai/src/api/websocket-liveness.ts.

use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(not(target_arch = "wasm32"))]
use std::time::Duration;

pub const WEBSOCKET_LIVENESS_PING_INTERVAL_MS: u64 = 30_000;
pub const WEBSOCKET_LIVENESS_PONG_TIMEOUT_MS: u64 = 20_000;
pub const WEBSOCKET_LIVENESS_MAX_UNANSWERED_PINGS: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WebSocketLivenessPolicy {
    pub ping_interval_ms: u64,
    pub pong_timeout_ms: u64,
    pub max_unanswered_pings: u32,
}

pub const DEFAULT_WEBSOCKET_LIVENESS_POLICY: WebSocketLivenessPolicy = WebSocketLivenessPolicy {
    ping_interval_ms: WEBSOCKET_LIVENESS_PING_INTERVAL_MS,
    pong_timeout_ms: WEBSOCKET_LIVENESS_PONG_TIMEOUT_MS,
    max_unanswered_pings: WEBSOCKET_LIVENESS_MAX_UNANSWERED_PINGS,
};

pub trait LivenessCapableSocket: Send + Sync {
    fn has_ping(&self) -> bool;
    fn ping(&self, data: &str) -> Result<(), String>;
}

pub fn format_websocket_liveness_failure(silent_ms: u64, unanswered_pings: u32) -> String {
    format!("WebSocket liveness timeout after {silent_ms}ms ({unanswered_pings} pings unanswered)")
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{}", format_websocket_liveness_failure(*silent_ms, *unanswered_pings))]
pub struct WebSocketLivenessError {
    pub silent_ms: u64,
    pub unanswered_pings: u32,
}

pub fn supports_websocket_liveness(socket: &dyn LivenessCapableSocket) -> bool {
    socket.has_ping()
}

pub struct WebSocketLivenessMonitor {
    activity: tokio::sync::mpsc::UnboundedSender<()>,
    stopped: Arc<AtomicBool>,
}

impl WebSocketLivenessMonitor {
    pub fn note_activity(&self) {
        let _ = self.activity.send(());
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        let _ = self.activity.send(());
    }
}

pub fn start_websocket_liveness(
    socket: Arc<dyn LivenessCapableSocket>,
    on_dead: impl Fn(WebSocketLivenessError) + Send + Sync + 'static,
    policy: WebSocketLivenessPolicy,
) -> WebSocketLivenessMonitor {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (socket, on_dead, policy);
        let stopped = Arc::new(AtomicBool::new(true));
        let (activity, _receiver) = tokio::sync::mpsc::unbounded_channel::<()>();
        WebSocketLivenessMonitor { activity, stopped }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let stopped = Arc::new(AtomicBool::new(false));
        let (activity, mut receiver) = tokio::sync::mpsc::unbounded_channel::<()>();

        if !socket.has_ping() {
            return WebSocketLivenessMonitor { activity, stopped };
        }
        let monitor_stopped = stopped.clone();
        let initial_deadline =
            tokio::time::Instant::now() + Duration::from_millis(policy.ping_interval_ms);

        let silent_since = Arc::new(Mutex::new(tokio::time::Instant::now()));
        let recorded_since = silent_since.clone();
        let watch = stopped.clone();
        tokio::spawn(async move {
            let stopped = watch;
            let mut unanswered_pings: u32 = 0;
            let mut deadline = initial_deadline;
            loop {
                if stopped.load(Ordering::SeqCst) {
                    return;
                }
                let timer = tokio::time::sleep_until(deadline);
                tokio::pin!(timer);

                let mut saw_activity = false;
                tokio::select! {
                    biased;
                    () = &mut timer => {}
                    event = receiver.recv() => {
                        if event.is_none() {
                            return;
                        }
                        saw_activity = true;
                    }
                }

                if !saw_activity {
                    saw_activity = receiver.try_recv().is_ok();
                }

                let activity_after_deadline =
                    saw_activity && tokio::time::Instant::now() >= deadline;
                if activity_after_deadline {
                    saw_activity = false;
                }

                if stopped.load(Ordering::SeqCst) {
                    return;
                }

                if saw_activity {
                    unanswered_pings = 0;
                    let now = tokio::time::Instant::now();
                    *recorded_since
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = now;
                    deadline = now + Duration::from_millis(policy.ping_interval_ms);
                    continue;
                }

                if unanswered_pings >= policy.max_unanswered_pings {
                    let silent_ms = recorded_since
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .elapsed()
                        .as_millis() as u64;
                    monitor_stopped.store(true, Ordering::SeqCst);
                    on_dead(WebSocketLivenessError {
                        silent_ms,
                        unanswered_pings,
                    });
                    return;
                }

                unanswered_pings += 1;
                if socket.ping("liveness").is_err() {
                    let silent_ms = recorded_since
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .elapsed()
                        .as_millis() as u64;
                    monitor_stopped.store(true, Ordering::SeqCst);
                    on_dead(WebSocketLivenessError {
                        silent_ms,
                        unanswered_pings,
                    });
                    return;
                }
                if activity_after_deadline {
                    unanswered_pings = 0;
                    let now = tokio::time::Instant::now();
                    *recorded_since
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = now;
                    deadline = now + Duration::from_millis(policy.ping_interval_ms);
                    continue;
                }
                deadline += Duration::from_millis(policy.pong_timeout_ms);
            }
        });

        WebSocketLivenessMonitor { activity, stopped }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct Socket {
        pings: AtomicUsize,
    }

    impl LivenessCapableSocket for Socket {
        fn has_ping(&self) -> bool {
            true
        }

        fn ping(&self, _data: &str) -> Result<(), String> {
            self.pings.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    struct InertSocket;

    impl LivenessCapableSocket for InertSocket {
        fn has_ping(&self) -> bool {
            false
        }

        fn ping(&self, _data: &str) -> Result<(), String> {
            Err("no ping".into())
        }
    }

    #[test]
    fn failure_message_matches_the_ts_format() {
        assert_eq!(
            format_websocket_liveness_failure(120_000, 2),
            "WebSocket liveness timeout after 120000ms (2 pings unanswered)"
        );
        assert_eq!(
            WebSocketLivenessError {
                silent_ms: 5,
                unanswered_pings: 1
            }
            .to_string(),
            "WebSocket liveness timeout after 5ms (1 pings unanswered)"
        );
    }

    #[test]
    fn sockets_without_ping_are_reported_as_unsupported() {
        assert!(supports_websocket_liveness(&Socket {
            pings: AtomicUsize::new(0)
        }));
        assert!(!supports_websocket_liveness(&InertSocket));
    }

    #[tokio::test(start_paused = true)]
    async fn unanswered_pings_declare_the_connection_dead_after_the_policy_budget() {
        let socket = Arc::new(Socket {
            pings: AtomicUsize::new(0),
        });
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let monitor = start_websocket_liveness(
            socket.clone(),
            move |error| {
                let _ = tx.send(error);
            },
            WebSocketLivenessPolicy {
                ping_interval_ms: 30,
                pong_timeout_ms: 10,
                max_unanswered_pings: 2,
            },
        );

        tokio::time::advance(Duration::from_millis(50)).await;
        let error = rx
            .recv()
            .await
            .expect("the monitor declares the connection dead");
        assert_eq!(error.unanswered_pings, 2);
        assert_eq!(socket.pings.load(Ordering::SeqCst), 2);
        monitor.stop();
    }

    #[tokio::test(start_paused = true)]
    async fn activity_resets_the_countdown() {
        let socket = Arc::new(Socket {
            pings: AtomicUsize::new(0),
        });
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let monitor = start_websocket_liveness(
            socket.clone(),
            move |error| {
                let _ = tx.send(error);
            },
            WebSocketLivenessPolicy {
                ping_interval_ms: 30,
                pong_timeout_ms: 10,
                max_unanswered_pings: 1,
            },
        );

        monitor.note_activity();
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(29)).await;
        tokio::task::yield_now().await;
        assert_eq!(socket.pings.load(Ordering::SeqCst), 0);
        tokio::time::advance(Duration::from_millis(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(socket.pings.load(Ordering::SeqCst), 1);
        monitor.stop();
        tokio::time::advance(Duration::from_millis(50)).await;
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn unanswered_ping_budget_is_shorter_than_idle_timeout() {
        let socket = Arc::new(Socket {
            pings: AtomicUsize::new(0),
        });
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let monitor = start_websocket_liveness(
            socket,
            move |error| {
                let _ = tx.send(error);
            },
            DEFAULT_WEBSOCKET_LIVENESS_POLICY,
        );
        tokio::time::advance(Duration::from_millis(70_001)).await;
        tokio::task::yield_now().await;
        assert_eq!(rx.try_recv().expect("dead socket").unanswered_pings, 2);
        monitor.stop();
    }

    #[tokio::test(start_paused = true)]
    async fn answered_pongs_keep_a_silent_stream_alive() {
        let socket = Arc::new(Socket {
            pings: AtomicUsize::new(0),
        });
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let monitor = start_websocket_liveness(
            socket.clone(),
            move |error| {
                let _ = tx.send(error);
            },
            WebSocketLivenessPolicy {
                ping_interval_ms: 30,
                pong_timeout_ms: 10,
                max_unanswered_pings: 2,
            },
        );
        for _ in 0..4 {
            tokio::time::advance(Duration::from_millis(30)).await;
            tokio::task::yield_now().await;
            monitor.note_activity();
        }
        assert!(rx.try_recv().is_err());
        assert!(socket.pings.load(Ordering::SeqCst) >= 3);
        monitor.stop();
    }

    #[tokio::test(start_paused = true)]
    async fn missing_ping_capability_does_not_start_liveness_failure() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let monitor = start_websocket_liveness(
            Arc::new(InertSocket),
            move |error| {
                let _ = tx.send(error);
            },
            DEFAULT_WEBSOCKET_LIVENESS_POLICY,
        );
        tokio::time::advance(Duration::from_millis(100_000)).await;
        tokio::task::yield_now().await;
        assert!(rx.try_recv().is_err());
        monitor.stop();
    }
}
