//! Chrome DevTools Protocol client over any message transport.
//!
//! Port of omowright `src/pipe.js` (`PipeCdpClient`: id sequence, pending-command map, per-command
//! timeout, event fan-out, fail-all on disconnect, dialog policy) and the WebSocket `CdpClient` of
//! `src/core.js` (same wire handling). The JS event emitter is replaced by a bounded event log with
//! sequence numbers that short-lived waiters scan, plus [`Subscription`]s: filtered, unbounded
//! per-subscriber queues for long-lived listeners (network snoop, browser events, traces), which
//! like upstream emitter listeners never lose an event. The transport is a pair of closures so the
//! pipe and the WebSocket transports share one client.
//!
//! Writes run on a dedicated thread, so a transport that stops accepting bytes delays its own
//! command only; the last client owner shuts that reader down without closing the browser.
use crate::interrupt;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// omowright `DEFAULT_COMMAND_TIMEOUT_MS`.
pub const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
/// Events kept for waiters; older ones are dropped first.
const EVENT_LOG_LIMIT: usize = 4096;

/// Sends one serialized CDP message.
pub type Writer = Box<dyn FnMut(&str) -> io::Result<()> + Send>;
/// Blocks for the next serialized CDP message; `Ok(None)` is end of stream.
pub type Reader = Box<dyn FnMut() -> io::Result<Option<String>> + Send>;

/// One CDP event as received.
#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    pub seq: u64,
    pub method: String,
    pub session_id: Option<String>,
    pub params: Value,
}

/// Which events a [`Subscription`] keeps.
pub type EventFilter = Box<dyn Fn(&Event) -> bool + Send>;

struct Subscriber {
    filter: EventFilter,
    queue: VecDeque<Event>,
}

#[derive(Default)]
struct State {
    pending: HashMap<u64, Option<Result<Value, String>>>,
    events: VecDeque<Event>,
    next_event_seq: u64,
    closed: Option<String>,
    subscribers: HashMap<u64, Subscriber>,
    next_subscriber: u64,
}

/// One message for the writer thread; `ack` reports the transport result to the waiting command.
struct WriteRequest {
    message: String,
    ack: Option<mpsc::Sender<io::Result<()>>>,
}

/// Hands the transport closure to its own thread: a write that blocks because the browser stopped
/// reading then delays only its own command, never the caller past the command deadline.
fn spawn_writer(mut writer: Writer) -> mpsc::Sender<WriteRequest> {
    let (requests, queue) = mpsc::channel::<WriteRequest>();
    let _ = std::thread::Builder::new()
        .name("cdp-writer".into())
        .spawn(move || {
            while let Ok(request) = queue.recv() {
                let result = writer(&request.message);
                if let Some(ack) = request.ack {
                    let _ = ack.send(result);
                }
            }
        });
    requests
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    /// Messages go to the writer thread, which owns the transport closure.
    writer: mpsc::Sender<WriteRequest>,
    next_id: AtomicU64,
    /// omowright dialog policy: `{ accept: true }` unless changed.
    accept_dialogs: Mutex<bool>,
    /// Live [`CdpClient`] owners; the last drop tells the reader thread to stop.
    owners: AtomicUsize,
    /// Set with the last owner: the reader stops instead of pinning the transport in a read retry.
    shut_down: AtomicBool,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queues one message; `ack` fires once the transport took it. Never blocks the caller.
    fn write(&self, message: &str, ack: Option<mpsc::Sender<io::Result<()>>>) -> io::Result<()> {
        self.writer
            .send(WriteRequest {
                message: message.to_owned(),
                ack,
            })
            .map_err(|_| io::Error::other("the CDP writer stopped"))
    }

    fn is_shut_down(&self) -> bool {
        self.shut_down.load(Ordering::SeqCst)
    }

    fn handle(&self, raw: &str) {
        let Ok(message) = serde_json::from_str::<Value>(raw) else {
            return;
        };
        if let Some(id) = message.get("id").and_then(Value::as_u64) {
            let mut state = self.lock();
            if let Some(slot) = state.pending.get_mut(&id) {
                *slot = Some(match message.get("error") {
                    Some(error) => Err(error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("CDP command failed")
                        .to_owned()),
                    None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
                });
                self.changed.notify_all();
            }
            return;
        }
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            return;
        };
        let session_id = message
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if method == "Page.javascriptDialogOpening"
            && let Some(session) = &session_id
        {
            let accept = *self
                .accept_dialogs
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let id = self.next_id.fetch_add(1, Ordering::SeqCst);
            let reply = json!({"id": id, "method": "Page.handleJavaScriptDialog", "params": {"accept": accept}, "sessionId": session});
            let _ = self.write(&reply.to_string(), None);
        }
        let mut state = self.lock();
        let seq = state.next_event_seq;
        state.next_event_seq += 1;
        let event = Event {
            seq,
            method: method.to_owned(),
            session_id,
            params: message.get("params").cloned().unwrap_or(Value::Null),
        };
        for subscriber in state.subscribers.values_mut() {
            if (subscriber.filter)(&event) {
                subscriber.queue.push_back(event.clone());
            }
        }
        state.events.push_back(event);
        while state.events.len() > EVENT_LOG_LIMIT {
            state.events.pop_front();
        }
        self.changed.notify_all();
    }

    fn close(&self, reason: String) {
        let mut state = self.lock();
        if state.closed.is_none() {
            state.closed = Some(reason);
        }
        self.changed.notify_all();
    }
}

