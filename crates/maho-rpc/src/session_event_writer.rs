use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
pub const MAX_SHARED_STDIO_QUEUE_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_SHARED_STDIO_QUEUE_RECORDS: usize = 4096;
#[derive(Default)]
pub struct CloseResponseReservations {
    records: usize,
    bytes: usize,
    next_id: u64,
    pending: BTreeMap<u64, (usize, usize)>,
}
impl CloseResponseReservations {
    pub fn pending_size(&self) -> (usize, usize) {
        (self.records, self.bytes)
    }
    pub fn reserve(
        &mut self,
        session_id: &str,
        response: &Value,
        terminal: bool,
        buffered: (usize, usize),
    ) -> Result<Option<u64>, serde_json::Error> {
        let mut tagged = response.clone();
        tagged["sessionId"] = session_id.into();
        let records = if terminal { 2 } else { 1 };
        let bytes = crate::jsonl::serialize_json_line(&tagged)?.len()
            + if terminal {
                crate::jsonl::serialize_json_line(&serde_json::json!({"type":"session_closed","sessionId":session_id,"reason":"client_close"}))?.len()
            } else {
                0
            };
        if buffered.0 + self.records + records > MAX_SHARED_STDIO_QUEUE_RECORDS
            || buffered.1 + self.bytes + bytes > MAX_SHARED_STDIO_QUEUE_BYTES
        {
            return Ok(None);
        }
        let id = self.next_id;
        self.next_id += 1;
        self.pending.insert(id, (records, bytes));
        self.records += records;
        self.bytes += bytes;
        Ok(Some(id))
    }
    pub fn release(&mut self, id: u64) -> bool {
        let Some((records, bytes)) = self.pending.remove(&id) else {
            return false;
        };
        self.records -= records;
        self.bytes -= bytes;
        true
    }
}
fn compact_delta(value: &Value) -> Option<(&str, f64, &str)> {
    if value["type"] != "message_update" || value.get("message").is_none() {
        return None;
    }
    let event = &value["assistantMessageEvent"];
    let kind = event["type"].as_str()?;
    if !matches!(kind, "text_delta" | "thinking_delta" | "toolcall_delta") {
        return None;
    }
    Some((
        kind,
        event["contentIndex"].as_f64()?,
        event["delta"].as_str()?,
    ))
}
use crate::session_record_accounting::{QueueNode, SessionRecordAccounting};
/// One session's (or target's) records. Each node carries its frozen JSONL line and byte length
/// (senpi `session-record-accounting.ts`), so the buffered totals are O(1) and a record is serialized once.
#[derive(Default)]
pub struct RecordQueue {
    records: VecDeque<QueueNode>,
    // PERF-DIVERGENCE(senpi session-event-writer): upstream scans the queue linearly to find the
    // latest keyed record and clear superseded keys; we track each key's latest monotonic absolute
    // index relative to `head_offset` for O(1) lookup, pop, and barrier clears.
    latest_by_key: HashMap<String, usize>,
    head_offset: usize,
    accounting: SessionRecordAccounting,
}
impl RecordQueue {
    fn resize(&mut self, index: usize) {
        let _ = self.accounting.replace(&mut self.records[index]);
    }
    fn remove_at(&mut self, index: usize) {
        let len_before = self.records.len();
        let removed_abs = self.head_offset + index;
        if self.accounting.unlink(&mut self.records, index).is_none() {
            return;
        }
        if index == 0 {
            self.head_offset += 1;
        } else if index + 1 < len_before {
            for abs_idx in self.latest_by_key.values_mut() {
                if *abs_idx > removed_abs {
                    *abs_idx -= 1;
                }
            }
        }
        if self.records.is_empty() {
            debug_assert!(self.latest_by_key.is_empty());
            self.head_offset = 0;
        }
    }
    pub fn append(&mut self, value: Value) -> Result<(), serde_json::Error> {
        let line = crate::jsonl::serialize_json_line(&value)?;
        self.append_line(value, line);
        Ok(())
    }
    /// Retained records and their JSONL bytes.
    pub fn buffered(&self) -> (usize, usize) {
        (self.accounting.count, self.accounting.bytes)
    }
    /// `append` with the record's already-serialized JSONL line.
    fn append_line(&mut self, value: Value, line: String) {
        let key = if compact_delta(&value).is_some() {
            Some("message".to_owned())
        } else if value["type"] == "tool_execution_update" {
            value["toolCallId"].as_str().map(|id| format!("tool:{id}"))
        } else {
            None
        };
        if let Some(key) = &key {
            if let Some(abs_idx) = self.latest_by_key.remove(key)
                && let Some(index) = abs_idx.checked_sub(self.head_offset)
                && index < self.records.len()
            {
                if key == "message" {
                    self.records[index].value["message"] = Value::Null;
                    self.records[index].value["assistantMessageEvent"]["partial"] = Value::Null;
                    let mut merged_away = false;
                    if index > 0 {
                        // PERF-DIVERGENCE(senpi session-event-writer): upstream allocates a new
                        // concatenated string and re-serializes the entire accumulated record on
                        // every coalesced delta; we append in place via `push_str` and update
                        // `byte_length` / `accounting.bytes` in O(|delta|) without re-serializing
                        // until `pop_node()`.
                        let (first, second) = self.records.as_mut_slices();
                        let (prev, curr) = if index < first.len() {
                            let (left, right) = first.split_at_mut(index);
                            (&mut left[index - 1], &mut right[0])
                        } else if index == first.len() {
                            (&mut first[index - 1], &mut second[0])
                        } else {
                            let s_idx = index - first.len();
                            let (left, right) = second.split_at_mut(s_idx);
                            (&mut left[s_idx - 1], &mut right[0])
                        };
                        let merge_delta = {
                            let current = compact_delta(&curr.value);
                            let previous = compact_delta(&prev.value);
                            if let (
                                Some((kind, content, delta)),
                                Some((previous_kind, previous_content, _)),
                            ) = (current, previous)
                                && prev.value["message"].is_null()
                                && kind == previous_kind
                                && content == previous_content
                            {
                                Some((
                                    delta,
                                    crate::session_record_accounting::json_escaped_str_len(delta),
                                ))
                            } else {
                                None
                            }
                        };
                        if let Some((delta, delta_bytes)) = merge_delta
                            && let Some(Value::String(previous_delta)) = prev
                                .value
                                .get_mut("assistantMessageEvent")
                                .and_then(|event| event.get_mut("delta"))
                        {
                            previous_delta.push_str(delta);
                            self.accounting.add_delta_bytes(prev, delta_bytes);
                            merged_away = true;
                        }
                    }
                    if merged_away {
                        self.remove_at(index);
                    } else {
                        self.resize(index);
                        self.records[index].key = None;
                    }
                } else {
                    self.remove_at(index);
                }
            }
            let new_abs = self.head_offset + self.records.len();
            self.latest_by_key.insert(key.clone(), new_abs);
        } else {
            self.latest_by_key.clear();
        }
        self.accounting
            .append_line(&mut self.records, value, line, key);
    }
    pub fn pop(&mut self) -> Option<Value> {
        self.pop_node().map(|node| node.value)
    }
    fn pop_node(&mut self) -> Option<QueueNode> {
        let mut node = self.accounting.unlink(&mut self.records, 0)?;
        let popped_abs = self.head_offset;
        self.head_offset += 1;
        if let Some(key) = &node.key
            && self.latest_by_key.get(key) == Some(&popped_abs)
        {
            self.latest_by_key.remove(key);
        }
        if self.records.is_empty() {
            debug_assert!(self.latest_by_key.is_empty());
            self.head_offset = 0;
        }
        let _ = node.ensure_line();
        Some(node)
    }
}
#[derive(Default)]
pub struct SessionRecordScheduler {
    queues: BTreeMap<(Option<String>, String), RecordQueue>,
    ready: VecDeque<(Option<String>, String)>,
    in_flight: Option<(Option<String>, String)>,
    in_flight_bytes: usize,
    reservations: CloseResponseReservations,
    sealed: BTreeSet<String>,
    retained: SessionRecordAccounting,
}
pub struct SessionWriterActor {
    /// Receivers of the internal structured lane (senpi `structuredLanes`); never a legacy destination.
    pub structured_lanes: crate::session_structured_lanes::SessionStructuredLanes,
    scheduler: std::sync::Arc<std::sync::Mutex<SessionRecordScheduler>>,
    changed: std::sync::Arc<tokio::sync::Notify>,
    state: tokio::sync::watch::Sender<Result<bool, String>>,
    task: tokio::task::JoinHandle<()>,
}
impl SessionWriterActor {
    pub fn new(mut writer: impl tokio::io::AsyncWrite + Unpin + Send + 'static) -> Self {
        use tokio::io::AsyncWriteExt;
        let scheduler =
            std::sync::Arc::new(std::sync::Mutex::new(SessionRecordScheduler::default()));
        let changed = std::sync::Arc::new(tokio::sync::Notify::new());
        let (state, _) = tokio::sync::watch::channel(Ok(true));
        let pending = scheduler.clone();
        let wake = changed.clone();
        let status = state.clone();
        let task = tokio::spawn(async move {
            loop {
                let notified = wake.notified();
                let record = {
                    let mut queue = pending
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let record = queue.next_node();
                    if record.is_none() {
                        let _ = status.send_replace(Ok(true));
                    }
                    record
                };
                let Some((_, record)) = record else {
                    notified.await;
                    continue;
                };
                let result = async {
                    writer.write_all(record.line.as_bytes()).await?;
                    writer.flush().await
                }
                .await;
                if let Err(error) = result {
                    let _queue = pending
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let _ = status.send_replace(Err(error.to_string()));
                    return;
                }
                pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .acknowledge_write();
            }
        });
        Self {
            structured_lanes: Default::default(),
            scheduler,
            changed,
            state,
            task,
        }
    }
    pub fn enqueue(&self, session_id: &str, mut value: Value) -> Result<(), String> {
        // Lifecycle copies are stamped where the host enqueues them (senpi `observeLifecycleDelivery`).
        crate::lifecycle_delivery::observe_lifecycle_delivery(&mut value);
        let mut scheduler = self
            .scheduler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.state.borrow().clone()?;
        let line = crate::jsonl::serialize_json_line(&value).map_err(|error| error.to_string())?;
        let (records, bytes) = scheduler.buffered_size();
        let (reserved_records, reserved_bytes) = scheduler.reservations.pending_size();
        if scheduler.sealed.contains(session_id) {
            return Ok(());
        }
        if records + reserved_records >= MAX_SHARED_STDIO_QUEUE_RECORDS
            || bytes + reserved_bytes + line.len() > MAX_SHARED_STDIO_QUEUE_BYTES
        {
            return Err("session_output_overflow, resync required".into());
        }
        scheduler.enqueue_line(session_id, value, line);
        let _ = self.state.send_replace(Ok(false));
        self.changed.notify_one();
        Ok(())
    }
    pub fn reserve_close_response(
        &self,
        session_id: &str,
        response: &Value,
        terminal: bool,
    ) -> Result<Option<u64>, String> {
        let mut scheduler = self
            .scheduler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.state.borrow().clone()?;
        let buffered = scheduler.buffered_size();
        scheduler
            .reservations
            .reserve(session_id, response, terminal, buffered)
            .map_err(|error| error.to_string())
    }
    pub fn release_close_response(&self, id: u64) {
        self.scheduler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .reservations
            .release(id);
    }
    /// senpi `isSessionSealed`: the writer accepts no further output for this session.
    pub fn is_session_sealed(&self, session_id: &str) -> bool {
        self.scheduler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sealed
            .contains(session_id)
    }
    /// senpi `registerAcceptance`: a sealed session takes no new lane.
    pub fn register_acceptance(
        &self,
        fanout: &std::sync::Mutex<crate::session_event_fanout::SessionEventFanout>,
        session_id: &str,
        lane: crate::session_registry::SharedAcceptanceLane,
    ) {
        if self.is_session_sealed(session_id) {
            return;
        }
        let lanes = std::sync::Arc::clone(
            &fanout
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .acceptance,
        );
        lanes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(session_id.to_owned(), lane);
    }
    pub fn forget_session(&self, session_id: &str) {
        self.scheduler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sealed
            .remove(session_id);
    }
    pub fn complete_close_response(
        &self,
        id: u64,
        session_id: &str,
        mut response: Value,
        terminal: bool,
        reason: Option<&str>,
    ) -> Result<(), String> {
        let mut scheduler = self
            .scheduler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.state.borrow().clone()?;
        if !scheduler.reservations.release(id) {
            return Ok(());
        }
        // A terminal close racing an overflow/park seal does not re-seal: only the closed response is appended.
        if terminal && scheduler.sealed.insert(session_id.into()) {
            let mut lifecycle = serde_json::json!({"type":"session_closed","sessionId":session_id});
            if let Some(reason) = reason {
                lifecycle["reason"] = reason.into();
            }
            scheduler
                .enqueue(session_id, None, lifecycle)
                .map_err(|error| error.to_string())?;
        }
        response["sessionId"] = session_id.into();
        scheduler
            .enqueue(session_id, None, response)
            .map_err(|error| error.to_string())?;
        let _ = self.state.send_replace(Ok(false));
        self.changed.notify_one();
        Ok(())
    }
    /// senpi `bufferedRecordCount` / `bufferedByteLength`: queued records plus the one being written, O(1).
    pub fn buffered_size(&self) -> (usize, usize) {
        self.scheduler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .buffered_size()
    }
    pub async fn flush(&self) -> Result<(), String> {
        let mut state = self.state.subscribe();
        loop {
            if state.borrow_and_update().clone()? {
                return Ok(());
            }
            state.changed().await.map_err(|error| error.to_string())?;
        }
    }
}
impl Drop for SessionWriterActor {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl SessionRecordScheduler {
    /// Retained totals plus the in-flight record; O(1) (senpi `bufferedRecordCount` / `bufferedByteLength`).
    pub fn buffered_size(&self) -> (usize, usize) {
        (
            self.retained.count + usize::from(self.in_flight.is_some()),
            self.retained.bytes + self.in_flight_bytes,
        )
    }
    pub async fn drain(
        &mut self,
        writer: &mut (impl tokio::io::AsyncWrite + Unpin),
    ) -> std::io::Result<()> {
        use tokio::io::AsyncWriteExt;
        while let Some((_, node)) = self.next_node() {
            writer.write_all(node.line.as_bytes()).await?;
            writer.flush().await?;
            self.acknowledge_write();
        }
        Ok(())
    }
    /// A record that cannot serialize is refused with the serializer error, never queued as an empty line.
    pub fn enqueue(
        &mut self,
        session_id: &str,
        target_id: Option<&str>,
        value: Value,
    ) -> Result<(), serde_json::Error> {
        let line = crate::jsonl::serialize_json_line(&value)?;
        self.enqueue_keyed(
            (target_id.map(str::to_owned), session_id.to_owned()),
            value,
            line,
        );
        Ok(())
    }
    /// Untargeted `enqueue` reusing the line the caller already serialized for its overflow check.
    fn enqueue_line(&mut self, session_id: &str, value: Value, line: String) {
        self.enqueue_keyed((None, session_id.to_owned()), value, line);
    }
    fn enqueue_keyed(&mut self, key: (Option<String>, String), value: Value, line: String) {
        let queue = self.queues.entry(key.clone()).or_default();
        let before = queue.buffered();
        queue.append_line(value, line);
        let after = queue.buffered();
        // A tool replacement or delta merge can shrink the queue: the totals move by the queue's own delta.
        self.retained.count = self.retained.count + after.0 - before.0;
        self.retained.bytes = self.retained.bytes + after.1 - before.1;
        if self.in_flight.as_ref() != Some(&key) && !self.ready.contains(&key) {
            self.ready.push_back(key);
        }
    }
    pub fn next_record(&mut self) -> Option<(Option<String>, Value)> {
        self.next_node().map(|(target, node)| (target, node.value))
    }
    fn next_node(&mut self) -> Option<(Option<String>, QueueNode)> {
        if self.in_flight.is_some() {
            return None;
        }
        let key = self.ready.pop_front()?;
        let node = self.queues.get_mut(&key)?.pop_node()?;
        self.retained.count -= 1;
        self.retained.bytes -= node.byte_length;
        self.in_flight_bytes = node.byte_length;
        self.in_flight = Some(key.clone());
        Some((key.0, node))
    }
    pub fn acknowledge_write(&mut self) {
        let Some(key) = self.in_flight.take() else {
            return;
        };
        self.in_flight_bytes = 0;
        if self
            .queues
            .get(&key)
            .is_some_and(|queue| !queue.records.is_empty())
        {
            self.ready.push_back(key);
        } else {
            self.queues.remove(&key);
        }
    }
}
/// The writer's MCP presenter integration (senpi `SessionEventWriter` presenter state): one authority when the
/// deployment enables presenters, a presenter connection per registered RPC connection, and one private form
/// binding per session. Private records bypass event queues, snapshots, mirrors, replay and overflow previews.
#[derive(Default)]
pub struct SessionMcpPresenters {
    authority: std::sync::OnceLock<crate::mcp_presenter_authority::McpPresenterAuthority>,
    connections:
        std::sync::Mutex<BTreeMap<String, crate::mcp_presenter_authority::McpPresenterConnection>>,
    bindings:
        std::sync::Mutex<BTreeMap<String, std::sync::Arc<crate::mcp_form_types::McpFormBinding>>>,
}
/// Who answers the connection's raw writes: `false` when the connection is gone or its write failed.
pub type PresenterSend = std::sync::Arc<dyn Fn(&Value) -> bool + Send + Sync>;
fn guard<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
impl SessionMcpPresenters {
    /// Deployment switch. Ordinary RPC behavior is unchanged unless the host explicitly enables it.
    pub fn enable(&self) -> crate::mcp_presenter_authority::McpPresenterAuthority {
        self.authority.get_or_init(Default::default).clone()
    }
    /// senpi `mcpPresenters`.
    pub fn authority(&self) -> Option<&crate::mcp_presenter_authority::McpPresenterAuthority> {
        self.authority.get()
    }
    pub fn enabled(&self) -> bool {
        self.authority.get().is_some()
    }
    pub fn connection(
        &self,
        id: &str,
    ) -> Option<crate::mcp_presenter_authority::McpPresenterConnection> {
        guard(&self.connections).get(id).cloned()
    }
    pub fn find_connection(
        &self,
        nonce: &str,
    ) -> Option<crate::mcp_presenter_authority::McpPresenterConnection> {
        guard(&self.connections)
            .values()
            .find(|connection| connection.nonce == nonce)
            .cloned()
    }
    pub fn binding(
        &self,
        session_id: &str,
    ) -> Option<std::sync::Arc<crate::mcp_form_types::McpFormBinding>> {
        guard(&self.bindings).get(session_id).cloned()
    }
    /// senpi `bindMcpForms`: binds the session, attaches every connection already attached to it, and registers the
    /// private forms for the durable session. `None` when presenters are off.
    pub fn bind(
        &self,
        session_id: &str,
        durable_id: &str,
        admit: std::sync::Arc<dyn Fn() + Send + Sync>,
        attached: &[String],
    ) -> Option<McpFormsUnbind> {
        let authority = self.authority.get()?;
        let binding = authority.bind(session_id, durable_id, admit);
        guard(&self.bindings).insert(session_id.to_owned(), std::sync::Arc::clone(&binding));
        for id in attached {
            if let Some(connection) = self.connection(id) {
                authority.attach(&connection, &binding);
            }
        }
        let registration = crate::mcp_form_types::bind_private_mcp_forms(
            durable_id,
            std::sync::Arc::clone(&binding),
        );
        Some(McpFormsUnbind {
            session_id: session_id.to_owned(),
            binding,
            _registration: registration,
        })
    }
    /// The per-connection presenter (senpi `registerConnection` presenter half); a previous one is detached first.
    pub fn register_connection(&self, id: &str, send: PresenterSend) {
        if let Some(previous) = guard(&self.connections).remove(id)
            && let Some(authority) = self.authority.get()
        {
            authority.detach(&previous, None);
        }
        if let Some(authority) = self.authority.get() {
            let connection = authority.connect(id, send);
            guard(&self.connections).insert(id.to_owned(), connection);
        }
    }
    pub fn unregister_connection(&self, id: &str) {
        let connection = guard(&self.connections).remove(id);
        if let (Some(connection), Some(authority)) = (connection, self.authority.get()) {
            authority.detach(&connection, None);
        }
    }
    pub fn attach(&self, id: &str, session_id: &str) {
        if let (Some(authority), Some(connection), Some(binding)) = (
            self.authority.get(),
            self.connection(id),
            self.binding(session_id),
        ) {
            authority.attach(&connection, &binding);
        }
    }
    pub fn detach(&self, id: &str, session_id: &str) {
        if let (Some(authority), Some(connection), Some(binding)) = (
            self.authority.get(),
            self.connection(id),
            self.binding(session_id),
        ) {
            authority.detach(&connection, Some(binding.id));
        }
    }
    /// A connection whose capabilities lack `interactive_user` + `mcp_form_presenter_v1` loses its grants.
    pub fn capabilities_changed(&self, id: &str, capabilities: &[String]) {
        let presents = capabilities.iter().any(|value| value == "interactive_user")
            && capabilities
                .iter()
                .any(|value| value == crate::host_capabilities::MCP_FORM_PRESENTER_CAPABILITY);
        if !presents
            && let (Some(authority), Some(connection)) = (self.authority.get(), self.connection(id))
        {
            authority.withdraw(&connection);
        }
    }
    /// A sealed or closed session's binding is disposed (senpi `closeSession` / `sealLifecycle`).
    pub fn dispose_session(&self, session_id: &str) {
        let binding = guard(&self.bindings).remove(session_id);
        if let Some(binding) = binding {
            binding.dispose();
        }
    }
    /// senpi `handleMcpForm`: `None` when presenters are off or the record is not private; otherwise the
    /// `mcp_form_reply` to write raw to the sending connection (outside queues, snapshots and replay).
    pub fn handle(&self, value: &Value, connection: Option<&str>) -> Option<Value> {
        let authority = self.authority.get()?;
        let kind = value.get("type").and_then(Value::as_str)?;
        if !kind.starts_with("mcp_form_") && kind != "mcp_presenter_context" {
            return None;
        }
        let sender = connection.and_then(|id| self.connection(id));
        let reply = if kind == "mcp_presenter_context" {
            let context = match (value.get("sessionId").and_then(Value::as_str), &sender) {
                (Some(session_id), Some(sender)) => {
                    authority.connection_context(sender, session_id)
                }
                _ => None,
            };
            match context {
                Some(context) => serde_json::json!({"ok":true,"context":context.to_value()}),
                None => {
                    serde_json::json!({"error":crate::mcp_presenter_authority::PRESENTER_NOT_AUTHORIZED})
                }
            }
        } else {
            match &sender {
                Some(sender) => authority.receive(sender, value).to_value(),
                None => {
                    serde_json::json!({"error":crate::mcp_presenter_authority::PRESENTER_NOT_AUTHORIZED})
                }
            }
        };
        let mut answer = serde_json::json!({"type":"mcp_form_reply"});
        if let Some(id) = value.get("id").filter(|id| id.is_string()) {
            answer["id"] = id.clone();
        }
        if let (Some(answer), Some(reply)) = (answer.as_object_mut(), reply.as_object()) {
            answer.extend(reply.clone());
        }
        Some(answer)
    }
    /// A raw reply write failed: the sender loses its presenter state (senpi `catch { detach(sender) }`).
    pub fn reply_failed(&self, id: &str) {
        if let (Some(authority), Some(connection)) = (self.authority.get(), self.connection(id)) {
            authority.detach(&connection, None);
        }
    }
}
/// What `bindMcpForms` returns: disposing the binding and forgetting it unless a newer one replaced it.
pub struct McpFormsUnbind {
    session_id: String,
    binding: std::sync::Arc<crate::mcp_form_types::McpFormBinding>,
    _registration: crate::mcp_form_types::PrivateFormsRegistration,
}
impl McpFormsUnbind {
    pub fn binding(&self) -> &std::sync::Arc<crate::mcp_form_types::McpFormBinding> {
        &self.binding
    }
    pub fn unbind(self, presenters: &SessionMcpPresenters) {
        self.binding.dispose();
        let mut bindings = guard(&presenters.bindings);
        if bindings
            .get(&self.session_id)
            .is_some_and(|current| current.id == self.binding.id)
        {
            bindings.remove(&self.session_id);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn delta(text: &str) -> Value {
        json!({"type":"message_update","message":{"content":text},"assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":text,"partial":{}}})
    }
    #[test]
    fn compact_snapshots_merge_deltas_but_keep_latest_full() {
        let mut queue = RecordQueue::default();
        queue.append(delta("a")).unwrap();
        queue.append(delta("b")).unwrap();
        queue.append(delta("c")).unwrap();
        let first = queue.pop().unwrap();
        assert!(first["message"].is_null());
        assert_eq!(first["assistantMessageEvent"]["delta"], "ab");
        assert_eq!(queue.pop().unwrap()["message"]["content"], "c");
        assert!(queue.pop().is_none());
    }
    #[test]
    fn ordering_barrier_prevents_compaction_across_response() {
        let mut queue = RecordQueue::default();
        queue.append(delta("a")).unwrap();
        queue.append(json!({"type":"response"})).unwrap();
        queue.append(delta("b")).unwrap();
        assert!(!queue.pop().unwrap()["message"].is_null());
        assert_eq!(queue.pop().unwrap()["type"], "response");
        assert_eq!(queue.pop().unwrap()["assistantMessageEvent"]["delta"], "b");
    }
    #[test]
    fn incomplete_delta_is_an_ordering_barrier_for_snapshots_and_tool_updates() {
        let mut queue = RecordQueue::default();
        let mut incomplete = delta("incomplete");
        incomplete["assistantMessageEvent"]
            .as_object_mut()
            .unwrap()
            .remove("contentIndex");
        let before = delta("before");
        let after = delta("after");
        let tool_before = json!({"type":"tool_execution_update","toolCallId":"t","value":1});
        let tool_after = json!({"type":"tool_execution_update","toolCallId":"t","value":2});
        let expected = [before, tool_before, incomplete, tool_after, after];
        for record in &expected {
            queue.append(record.clone()).unwrap();
        }
        for record in expected {
            assert_eq!(queue.pop(), Some(record));
        }
        assert!(queue.pop().is_none());
    }
    #[test]
    fn tool_updates_replace_only_same_key_until_barrier() {
        let mut queue = RecordQueue::default();
        queue
            .append(json!({"type":"tool_execution_update","toolCallId":"t","value":1}))
            .unwrap();
        queue
            .append(json!({"type":"tool_execution_update","toolCallId":"t","value":2}))
            .unwrap();
        assert_eq!(queue.pop().unwrap()["value"], 2);
        assert!(queue.pop().is_none());
    }
    #[test]
    fn scheduler_round_robins_only_after_current_record_drains() {
        let mut scheduler = SessionRecordScheduler::default();
        scheduler.enqueue("a", None, json!({"n":1})).unwrap();
        scheduler.enqueue("a", None, json!({"n":2})).unwrap();
        scheduler.enqueue("b", None, json!({"n":3})).unwrap();
        assert_eq!(scheduler.next_record().unwrap().1["n"], 1);
        assert!(scheduler.next_record().is_none());
        scheduler.enqueue("a", None, json!({"n":4})).unwrap();
        scheduler.acknowledge_write();
        assert_eq!(scheduler.next_record().unwrap().1["n"], 3);
        scheduler.acknowledge_write();
        assert_eq!(scheduler.next_record().unwrap().1["n"], 2);
        scheduler.acknowledge_write();
        assert_eq!(scheduler.next_record().unwrap().1["n"], 4);
        scheduler.acknowledge_write();
        assert!(scheduler.next_record().is_none());
    }
    /// 3913-writer-accounting "walks only a linear number of bytes during a 3000-record burst": the totals are kept
    /// per node, never re-summed, and drain to zero.
    #[tokio::test]
    async fn a_burst_keeps_running_totals_that_drain_to_zero() {
        let mut scheduler = SessionRecordScheduler::default();
        let mut expected = 0;
        for index in 0..3000 {
            let record = json!({"type":"event","index":index});
            expected += crate::jsonl::serialize_json_line(&record).unwrap().len();
            scheduler.enqueue("session", None, record).unwrap();
        }
        assert_eq!(scheduler.buffered_size(), (3000, expected));
        let mut sink = Vec::new();
        scheduler.drain(&mut sink).await.unwrap();
        assert_eq!(sink.len(), expected);
        assert_eq!(scheduler.buffered_size(), (0, 0));
    }
    /// 3913-writer-accounting "keeps byte totals exact through tool replacement and delta merging".
    #[tokio::test]
    async fn byte_totals_stay_exact_through_tool_replacement_and_delta_merging() {
        let mut scheduler = SessionRecordScheduler::default();
        for index in 0..20 {
            scheduler.enqueue("session",None,json!({"type":"tool_execution_update","toolCallId":"tool","partialResult":"é".repeat(index)})).unwrap();
            scheduler.enqueue("session",None,json!({"type":"message_update","message":{"text":"é".repeat(index)},"assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"é","partial":{}}})).unwrap();
        }
        let (count, bytes) = scheduler.buffered_size();
        let mut sink = Vec::new();
        scheduler.drain(&mut sink).await.unwrap();
        assert_eq!(bytes, sink.len());
        assert_eq!(count, String::from_utf8(sink).unwrap().lines().count());
        assert_eq!(scheduler.buffered_size(), (0, 0));
    }
    /// 3913-sealed-reattach / 3913-writer-accounting "delivers an admitted close response even when overflow already
    /// sealed the handle": a terminal close on a sealed session appends only its response, never a second seal.
    #[tokio::test]
    async fn an_admitted_close_on_a_sealed_session_appends_only_its_response() {
        use tokio::io::AsyncReadExt;
        let (writer, mut reader) = tokio::io::duplex(64 * 1024);
        let actor = SessionWriterActor::new(writer);
        let first = json!({"type":"response","command":"close_session","success":false});
        let id = actor
            .reserve_close_response("session", &first, true)
            .unwrap()
            .unwrap();
        actor
            .complete_close_response(id, "session", first.clone(), true, Some("client_close"))
            .unwrap();
        assert!(actor.is_session_sealed("session"));
        let reply =
            json!({"id":"close","type":"response","command":"close_session","success":true});
        let id = actor
            .reserve_close_response("session", &reply, true)
            .unwrap()
            .unwrap();
        actor
            .complete_close_response(id, "session", reply, true, Some("client_close"))
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), actor.flush())
            .await
            .unwrap()
            .unwrap();
        drop(actor);
        let mut wire = String::new();
        reader.read_to_string(&mut wire).await.unwrap();
        let records = wire
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            records
                .iter()
                .filter(|record| record["type"] == "session_closed")
                .count(),
            1
        );
        assert_eq!(
            records.last(),
            Some(
                &json!({"sessionId":"session","id":"close","type":"response","command":"close_session","success":true})
            )
        );
    }
    #[test]
    fn presenters_answer_private_records_only_when_enabled_and_withdraw_on_capability_loss() {
        let presenters = SessionMcpPresenters::default();
        assert_eq!(
            presenters.handle(&json!({"type":"mcp_form_sync","id":"1"}), Some("c")),
            None
        );
        presenters.enable();
        presenters.register_connection("c", std::sync::Arc::new(|_| true));
        let unbind = presenters
            .bind(
                "s",
                "durable-writer-test",
                std::sync::Arc::new(|| {}),
                &["c".to_owned()],
            )
            .unwrap();
        let context = presenters
            .handle(
                &json!({"type":"mcp_presenter_context","id":"2","sessionId":"s"}),
                Some("c"),
            )
            .unwrap();
        assert_eq!(context["type"], "mcp_form_reply");
        assert_eq!(context["id"], "2");
        assert_eq!(context["ok"], true);
        assert_eq!(
            context["context"]["bindingEpoch"],
            unbind.binding().epoch.as_str()
        );
        assert_eq!(
            presenters
                .handle(
                    &json!({"type":"mcp_form_sync","id":"3","sessionId":"s"}),
                    Some("c")
                )
                .unwrap()["error"],
            "presenter_not_authorized"
        );
        assert_eq!(
            presenters.handle(&json!({"type":"get_state"}), Some("c")),
            None
        );
        let authority = presenters.authority().unwrap().clone();
        let owner = authority.enroll(None);
        let connection = presenters.connection("c").unwrap();
        let registration = owner
            .register(
                unbind.binding(),
                &connection,
                crate::mcp_form_types::McpPresenterKind::Desktop,
            )
            .unwrap();
        owner.acquire(&registration).unwrap();
        assert!(unbind.binding().capture().is_some());
        presenters.capabilities_changed("c", &["interactive_user".to_owned()]);
        assert!(unbind.binding().capture().is_none());
        assert!(crate::mcp_form_types::private_mcp_forms("durable-writer-test").is_some());
        unbind.unbind(&presenters);
        assert!(presenters.binding("s").is_none());
        assert!(crate::mcp_form_types::private_mcp_forms("durable-writer-test").is_none());
    }

    #[test]
    fn coalescing_byte_accounting_and_wire_parity_step_by_step_all_escapes() {
        let mut queue = RecordQueue::default();
        let mut payloads = Vec::new();
        for b in 0u8..=0x1f {
            payloads.push(format!("c{b:02x}:{}", b as char));
        }
        payloads.extend([
            "quote\"here".to_owned(),
            "back\\slash\\".to_owned(),
            "multi\nline\r\ntab\t\x08\x0c".to_owned(),
            "del\x7fchar".to_owned(),
            "日本語と한국어".to_owned(),
            "emoji🚀✨👨‍👩‍👧‍👦".to_owned(),
            "sep\u{2028}and\u{2029}".to_owned(),
            String::new(),
        ]);

        let assert_exact_accounting = |q: &RecordQueue| {
            let eager_bytes: usize = q
                .records
                .iter()
                .map(|node| {
                    crate::jsonl::serialize_json_line(&node.value)
                        .expect("serialize")
                        .len()
                })
                .sum();
            assert_eq!(q.buffered(), (q.records.len(), eager_bytes));
        };

        for (i, text) in payloads.iter().enumerate() {
            let record = json!({
                "type": "message_update",
                "message": { "content": text },
                "assistantMessageEvent": {
                    "type": "text_delta",
                    "contentIndex": 0,
                    "delta": text,
                    "partial": { "idx": i }
                }
            });
            queue.append(record).expect("append");
            assert_exact_accounting(&queue);
        }

        // Switch kind and contentIndex to verify non-coalescing transitions stay exact.
        for (kind, idx, text) in [
            ("thinking_delta", 0, "think\"1\n"),
            ("thinking_delta", 0, "think\\2\x00"),
            ("thinking_delta", 1, "think_idx1_日本語"),
            ("toolcall_delta", 1, "tool\"call\x1f🚀"),
            ("toolcall_delta", 1, "tool_part2\t"),
        ] {
            let record = json!({
                "type": "message_update",
                "message": { "content": text },
                "assistantMessageEvent": {
                    "type": kind,
                    "contentIndex": idx,
                    "delta": text,
                    "partial": {}
                }
            });
            queue.append(record).expect("append");
            assert_exact_accounting(&queue);
        }

        let mut drained = Vec::new();
        while let Some(node) = queue.pop_node() {
            assert!(!node.dirty);
            let eager = crate::jsonl::serialize_json_line(&node.value).expect("serialize");
            assert_eq!(node.line, eager);
            assert_eq!(node.byte_length, eager.len());
            drained.push(node);
            assert_exact_accounting(&queue);
        }
        assert_eq!(queue.buffered(), (0, 0));
        let expected_text: String = payloads.into_iter().collect();
        assert_eq!(
            drained[0].value["assistantMessageEvent"]["delta"].as_str(),
            Some(expected_text.as_str())
        );
    }

    #[test]
    fn backpressured_streaming_10k_deltas_exact_wire_and_step_accounting() {
        let mut queue = RecordQueue::default();
        // Advance VecDeque head/tail so the ring buffer wraps across both slices during coalescing.
        for i in 0..7 {
            queue
                .append(json!({ "type": "warmup", "i": i }))
                .expect("warmup");
            let _ = queue.pop_node();
        }

        let mut corpus = vec![
            "\"quoted\"\\path\\".to_owned(),
            "line1\nline2\r\ntab\t\x08\x0c".to_owned(),
            "日本語テスト한국어".to_owned(),
            "emoji🔥🚀✨".to_owned(),
        ];
        for b in 0u8..=0x1f {
            corpus.push(format!("ctrl_{b:02x}_{}", b as char));
        }

        let total = 10_000usize;
        let mut expected_accumulated = String::new();
        let mut expected_merged_bytes = 0usize;
        let mut expected_last_record = Value::Null;

        for i in 0..total {
            let chunk = &corpus[i % corpus.len()];
            let record = json!({
                "type": "message_update",
                "message": { "role": "assistant", "seq": i, "content": chunk },
                "assistantMessageEvent": {
                    "type": "text_delta",
                    "contentIndex": 0,
                    "delta": chunk,
                    "partial": { "seq": i }
                }
            });
            let full_line_len = crate::jsonl::serialize_json_line(&record)
                .expect("serialize")
                .len();

            if i == 0 {
                let mut demoted = record.clone();
                demoted["message"] = Value::Null;
                demoted["assistantMessageEvent"]["partial"] = Value::Null;
                expected_merged_bytes = crate::jsonl::serialize_json_line(&demoted)
                    .expect("serialize")
                    .len();
            } else if i >= 2 {
                let prev_chunk = &corpus[(i - 1) % corpus.len()];
                expected_merged_bytes +=
                    crate::session_record_accounting::json_escaped_str_len(prev_chunk);
            }

            if i < total - 1 {
                expected_accumulated.push_str(chunk);
            } else {
                expected_last_record = record.clone();
            }

            queue.append(record).expect("append");
            if i == 0 {
                assert_eq!(queue.buffered(), (1, full_line_len));
            } else {
                assert_eq!(queue.buffered(), (2, expected_merged_bytes + full_line_len));
            }
        }

        // Verify exact final buffered bytes before popping matches eager serialization.
        let expected_merged_value = json!({
            "type": "message_update",
            "message": Value::Null,
            "assistantMessageEvent": {
                "type": "text_delta",
                "contentIndex": 0,
                "delta": expected_accumulated,
                "partial": Value::Null
            }
        });
        let expected_merged_line =
            crate::jsonl::serialize_json_line(&expected_merged_value).expect("serialize");
        let expected_last_line =
            crate::jsonl::serialize_json_line(&expected_last_record).expect("serialize");
        assert_eq!(
            queue.buffered(),
            (2, expected_merged_line.len() + expected_last_line.len())
        );

        let first = queue.pop_node().expect("first");
        assert!(!first.dirty);
        assert_eq!(first.line, expected_merged_line);
        assert_eq!(first.byte_length, expected_merged_line.len());

        let second = queue.pop_node().expect("second");
        assert!(!second.dirty);
        assert_eq!(second.line, expected_last_line);
        assert_eq!(second.byte_length, expected_last_line.len());

        assert!(queue.pop_node().is_none());
        assert_eq!(queue.buffered(), (0, 0));
    }

    #[test]
    fn interleaved_non_keyed_barriers_and_multi_tool_supersession() {
        let mut queue = RecordQueue::default();
        let assert_exact = |q: &RecordQueue| {
            let eager: usize = q
                .records
                .iter()
                .map(|n| {
                    crate::jsonl::serialize_json_line(&n.value)
                        .expect("serialize")
                        .len()
                })
                .sum();
            assert_eq!(q.buffered(), (q.records.len(), eager));
        };

        // Tool t1 (idx 0), message d1 (idx 1), tool t2 (idx 2)
        queue
            .append(json!({"type":"tool_execution_update","toolCallId":"t1","seq":1}))
            .expect("t1-1");
        assert_exact(&queue);
        queue.append(delta("d1")).expect("d1");
        assert_exact(&queue);
        queue
            .append(json!({"type":"tool_execution_update","toolCallId":"t2","seq":1}))
            .expect("t2-1");
        assert_exact(&queue);

        // Supersede t1 at index 0 (tests index == 0 removal shifting head_offset)
        queue
            .append(json!({"type":"tool_execution_update","toolCallId":"t1","seq":2}))
            .expect("t1-2");
        assert_exact(&queue);

        // Supersede t2 in the middle (tests 0 < index < len - 1 middle removal)
        queue
            .append(json!({"type":"tool_execution_update","toolCallId":"t2","seq":2}))
            .expect("t2-2");
        assert_exact(&queue);

        // Demote d1 and push d2, then d3 (coalesces d2 into d1? No, d1 is at 0, d2 at 3, d3 merges with d2!)
        queue.append(delta("d2")).expect("d2");
        assert_exact(&queue);
        queue.append(delta("d3")).expect("d3");
        assert_exact(&queue);
        queue.append(delta("d4")).expect("d4");
        assert_exact(&queue);

        // Non-keyed ordering barrier clears latest_by_key
        queue
            .append(json!({"type":"response","id":"r1"}))
            .expect("barrier");
        assert_exact(&queue);

        // Pop 2 records while queue is non-empty (advances head_offset)
        let p0 = queue.pop_node().expect("p0");
        assert!(p0.value["message"].is_null());
        assert_eq!(p0.value["assistantMessageEvent"]["delta"], "d1");
        assert_exact(&queue);

        let p1 = queue.pop_node().expect("p1");
        assert_eq!(p1.value["toolCallId"], "t1");
        assert_eq!(p1.value["seq"], 2);
        assert_exact(&queue);

        // Post-barrier deltas & tools do not merge across the barrier
        queue
            .append(json!({"type":"tool_execution_update","toolCallId":"t2","seq":3}))
            .expect("t2-3");
        queue.append(delta("after1")).expect("after1");
        queue.append(delta("after2")).expect("after2");
        queue.append(delta("after3")).expect("after3");
        assert_exact(&queue);

        let mut remaining = Vec::new();
        while let Some(node) = queue.pop_node() {
            let eager = crate::jsonl::serialize_json_line(&node.value).expect("serialize");
            assert_eq!(node.line, eager);
            remaining.push(node.value);
            assert_exact(&queue);
        }
        assert_eq!(queue.buffered(), (0, 0));

        // Expected remaining: t2(seq=2), merged(d2d3), full(d4), response(r1), t2(seq=3), merged(after1after2), full(after3)
        assert_eq!(remaining.len(), 7);
        assert_eq!(remaining[0]["toolCallId"], "t2");
        assert_eq!(remaining[0]["seq"], 2);
        assert!(remaining[1]["message"].is_null());
        assert_eq!(remaining[1]["assistantMessageEvent"]["delta"], "d2d3");
        assert_eq!(remaining[2]["assistantMessageEvent"]["delta"], "d4");
        assert_eq!(remaining[2]["message"]["content"], "d4");
        assert_eq!(remaining[3]["type"], "response");
        assert_eq!(remaining[4]["toolCallId"], "t2");
        assert_eq!(remaining[4]["seq"], 3);
        assert!(remaining[5]["message"].is_null());
        assert_eq!(
            remaining[5]["assistantMessageEvent"]["delta"],
            "after1after2"
        );
        assert_eq!(remaining[6]["assistantMessageEvent"]["delta"], "after3");
    }

    #[tokio::test]
    async fn slow_and_dropped_client_flush_and_compaction_watermarks() {
        use tokio::io::AsyncReadExt;

        // 1. Slow client with tiny duplex pipe: enqueue > MAX_SHARED_STDIO_QUEUE_RECORDS coalescable deltas.
        let (writer, mut reader) = tokio::io::duplex(64);
        let actor = SessionWriterActor::new(writer);
        let burst = MAX_SHARED_STDIO_QUEUE_RECORDS + 500;
        let mut expected_text = String::new();
        for i in 0..burst {
            let token = if i % 2 == 0 {
                "tok\"\\n"
            } else {
                "日本語🚀"
            };
            expected_text.push_str(token);
            actor
                .enqueue("s1", delta(token))
                .expect("coalescing must stay under MAX_SHARED_STDIO_QUEUE_RECORDS");
        }
        // Buffered count stays bounded well below MAX_SHARED_STDIO_QUEUE_RECORDS.
        assert!(actor.buffered_size().0 <= 4);

        let reader_task = tokio::spawn(async move {
            let mut out = String::new();
            reader.read_to_string(&mut out).await.expect("read");
            out
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), actor.flush())
            .await
            .expect("flush timeout")
            .expect("flush ok");
        assert_eq!(actor.buffered_size(), (0, 0));
        drop(actor);

        let wire = reader_task.await.expect("reader join");
        let mut reconstructed = String::new();
        for line in wire.lines() {
            let v: Value = serde_json::from_str(line).expect("valid jsonl");
            if let Some(d) = v["assistantMessageEvent"]["delta"].as_str() {
                reconstructed.push_str(d);
            }
        }
        assert_eq!(reconstructed, expected_text);

        // 2. Dropped client reader surfaces error cleanly on flush.
        let (writer2, reader2) = tokio::io::duplex(64);
        drop(reader2);
        let actor2 = SessionWriterActor::new(writer2);
        let _ = actor2.enqueue("s2", delta("dropped"));
        let flush_res = tokio::time::timeout(std::time::Duration::from_secs(2), actor2.flush())
            .await
            .expect("flush2 timeout");
        assert!(flush_res.is_err());
    }

    #[test]
    #[ignore = "manual release benchmark for RecordQueue delta coalescing"]
    fn bench_record_queue_delta_coalescing() {
        let chunks = [
            "Hello ",
            "\"world\"\\n",
            "line\nnext\t",
            "日本語",
            "🚀✨",
            "ctrl\x00\x07\x1f",
            " normal token ",
        ];
        for &(count, iters) in &[(200usize, 20usize), (2_000, 3), (10_000, 1), (25_000, 1)] {
            let start = std::time::Instant::now();
            let mut total_bytes = 0usize;
            for _ in 0..iters {
                let mut queue = RecordQueue::default();
                for i in 0..count {
                    let text = chunks[i % chunks.len()];
                    let record = json!({
                        "type": "message_update",
                        "message": { "role": "assistant", "content": [{ "type": "text", "text": text }] },
                        "assistantMessageEvent": {
                            "type": "text_delta",
                            "contentIndex": 0,
                            "delta": text,
                            "partial": { "role": "assistant", "content": [] }
                        }
                    });
                    if let Err(err) = queue.append(record) {
                        panic!("append failed: {err}");
                    }
                }
                while let Some(node) = queue.pop_node() {
                    total_bytes += std::hint::black_box(node.line.len());
                }
            }
            let elapsed = start.elapsed();
            let per_iter_ms = elapsed.as_secs_f64() * 1000.0 / (iters as f64);
            println!(
                "BENCH deltas={count:>5} iters={iters:>2} per_iter_ms={per_iter_ms:>9.3} total_bytes={total_bytes}"
            );
        }
    }
}