/// A connected CDP client. Cloning shares the connection.
pub struct CdpClient {
    shared: Arc<Shared>,
    timeout: Duration,
}

impl Clone for CdpClient {
    fn clone(&self) -> Self {
        self.shared.owners.fetch_add(1, Ordering::SeqCst);
        Self {
            shared: Arc::clone(&self.shared),
            timeout: self.timeout,
        }
    }
}

impl Drop for CdpClient {
    fn drop(&mut self) {
        if self.shared.owners.fetch_sub(1, Ordering::SeqCst) == 1 {
            // Last owner gone: stop the reader (which drops its transport closure and thereby
            // releases the socket) but never close the browser itself, which is not ours when the
            // endpoint was passed in from outside.
            self.shared.shut_down.store(true, Ordering::SeqCst);
            self.shared.close("CDP client dropped".to_owned());
        }
    }
}

impl CdpClient {
    /// Starts the reader thread over `reader` and sends through `writer`.
    pub fn new(writer: Writer, mut reader: Reader) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            changed: Condvar::new(),
            writer: spawn_writer(writer),
            next_id: AtomicU64::new(1),
            accept_dialogs: Mutex::new(true),
            owners: AtomicUsize::new(1),
            shut_down: AtomicBool::new(false),
        });
        let background = Arc::downgrade(&shared);
        std::thread::Builder::new()
            .name("cdp-reader".into())
            .spawn(move || {
                loop {
                    // Only a weak ref is held between reads, so a dropped connection ends this thread
                    // at its next read boundary instead of a detached reader keeping the client state
                    // and the transport alive. The browser itself is left running.
                    let Some(shared) = background.upgrade() else {
                        return;
                    };
                    if shared.is_shut_down() {
                        return;
                    }
                    match reader() {
                        Ok(Some(message)) => shared.handle(&message),
                        Ok(None) => {
                            shared.close("CDP connection closed by the browser".into());
                            return;
                        }
                        Err(error) => {
                            shared.close(format!("CDP connection error: {error}"));
                            return;
                        }
                    }
                }
            })
            .map_or_else(
                |error| shared.close(format!("cannot start the CDP reader: {error}")),
                drop,
            );
        Self {
            shared,
            timeout: DEFAULT_COMMAND_TIMEOUT,
        }
    }

    /// Default per-command timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Whether JavaScript dialogs (alert/confirm/prompt/beforeunload) are accepted or dismissed.
    pub fn set_accept_dialogs(&self, accept: bool) {
        *self
            .shared
            .accept_dialogs
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = accept;
    }

    /// Why the connection ended, once it has.
    pub fn closed_reason(&self) -> Option<String> {
        self.shared.lock().closed.clone()
    }

    pub fn is_connected(&self) -> bool {
        self.closed_reason().is_none()
    }

    /// Sends `method` and waits for its result with the default timeout.
    pub fn send(
        &self,
        method: &str,
        params: Value,
        session: Option<&str>,
    ) -> Result<Value, String> {
        self.send_with_timeout(method, params, session, self.timeout)
    }

    /// Wakes this client's waits when the current tool call is aborted.
    fn wake_on_abort(&self) -> interrupt::OnAbort {
        let shared = Arc::downgrade(&self.shared);
        interrupt::on_abort(move || {
            if let Some(shared) = shared.upgrade() {
                // Under the lock, so that no wait starts between its check and this wake-up.
                let _state = shared.lock();
                shared.changed.notify_all();
            }
        })
    }

    /// Sends `method` and waits at most `timeout` for its result, or until the current tool call is
    /// aborted.
    pub fn send_with_timeout(
        &self,
        method: &str,
        params: Value,
        session: Option<&str>,
        timeout: Duration,
    ) -> Result<Value, String> {
        interrupt::check()?;
        if let Some(reason) = self.closed_reason() {
            return Err(reason);
        }
        // The deadline is established before the message reaches the transport: queueing it is
        // non-blocking, and the wait for the write itself is bounded by the same deadline.
        let deadline = Instant::now() + timeout;
        let id = self.shared.next_id.fetch_add(1, Ordering::SeqCst);
        let mut message = json!({"id": id, "method": method, "params": params});
        if let Some(session) = session {
            message["sessionId"] = json!(session);
        }
        self.shared.lock().pending.insert(id, None);
        let (ack, written) = mpsc::channel();
        if let Err(error) = self.shared.write(&message.to_string(), Some(ack)) {
            self.shared.lock().pending.remove(&id);
            return Err(format!("CDP write failed ({method}): {error}"));
        }
        match written.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                self.shared.lock().pending.remove(&id);
                return Err(format!("CDP write failed ({method}): {error}"));
            }
            Err(RecvTimeoutError::Timeout) => {
                self.shared.lock().pending.remove(&id);
                return Err(format!("CDP write timeout: {method}"));
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.shared.lock().pending.remove(&id);
                return Err(format!("CDP write failed ({method}): the writer stopped"));
            }
        }
        let _wake = self.wake_on_abort();
        let mut state = self.shared.lock();
        loop {
            if let Some(Some(_)) = state.pending.get(&id) {
                return match state.pending.remove(&id) {
                    Some(Some(Ok(value))) => Ok(value),
                    Some(Some(Err(error))) => Err(format!("{method}: {error}")),
                    _ => Err(format!("{method}: no result")),
                };
            }
            if let Some(reason) = &state.closed {
                let reason = reason.clone();
                state.pending.remove(&id);
                return Err(format!("{method}: {reason}"));
            }
            if let Err(aborted) = interrupt::check() {
                state.pending.remove(&id);
                return Err(aborted);
            }
            let now = Instant::now();
            if now >= deadline {
                state.pending.remove(&id);
                return Err(format!("CDP command timeout: {method}"));
            }
            state = self
                .shared
                .changed
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// Sequence number the next event will get; pass it to [`Self::wait_event`] to see only
    /// events that arrive after this call.
    pub fn event_cursor(&self) -> u64 {
        self.shared.lock().next_event_seq
    }

    /// Events received at or after `cursor` that are still in the log.
    pub fn events_since(&self, cursor: u64) -> Vec<Event> {
        self.shared
            .lock()
            .events
            .iter()
            .filter(|event| event.seq >= cursor)
            .cloned()
            .collect()
    }

    /// Starts queueing every later event that passes `filter`, without bound and without loss,
    /// until the subscription is dropped. Keep the filter narrow: unread events stay queued.
    pub fn subscribe(&self, filter: impl Fn(&Event) -> bool + Send + 'static) -> Subscription {
        let mut state = self.shared.lock();
        let id = state.next_subscriber;
        state.next_subscriber += 1;
        state.subscribers.insert(
            id,
            Subscriber {
                filter: Box::new(filter),
                queue: VecDeque::new(),
            },
        );
        Subscription {
            shared: Arc::clone(&self.shared),
            id,
        }
    }

    /// Waits for the first event at or after `cursor` matching `accept`; `None` on timeout,
    /// disconnect or when the current tool call is aborted.
    pub fn wait_event(
        &self,
        cursor: u64,
        timeout: Duration,
        accept: impl Fn(&Event) -> bool,
    ) -> Option<Event> {
        let deadline = Instant::now() + timeout;
        let _wake = self.wake_on_abort();
        let mut state = self.shared.lock();
        let mut scanned = cursor;
        loop {
            if let Some(event) = state
                .events
                .iter()
                .filter(|event| event.seq >= scanned)
                .find(|event| accept(event))
            {
                return Some(event.clone());
            }
            scanned = scanned.max(state.next_event_seq);
            if state.closed.is_some() || interrupt::is_aborted() {
                return None;
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            state = self
                .shared
                .changed
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// A listener's own event queue (see [`CdpClient::subscribe`]).
pub struct Subscription {
    shared: Arc<Shared>,
    id: u64,
}

impl Subscription {
    /// Takes every queued event, oldest first.
    pub fn drain(&self) -> Vec<Event> {
        self.shared
            .lock()
            .subscribers
            .get_mut(&self.id)
            .map(|subscriber| subscriber.queue.drain(..).collect())
            .unwrap_or_default()
    }

    /// Waits until an event is queued (returns `true`), or the connection closes, the
    /// subscription is cancelled or `timeout` passes with nothing queued (returns `false`).
    /// Queued events stay for [`Self::drain`].
    pub fn wait(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self.shared.lock();
        loop {
            let Some(subscriber) = state.subscribers.get(&self.id) else {
                return false;
            };
            if !subscriber.queue.is_empty() {
                return true;
            }
            let now = Instant::now();
            if state.closed.is_some() || now >= deadline {
                return false;
            }
            state = self
                .shared
                .changed
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// Waits until `ready` returns `true` (returns `true`), or the connection closes, the
    /// subscription is cancelled or `timeout` passes (returns `false`). `ready` is checked after
    /// every event, under the client lock, so it must not call back into the client; it suits
    /// filters that fold events into their own state instead of queueing them.
    pub fn wait_until(&self, timeout: Duration, ready: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self.shared.lock();
        loop {
            if !state.subscribers.contains_key(&self.id) {
                return false;
            }
            if ready() {
                return true;
            }
            let now = Instant::now();
            if state.closed.is_some() || now >= deadline {
                return false;
            }
            state = self
                .shared
                .changed
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// Events queued and not yet drained.
    #[cfg(test)]
    pub(crate) fn queued(&self) -> usize {
        self.shared
            .lock()
            .subscribers
            .get(&self.id)
            .map_or(0, |subscriber| subscriber.queue.len())
    }

    /// Whether the connection has ended.
    pub fn is_closed(&self) -> bool {
        self.shared.lock().closed.is_some()
    }

    /// Whether events can still arrive: the connection is open and nobody cancelled it.
    pub fn is_active(&self) -> bool {
        let state = self.shared.lock();
        state.closed.is_none() && state.subscribers.contains_key(&self.id)
    }

    /// A handle that ends this subscription from another thread (wakes its [`Self::wait`]).
    pub fn canceller(&self) -> SubscriptionCancel {
        SubscriptionCancel {
            shared: Arc::clone(&self.shared),
            id: self.id,
        }
    }
}

/// Ends a [`Subscription`] owned elsewhere (see [`Subscription::canceller`]).
pub struct SubscriptionCancel {
    shared: Arc<Shared>,
    id: u64,
}

impl SubscriptionCancel {
    pub fn cancel(&self) {
        self.shared.lock().subscribers.remove(&self.id);
        self.shared.changed.notify_all();
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.shared.lock().subscribers.remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// An in-memory peer: messages the client writes come out of `sent`; lines pushed into
    /// `incoming` are read by the client.
    fn pair() -> (
        CdpClient,
        mpsc::Receiver<String>,
        mpsc::Sender<Option<String>>,
    ) {
        let (sent_tx, sent_rx) = mpsc::channel::<String>();
        let (in_tx, in_rx) = mpsc::channel::<Option<String>>();
        let writer: Writer = Box::new(move |message| {
            sent_tx
                .send(message.to_owned())
                .map_err(|_| io::Error::other("peer gone"))
        });
        let reader: Reader = Box::new(move || Ok(in_rx.recv().ok().flatten()));
        (CdpClient::new(writer, reader), sent_rx, in_tx)
    }

    fn sent_json(rx: &mpsc::Receiver<String>) -> Value {
        let raw = rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|_| String::from("{}"));
        serde_json::from_str(&raw).unwrap_or(Value::Null)
    }

    #[test]
    fn send_matches_results_by_id_and_carries_the_session() {
        let (client, sent, incoming) = pair();
        let worker = std::thread::spawn({
            let client = client.clone();
            move || client.send("Page.navigate", json!({"url": "about:blank"}), Some("S1"))
        });
        let request = sent_json(&sent);
        assert_eq!(request["method"], "Page.navigate");
        assert_eq!(request["sessionId"], "S1");
        let id = request["id"].as_u64().unwrap_or_default();
        let _ = incoming.send(Some(json!({"id": id + 100, "result": {}}).to_string()));
        let _ = incoming.send(Some(
            json!({"id": id, "result": {"frameId": "F"}}).to_string(),
        ));
        let result = worker.join().ok().and_then(Result::ok);
        assert_eq!(result, Some(json!({"frameId": "F"})));
    }

    #[test]
    fn protocol_errors_and_timeouts_are_reported() {
        let (client, sent, incoming) = pair();
        let worker = std::thread::spawn({
            let client = client.clone();
            move || client.send("Runtime.evaluate", json!({}), None)
        });
        let id = sent_json(&sent)["id"].as_u64().unwrap_or_default();
        let _ = incoming.send(Some(
            json!({"id": id, "error": {"code": -32000, "message": "boom"}}).to_string(),
        ));
        let error = worker.join().ok().and_then(Result::err);
        assert_eq!(error.as_deref(), Some("Runtime.evaluate: boom"));
        let timeout = client.send_with_timeout(
            "Browser.getVersion",
            json!({}),
            None,
            Duration::from_millis(50),
        );
        assert_eq!(
            timeout.err().as_deref(),
            Some("CDP command timeout: Browser.getVersion")
        );
    }

    #[test]
    fn events_are_logged_and_waited_on_from_a_cursor() {
        let (client, _sent, incoming) = pair();
        let _ = incoming.send(Some(
            json!({"method": "Page.lifecycleEvent", "params": {"name": "init"}, "sessionId": "S"})
                .to_string(),
        ));
        let first = client.wait_event(0, Duration::from_secs(5), |event| {
            event.method == "Page.lifecycleEvent"
        });
        assert_eq!(
            first.map(|event| event.params["name"].clone()),
            Some(json!("init"))
        );
        let cursor = client.event_cursor();
        let _ = incoming.send(Some(
            json!({"method": "Page.lifecycleEvent", "params": {"name": "load"}, "sessionId": "S"})
                .to_string(),
        ));
        let load = client.wait_event(cursor, Duration::from_secs(5), |event| {
            event.params["name"] == "load"
        });
        assert_eq!(load.and_then(|event| event.session_id), Some("S".into()));
        assert_eq!(client.events_since(cursor).len(), 1);
    }

    #[test]
    fn dialogs_are_answered_by_policy() {
        let (client, sent, incoming) = pair();
        client.set_accept_dialogs(false);
        let _ = incoming.send(Some(
            json!({"method": "Page.javascriptDialogOpening", "params": {"type": "confirm", "message": "?"}, "sessionId": "S"})
                .to_string(),
        ));
        let reply = sent_json(&sent);
        assert_eq!(reply["method"], "Page.handleJavaScriptDialog");
        assert_eq!(reply["params"]["accept"], false);
        assert_eq!(reply["sessionId"], "S");
    }

    #[test]
    fn disconnect_fails_pending_and_later_commands() {
        let (client, sent, incoming) = pair();
        let worker = std::thread::spawn({
            let client = client.clone();
            move || client.send("Target.getTargets", json!({}), None)
        });
        let _ = sent_json(&sent);
        let _ = incoming.send(None);
        let error = worker.join().ok().and_then(Result::err).unwrap_or_default();
        assert!(error.contains("closed"), "{error}");
        assert!(!client.is_connected());
        assert!(client.send("Browser.getVersion", json!({}), None).is_err());
    }

    #[test]
    fn subscriptions_keep_every_matching_event_past_the_log_bound() {
        let (client, sent, incoming) = pair();
        let network = client.subscribe(|event| event.method.starts_with("Network."));
        let everything = client.subscribe(|_| true);
        let total = EVENT_LOG_LIMIT + 100;
        for index in 0..total {
            let method = if index % 2 == 0 {
                "Network.dataReceived"
            } else {
                "Page.lifecycleEvent"
            };
            let _ = incoming.send(Some(
                json!({"method": method, "params": {"index": index}}).to_string(),
            ));
        }
        // A command round trip is a barrier: the reader handles messages in order.
        let worker = std::thread::spawn({
            let client = client.clone();
            move || client.send("Fake.flush", json!({}), None)
        });
        let id = sent_json(&sent)["id"].as_u64().unwrap_or_default();
        let _ = incoming.send(Some(json!({"id": id, "result": {}}).to_string()));
        assert!(worker.join().ok().is_some_and(|result| result.is_ok()));

        assert_eq!(client.events_since(0).len(), EVENT_LOG_LIMIT);
        let all = everything.drain();
        assert_eq!(all.len(), total);
        assert!(all.windows(2).all(|pair| pair[0].seq + 1 == pair[1].seq));
        let kept = network.drain();
        assert_eq!(kept.len(), total / 2);
        assert_eq!(kept[0].params["index"], 0);
        assert!(network.drain().is_empty());
        assert!(!network.wait(Duration::from_millis(1)));

        let _ = incoming.send(Some(
            json!({"method": "Network.loadingFinished", "params": {}}).to_string(),
        ));
        assert!(network.wait(Duration::from_secs(5)));
        assert_eq!(network.drain().len(), 1);
        drop(everything);
        assert_eq!(client.shared.lock().subscribers.len(), 1);
        let cancelled = client.subscribe(|_| true);
        let waiter = std::thread::spawn({
            let cancel = cancelled.canceller();
            move || cancel.cancel()
        });
        assert!(!cancelled.wait(Duration::from_secs(5)));
        assert!(waiter.join().is_ok());
        assert!(!cancelled.is_active());
        assert!(network.is_active());
        let _ = incoming.send(None);
        assert!(!network.wait(Duration::from_secs(5)));
        assert!(network.is_closed());
    }
}
