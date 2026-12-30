//! Port of senpi `packages/agent/src/harness/events.ts` and the `HarnessEvent` union from
//! `agent-harness.ts`.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use futures::FutureExt;
use maho_ai::types::{AssistantMessage, BoxFuture, DeferredHandle, ToolResultMessage, Usage};
use tokio::sync::{Notify, oneshot};

use crate::harness::context::Context;
use crate::harness::session::types::{Entry, JsonValue, OperationError, UsageRow};
use crate::types::{AgentMessage, AgentToolResult};

#[derive(Debug, Clone, PartialEq)]
pub struct LaneQueuedItem {
    pub entry_id: String,
    pub kind: String,
    pub item_type: String,
    pub message: Option<AgentMessage>,
    pub custom_type: Option<String>,
    pub data: Option<JsonValue>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunEndPayload {
    pub run_id: String,
    pub from_tip_id: Option<String>,
    pub tip_id: Option<String>,
    pub ended_at: i64,
    pub status: String,
    pub error: Option<OperationError>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NavigationEndPayload {
    pub run_id: String,
    pub from_tip_id: Option<String>,
    pub tip_id: Option<String>,
    pub ended_at: i64,
    pub status: String,
    pub error: Option<OperationError>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HandlerErrorPayload {
    pub error: String,
    pub stack: Option<String>,
    pub kind: String,
    pub hook: Option<String>,
    pub event: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum HarnessEventPayload {
    RunStart {
        run_id: String,
        started_at: i64,
    },
    RunResume {
        run_id: String,
    },
    RunSuspend {
        run_id: String,
        deferred: DeferredHandle,
        poll: u32,
    },
    OperationAbort {
        operation_id: String,
        steer: Vec<AgentMessage>,
        follow_up: Vec<AgentMessage>,
    },
    RunEnd(RunEndPayload),
    Fault {
        code: String,
        message: String,
    },
    HandlerError(HandlerErrorPayload),
    TurnStart {
        run_id: String,
        turn_id: String,
    },
    TurnEnd {
        run_id: String,
        turn_id: String,
        message: Box<AssistantMessage>,
        tool_results: Vec<ToolResultMessage>,
    },
    RetryScheduled {
        run_id: String,
        step: String,
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        not_before: i64,
        error_message: String,
    },
    RetryStart {
        run_id: String,
        step: String,
        attempt: u32,
    },
    RetryEnd {
        run_id: String,
        step: String,
        attempt: u32,
        success: bool,
        final_error: Option<String>,
    },
    MessageStart {
        run_id: Option<String>,
        message: AgentMessage,
    },
    MessageUpdate {
        run_id: String,
        message: AgentMessage,
        event: Box<maho_ai::types::AssistantMessageEvent>,
        frame: Option<maho_ai::utils::assistant_message_frame::AssistantMessageFrame>,
    },
    MessageEnd {
        run_id: Option<String>,
        message: AgentMessage,
        entry_id: Option<String>,
    },
    ToolStart {
        run_id: String,
        turn_id: String,
        tool_call_id: String,
        tool_name: String,
        args: JsonValue,
    },
    ToolUpdate {
        run_id: String,
        turn_id: String,
        tool_call_id: String,
        tool_name: String,
        partial_result: AgentToolResult,
    },
    ToolEnd {
        run_id: String,
        turn_id: String,
        tool_call_id: String,
        tool_name: String,
        result: AgentToolResult,
        is_error: bool,
        terminate: bool,
    },
    EntryAdded {
        entry: Box<Entry>,
    },
    QueueUpdate {
        queues: Vec<LaneQueuedItem>,
    },
    ValueUpdate {
        value: String,
        name: Option<String>,
        target_id: Option<String>,
        label: Option<String>,
    },
    ConfigUpdate {
        property: String,
        value: JsonValue,
        previous: JsonValue,
    },
    CompactionStart {
        run_id: String,
        reason: String,
        started_at: i64,
    },
    CompactionEnd {
        run_id: String,
        reason: String,
        ended_at: i64,
        status: String,
        entry_id: Option<String>,
        error: Option<OperationError>,
    },
    NavigationStart {
        run_id: String,
        target_id: Option<String>,
        started_at: i64,
    },
    NavigationEnd(NavigationEndPayload),
    LaneCreated {
        at: Option<String>,
    },
    Usage {
        lane: String,
        row: UsageRow,
        totals: Usage,
    },
}

impl HarnessEventPayload {
    pub const fn event_type(&self) -> &'static str {
        match self {
            Self::RunStart { .. } => "run_start",
            Self::RunResume { .. } => "run_resume",
            Self::RunSuspend { .. } => "run_suspend",
            Self::OperationAbort { .. } => "operation_abort",
            Self::RunEnd(_) => "run_end",
            Self::Fault { .. } => "fault",
            Self::HandlerError(_) => "handler_error",
            Self::TurnStart { .. } => "turn_start",
            Self::TurnEnd { .. } => "turn_end",
            Self::RetryScheduled { .. } => "retry_scheduled",
            Self::RetryStart { .. } => "retry_start",
            Self::RetryEnd { .. } => "retry_end",
            Self::MessageStart { .. } => "message_start",
            Self::MessageUpdate { .. } => "message_update",
            Self::MessageEnd { .. } => "message_end",
            Self::ToolStart { .. } => "tool_start",
            Self::ToolUpdate { .. } => "tool_update",
            Self::ToolEnd { .. } => "tool_end",
            Self::EntryAdded { .. } => "entry_added",
            Self::QueueUpdate { .. } => "queue_update",
            Self::ValueUpdate { .. } => "value_update",
            Self::ConfigUpdate { .. } => "config_update",
            Self::CompactionStart { .. } => "compaction_start",
            Self::CompactionEnd { .. } => "compaction_end",
            Self::NavigationStart { .. } => "navigation_start",
            Self::NavigationEnd(_) => "navigation_end",
            Self::LaneCreated { .. } => "lane_created",
            Self::Usage { .. } => "usage",
        }
    }

    pub fn run_id(&self) -> Option<&str> {
        match self {
            Self::RunStart { run_id, .. }
            | Self::RunResume { run_id }
            | Self::RunSuspend { run_id, .. }
            | Self::TurnStart { run_id, .. }
            | Self::TurnEnd { run_id, .. }
            | Self::RetryScheduled { run_id, .. }
            | Self::RetryStart { run_id, .. }
            | Self::RetryEnd { run_id, .. }
            | Self::MessageUpdate { run_id, .. }
            | Self::ToolStart { run_id, .. }
            | Self::ToolUpdate { run_id, .. }
            | Self::ToolEnd { run_id, .. }
            | Self::CompactionStart { run_id, .. }
            | Self::CompactionEnd { run_id, .. }
            | Self::NavigationStart { run_id, .. } => Some(run_id),
            Self::RunEnd(payload) => Some(&payload.run_id),
            Self::NavigationEnd(payload) => Some(&payload.run_id),
            Self::MessageStart { run_id, .. } | Self::MessageEnd { run_id, .. } => {
                run_id.as_deref()
            }
            _ => None,
        }
    }

    pub fn config_property(&self) -> Option<&str> {
        match self {
            Self::ConfigUpdate { property, .. } => Some(property),
            _ => None,
        }
    }

    pub fn config_active_tools(&self) -> Option<Vec<String>> {
        match self {
            Self::ConfigUpdate {
                property, value, ..
            } if property == "activeTools" => value.as_array().map(|values| {
                values
                    .iter()
                    .filter_map(|value| value.as_str().map(ToOwned::to_owned))
                    .collect()
            }),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct HarnessEvent {
    pub lane: Option<String>,
    pub recovery: Option<bool>,
    pub payload: HarnessEventPayload,
}

impl HarnessEvent {
    pub fn new(payload: HarnessEventPayload, lane: Option<String>) -> Self {
        Self {
            lane,
            recovery: None,
            payload,
        }
    }

    pub fn event_type(&self) -> &'static str {
        self.payload.event_type()
    }

    pub fn run_id(&self) -> Option<&str> {
        self.payload.run_id()
    }

    pub fn run_start(run_id: impl Into<String>, started_at: i64, lane: impl Into<String>) -> Self {
        Self::new(
            HarnessEventPayload::RunStart {
                run_id: run_id.into(),
                started_at,
            },
            Some(lane.into()),
        )
    }

    pub fn handler_error(
        error: impl Into<String>,
        kind: &str,
        event: &str,
        lane: Option<String>,
    ) -> Self {
        Self::new(
            HarnessEventPayload::HandlerError(HandlerErrorPayload {
                error: error.into(),
                stack: None,
                kind: kind.to_owned(),
                hook: None,
                event: Some(event.to_owned()),
            }),
            lane,
        )
    }

    /// Pinned `HookRegistry` error reporter payload: `{ type: "handler_error", kind: "hook", hook, error, lane }`.
    pub fn hook_handler_error(error: impl Into<String>, hook: &str, lane: Option<String>) -> Self {
        Self::new(
            HarnessEventPayload::HandlerError(HandlerErrorPayload {
                error: error.into(),
                stack: None,
                kind: "hook".to_owned(),
                hook: Some(hook.to_owned()),
                event: None,
            }),
            lane,
        )
    }

    pub fn handler_error_message(&self) -> Option<&str> {
        match &self.payload {
            HarnessEventPayload::HandlerError(payload) => Some(&payload.error),
            _ => None,
        }
    }

    pub fn navigation_end(
        run_id: impl Into<String>,
        status: &str,
        ended_at: i64,
        lane: impl Into<String>,
    ) -> Self {
        Self::new(
            HarnessEventPayload::NavigationEnd(NavigationEndPayload {
                run_id: run_id.into(),
                from_tip_id: None,
                tip_id: None,
                ended_at,
                status: status.to_owned(),
                error: None,
            }),
            Some(lane.into()),
        )
    }

    pub fn queue_update(queues: Vec<LaneQueuedItem>, lane: impl Into<String>) -> Self {
        Self::new(
            HarnessEventPayload::QueueUpdate { queues },
            Some(lane.into()),
        )
    }

    pub fn queued_entry_ids(&self) -> Vec<String> {
        match &self.payload {
            HarnessEventPayload::QueueUpdate { queues } => {
                queues.iter().map(|item| item.entry_id.clone()).collect()
            }
            _ => Vec::new(),
        }
    }

    pub fn config_update(
        property: &str,
        value: JsonValue,
        previous: JsonValue,
        lane: Option<String>,
    ) -> Self {
        Self::new(
            HarnessEventPayload::ConfigUpdate {
                property: property.to_owned(),
                value,
                previous,
            },
            lane,
        )
    }

    pub fn value_update(value: &str, name: Option<String>, lane: Option<String>) -> Self {
        Self::new(
            HarnessEventPayload::ValueUpdate {
                value: value.to_owned(),
                name,
                target_id: None,
                label: None,
            },
            lane,
        )
    }

    pub fn lane_created(at: Option<String>, lane: Option<String>) -> Self {
        Self::new(HarnessEventPayload::LaneCreated { at }, lane)
    }

    pub fn fault(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(
            HarnessEventPayload::Fault {
                code: code.into(),
                message: message.into(),
            },
            None,
        )
    }
}

/// Wire form of a harness event.
///
/// Pinned senpi publishes `HarnessEvent` objects over the mini RPC and the presentation folds them
/// with `reduceLaneSnapshot`; the reducer consumes a JSON value carrying a `type` discriminant and
/// camelCase fields (pinned `runtime/reducer.ts`). This is the single production serializer for
/// that boundary: consumers convert with `JsonValue::from(&event)` instead of re-deriving the shape.
pub fn event_to_value(event: &HarnessEvent) -> JsonValue {
    let mut object = serde_json::Map::new();
    object.insert(
        "type".into(),
        JsonValue::String(event.payload.event_type().into()),
    );
    wire_insert_optional(
        &mut object,
        "lane",
        event
            .lane
            .as_ref()
            .map(|lane| JsonValue::String(lane.clone())),
    );
    wire_insert_optional(&mut object, "recovery", event.recovery.map(JsonValue::Bool));
    match &event.payload {
        HarnessEventPayload::RunStart { run_id, started_at } => {
            object.insert("runId".into(), serde_json::json!(run_id));
            object.insert("startedAt".into(), serde_json::json!(started_at));
        }
        HarnessEventPayload::RunResume { run_id } => {
            object.insert("runId".into(), serde_json::json!(run_id));
        }
        HarnessEventPayload::RunSuspend {
            run_id,
            deferred,
            poll,
        } => {
            object.insert("runId".into(), serde_json::json!(run_id));
            object.insert("reason".into(), serde_json::json!("deferred"));
            object.insert("deferred".into(), wire_value_of(deferred));
            object.insert("poll".into(), serde_json::json!(poll));
        }
        HarnessEventPayload::OperationAbort {
            operation_id,
            steer,
            follow_up,
        } => {
            object.insert("operationId".into(), serde_json::json!(operation_id));
            object.insert("steer".into(), wire_value_of(steer));
            object.insert("followUp".into(), wire_value_of(follow_up));
        }
        HarnessEventPayload::RunEnd(payload) => {
            if let JsonValue::Object(fields) = wire_run_end(payload) {
                object.extend(fields);
            }
        }
        HarnessEventPayload::Fault { code, message } => {
            object.insert("code".into(), serde_json::json!(code));
            object.insert("message".into(), serde_json::json!(message));
        }
        HarnessEventPayload::HandlerError(payload) => {
            if let JsonValue::Object(fields) = wire_handler_error(payload) {
                object.extend(fields);
            }
        }
        HarnessEventPayload::TurnStart { run_id, turn_id } => {
            object.insert("runId".into(), serde_json::json!(run_id));
            object.insert("turnId".into(), serde_json::json!(turn_id));
        }
        HarnessEventPayload::TurnEnd {
            run_id,
            turn_id,
            message,
            tool_results,
        } => {
            object.insert("runId".into(), serde_json::json!(run_id));
            object.insert("turnId".into(), serde_json::json!(turn_id));
            object.insert("message".into(), wire_value_of(message.as_ref()));
            object.insert("toolResults".into(), wire_value_of(tool_results));
        }
        HarnessEventPayload::RetryScheduled {
            run_id,
            step,
            attempt,
            max_attempts,
            delay_ms,
            not_before,
            error_message,
        } => {
            object.insert("runId".into(), serde_json::json!(run_id));
            object.insert("step".into(), serde_json::json!(step));
            object.insert("attempt".into(), serde_json::json!(attempt));
            object.insert("maxAttempts".into(), serde_json::json!(max_attempts));
            object.insert("delayMs".into(), serde_json::json!(delay_ms));
            object.insert("notBefore".into(), serde_json::json!(not_before));
            object.insert("errorMessage".into(), serde_json::json!(error_message));
        }
        HarnessEventPayload::RetryStart {
            run_id,
            step,
            attempt,
        } => {
            object.insert("runId".into(), serde_json::json!(run_id));
            object.insert("step".into(), serde_json::json!(step));
            object.insert("attempt".into(), serde_json::json!(attempt));
        }
        HarnessEventPayload::RetryEnd {
            run_id,
            step,
            attempt,
            success,
            final_error,
        } => {
            object.insert("runId".into(), serde_json::json!(run_id));
            object.insert("step".into(), serde_json::json!(step));
            object.insert("attempt".into(), serde_json::json!(attempt));
            object.insert("success".into(), serde_json::json!(success));
            wire_insert_optional(
                &mut object,
                "finalError",
                final_error.as_ref().map(|value| serde_json::json!(value)),
            );
        }
        HarnessEventPayload::MessageStart { run_id, message } => {
            wire_insert_optional(
                &mut object,
                "runId",
                run_id.as_ref().map(|id| serde_json::json!(id)),
            );
            object.insert("message".into(), wire_value_of(message));
        }
        HarnessEventPayload::MessageUpdate {
            run_id,
            message,
            event: update,
            frame,
        } => {
            object.insert("runId".into(), serde_json::json!(run_id));
            object.insert("message".into(), wire_value_of(message));
            object.insert("event".into(), wire_value_of(update.as_ref()));
            wire_insert_optional(&mut object, "frame", frame.as_ref().map(wire_value_of));
        }
        HarnessEventPayload::MessageEnd {
            run_id,
            message,
            entry_id,
        } => {
            wire_insert_optional(
                &mut object,
                "runId",
                run_id.as_ref().map(|id| serde_json::json!(id)),
            );
            object.insert("message".into(), wire_value_of(message));
            wire_insert_optional(
                &mut object,
                "entryId",
                entry_id.as_ref().map(|id| serde_json::json!(id)),
            );
        }
        HarnessEventPayload::ToolStart {
            run_id,
            turn_id,
            tool_call_id,
            tool_name,
            args,
        } => {
            object.insert("runId".into(), serde_json::json!(run_id));
            object.insert("turnId".into(), serde_json::json!(turn_id));
            object.insert("toolCallId".into(), serde_json::json!(tool_call_id));
            object.insert("toolName".into(), serde_json::json!(tool_name));
            object.insert("args".into(), args.clone());
        }
        HarnessEventPayload::ToolUpdate {
            run_id,
            turn_id,
            tool_call_id,
            tool_name,
            partial_result,
        } => {
            object.insert("runId".into(), serde_json::json!(run_id));
            object.insert("turnId".into(), serde_json::json!(turn_id));
            object.insert("toolCallId".into(), serde_json::json!(tool_call_id));
            object.insert("toolName".into(), serde_json::json!(tool_name));
            object.insert("partialResult".into(), wire_value_of(partial_result));
        }
        HarnessEventPayload::ToolEnd {
            run_id,
            turn_id,
            tool_call_id,
            tool_name,
            result,
            is_error,
            terminate,
        } => {
            object.insert("runId".into(), serde_json::json!(run_id));
            object.insert("turnId".into(), serde_json::json!(turn_id));
            object.insert("toolCallId".into(), serde_json::json!(tool_call_id));
            object.insert("toolName".into(), serde_json::json!(tool_name));
            object.insert("result".into(), wire_value_of(result));
            object.insert("isError".into(), serde_json::json!(is_error));
            object.insert("terminate".into(), serde_json::json!(terminate));
        }
        HarnessEventPayload::EntryAdded { entry } => {
            object.insert("entry".into(), wire_value_of(entry.as_ref()));
        }
        HarnessEventPayload::QueueUpdate { queues } => {
            object.insert(
                "queues".into(),
                JsonValue::Array(queues.iter().map(wire_queued_item).collect()),
            );
        }
        HarnessEventPayload::ValueUpdate {
            value,
            name,
            target_id,
            label,
        } => {
            object.insert("value".into(), serde_json::json!(value));
            wire_insert_optional(
                &mut object,
                "name",
                name.as_ref().map(|value| serde_json::json!(value)),
            );
            wire_insert_optional(
                &mut object,
                "targetId",
                target_id.as_ref().map(|value| serde_json::json!(value)),
            );
            wire_insert_optional(
                &mut object,
                "label",
                label.as_ref().map(|value| serde_json::json!(value)),
            );
        }
        HarnessEventPayload::ConfigUpdate {
            property,
            value,
            previous,
        } => {
            object.insert("property".into(), serde_json::json!(property));
            object.insert("value".into(), value.clone());
            object.insert("previous".into(), previous.clone());
        }
        HarnessEventPayload::CompactionStart {
            run_id,
            reason,
            started_at,
        } => {
            object.insert("runId".into(), serde_json::json!(run_id));
            object.insert("reason".into(), serde_json::json!(reason));
            object.insert("startedAt".into(), serde_json::json!(started_at));
        }
        HarnessEventPayload::CompactionEnd {
            run_id,
            reason,
            ended_at,
            status,
            entry_id,
            error,
        } => {
            object.insert("runId".into(), serde_json::json!(run_id));
            object.insert("reason".into(), serde_json::json!(reason));
            object.insert("endedAt".into(), serde_json::json!(ended_at));
            object.insert("status".into(), serde_json::json!(status));
            wire_insert_optional(
                &mut object,
                "entryId",
                entry_id.as_ref().map(|id| serde_json::json!(id)),
            );
            wire_insert_optional(&mut object, "error", error.as_ref().map(wire_value_of));
        }
        HarnessEventPayload::NavigationStart {
            run_id,
            target_id,
            started_at,
        } => {
            object.insert("runId".into(), serde_json::json!(run_id));
            object.insert("targetId".into(), serde_json::json!(target_id));
            object.insert("startedAt".into(), serde_json::json!(started_at));
        }
        HarnessEventPayload::NavigationEnd(payload) => {
            if let JsonValue::Object(fields) = wire_navigation_end(payload) {
                object.extend(fields);
            }
        }
        HarnessEventPayload::LaneCreated { at } => {
            object.insert("at".into(), serde_json::json!(at));
        }
        HarnessEventPayload::Usage { lane, row, totals } => {
            object.insert("lane".into(), serde_json::json!(lane));
            object.insert("row".into(), wire_value_of(row));
            object.insert("totals".into(), wire_value_of(totals));
        }
    }
    JsonValue::Object(object)
}

fn wire_value_of<T: serde::Serialize>(value: &T) -> JsonValue {
    serde_json::to_value(value).unwrap_or(JsonValue::Null)
}

fn wire_insert_optional(
    object: &mut serde_json::Map<String, JsonValue>,
    key: &str,
    value: Option<JsonValue>,
) {
    if let Some(value) = value
        && !value.is_null()
    {
        object.insert(key.to_owned(), value);
    }
}

fn wire_run_end(payload: &RunEndPayload) -> JsonValue {
    let mut object = serde_json::Map::new();
    object.insert("runId".into(), serde_json::json!(payload.run_id));
    object.insert("fromTipId".into(), serde_json::json!(payload.from_tip_id));
    object.insert("tipId".into(), serde_json::json!(payload.tip_id));
    object.insert("endedAt".into(), serde_json::json!(payload.ended_at));
    object.insert("status".into(), serde_json::json!(payload.status));
    wire_insert_optional(
        &mut object,
        "error",
        payload.error.as_ref().map(wire_value_of),
    );
    JsonValue::Object(object)
}

fn wire_navigation_end(payload: &NavigationEndPayload) -> JsonValue {
    let mut object = serde_json::Map::new();
    object.insert("runId".into(), serde_json::json!(payload.run_id));
    object.insert("fromTipId".into(), serde_json::json!(payload.from_tip_id));
    object.insert("tipId".into(), serde_json::json!(payload.tip_id));
    object.insert("endedAt".into(), serde_json::json!(payload.ended_at));
    object.insert("status".into(), serde_json::json!(payload.status));
    wire_insert_optional(
        &mut object,
        "error",
        payload.error.as_ref().map(wire_value_of),
    );
    JsonValue::Object(object)
}

fn wire_handler_error(payload: &HandlerErrorPayload) -> JsonValue {
    let mut object = serde_json::Map::new();
    object.insert("error".into(), serde_json::json!(payload.error));
    wire_insert_optional(
        &mut object,
        "stack",
        payload.stack.as_ref().map(|value| serde_json::json!(value)),
    );
    object.insert("kind".into(), serde_json::json!(payload.kind));
    wire_insert_optional(
        &mut object,
        "hook",
        payload.hook.as_ref().map(|value| serde_json::json!(value)),
    );
    wire_insert_optional(
        &mut object,
        "event",
        payload.event.as_ref().map(|value| serde_json::json!(value)),
    );
    JsonValue::Object(object)
}

fn wire_queued_item(item: &LaneQueuedItem) -> JsonValue {
    let mut object = serde_json::Map::new();
    object.insert("entryId".into(), serde_json::json!(item.entry_id));
    object.insert("kind".into(), serde_json::json!(item.kind));
    object.insert("type".into(), serde_json::json!(item.item_type));
    wire_insert_optional(
        &mut object,
        "message",
        item.message.as_ref().map(wire_value_of),
    );
    wire_insert_optional(
        &mut object,
        "customType",
        item.custom_type
            .as_ref()
            .map(|value| serde_json::json!(value)),
    );
    wire_insert_optional(&mut object, "data", item.data.clone());
    JsonValue::Object(object)
}

impl From<&HarnessEvent> for JsonValue {
    fn from(event: &HarnessEvent) -> Self {
        event_to_value(event)
    }
}

impl From<HarnessEvent> for JsonValue {
    fn from(event: HarnessEvent) -> Self {
        event_to_value(&event)
    }
}

pub type UntypedEventListener =
    Arc<dyn Fn(HarnessEvent, Context) -> BoxFuture<'static, ()> + Send + Sync>;
pub type EventListener = UntypedEventListener;
pub type EventFilter = Arc<dyn Fn(&HarnessEvent) -> bool + Send + Sync>;
pub type ResnapshotCapture<T> =
    Arc<dyn Fn(Context, Arc<dyn Fn() + Send + Sync>) -> BoxFuture<'static, T> + Send + Sync>;
pub type SnapshotCapture<T> = Arc<dyn Fn(Context) -> BoxFuture<'static, T> + Send + Sync>;
pub type WatcherErrorFn = Arc<
    dyn Fn(String, &'static str, Option<String>, Context) -> BoxFuture<'static, ()> + Send + Sync,
>;
pub type WatchListenerFilter = Arc<dyn Fn(&HarnessEvent) -> bool + Send + Sync>;

type Job = Box<dyn FnOnce() -> BoxFuture<'static, ()> + Send>;

struct BusInner {
    listeners: Mutex<BTreeMap<String, Vec<UntypedEventListener>>>,
    watch_listeners: Mutex<Vec<UntypedEventListener>>,
    closed_error: Mutex<Option<String>>,
    queue: Mutex<VecDeque<Job>>,
    notify: Notify,
    /// Set (under the `queue` lock) once the worker drained the queue after close and exited.
    worker_exited: AtomicBool,
}

pub struct HarnessEventBus {
    inner: Arc<BusInner>,
}

impl Default for HarnessEventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for HarnessEventBus {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl HarnessEventBus {
    pub fn new() -> Self {
        let inner = Arc::new(BusInner {
            listeners: Mutex::new(BTreeMap::new()),
            watch_listeners: Mutex::new(Vec::new()),
            closed_error: Mutex::new(None),
            queue: Mutex::new(VecDeque::new()),
            notify: Notify::new(),
            worker_exited: AtomicBool::new(false),
        });
        let worker = inner.clone();
        maho_ai::wasm_rt::spawn(async move {
            loop {
                let job = {
                    let mut queue = worker
                        .queue
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let job = queue.pop_front();
                    if job.is_none()
                        && worker
                            .closed_error
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .is_some()
                    {
                        worker.worker_exited.store(true, Ordering::SeqCst);
                        break;
                    }
                    job
                };
                match job {
                    Some(job) => job().await,
                    None => worker.notify.notified().await,
                }
            }
        });
        Self { inner }
    }

    pub fn closed_error(&self) -> Option<String> {
        self.inner
            .closed_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn on(&self, event_type: &str, listener: UntypedEventListener) -> Unsubscribe {
        if let Some(error) = self.closed_error() {
            panic!("{error}");
        }
        self.inner
            .listeners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(event_type.to_owned())
            .or_default()
            .push(listener.clone());
        let inner = self.inner.clone();
        let event_type = event_type.to_owned();
        Unsubscribe::new(move || {
            let mut listeners = inner
                .listeners
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(entry) = listeners.get_mut(&event_type) {
                entry.retain(|candidate| !Arc::ptr_eq(candidate, &listener));
            }
        })
    }

    pub async fn emit(&self, event: HarnessEvent, context: Context) {
        self.emit_batch(vec![event], context).await;
    }

    pub async fn emit_batch(&self, events: Vec<HarnessEvent>, context: Context) {
        self.begin_emit_batch(events, context).await;
    }

    /// Bind current recipients synchronously, then append one contiguous batch to the delivery tail.
    pub fn begin_emit_batch(
        &self,
        events: Vec<HarnessEvent>,
        context: Context,
    ) -> BoxFuture<'static, ()> {
        if self.closed_error().is_some() || events.is_empty() {
            return Box::pin(async {});
        }
        let bound: Vec<(HarnessEvent, Vec<UntypedEventListener>)> = events
            .into_iter()
            .map(|event| {
                let recipients = self.snapshot_recipients(&event);
                (event, recipients)
            })
            .collect();
        let inner = self.inner.clone();
        let (done_tx, done_rx) = oneshot::channel();
        self.push_job(Box::new(move || {
            Box::pin(async move {
                for (payload, recipients) in bound {
                    deliver(&inner, payload, &recipients, true, context.clone()).await;
                }
                let _ = done_tx.send(());
            })
        }));
        Box::pin(async move {
            let _ = done_rx.await;
        })
    }

    pub fn watch<T: Clone + Send + Sync + 'static>(
        &self,
        snapshot: T,
        filter: EventFilter,
        resnapshot: Option<ResnapshotCapture<T>>,
    ) -> Arc<BufferedEventWatcher<T>> {
        if let Some(error) = self.closed_error() {
            panic!("{error}");
        }
        self.install_watcher(Some(snapshot), filter, resnapshot)
    }

    pub async fn watch_from_snapshot<T: Clone + Send + Sync + 'static>(
        &self,
        capture: SnapshotCapture<T>,
        filter: EventFilter,
        context: Context,
    ) -> Arc<BufferedEventWatcher<T>> {
        if let Some(error) = self.closed_error() {
            panic!("{error}");
        }
        let capture_for_resnapshot = capture.clone();
        let resnapshot: ResnapshotCapture<T> = Arc::new(move |capture_context, mark_boundary| {
            let capture = capture_for_resnapshot.clone();
            Box::pin(async move {
                let snapshot = capture(capture_context).await;
                mark_boundary();
                snapshot
            })
        });
        let watcher = self.install_watcher(None, filter, Some(resnapshot));
        let snapshot = capture(context).await;
        watcher.set_snapshot(snapshot);
        watcher
    }

    pub fn close(&self, error: impl Into<String>) {
        {
            let mut closed = self
                .inner
                .closed_error
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if closed.is_none() {
                *closed = Some(error.into());
            }
        }
        let inner = self.inner.clone();
        self.push_job(Box::new(move || {
            Box::pin(async move {
                inner
                    .listeners
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clear();
                inner
                    .watch_listeners
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clear();
            })
        }));
    }

    fn push_job(&self, job: Job) {
        {
            let mut queue = self
                .inner
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if self.inner.worker_exited.load(Ordering::SeqCst) {
                // The closed bus already drained every earlier job; run late jobs directly.
                drop(queue);
                maho_ai::wasm_rt::spawn(job());
                return;
            }
            queue.push_back(job);
        }
        self.inner.notify.notify_one();
    }

    fn install_watcher<T: Clone + Send + Sync + 'static>(
        &self,
        snapshot: Option<T>,
        filter: EventFilter,
        resnapshot: Option<ResnapshotCapture<T>>,
    ) -> Arc<BufferedEventWatcher<T>> {
        let watcher = Arc::new(BufferedEventWatcher::new(snapshot, resnapshot));
        watcher.set_bus(self.clone());

        let on_error: WatcherErrorFn = {
            let bus = self.clone();
            Arc::new(move |error, event_type, lane, context| {
                let bus = bus.clone();
                Box::pin(async move {
                    if event_type == "handler_error" {
                        return;
                    }
                    bus.emit(
                        HarnessEvent::handler_error(error, "event", event_type, lane),
                        context,
                    )
                    .await;
                })
            })
        };
        watcher.set_on_error(on_error);

        let watch_listener: UntypedEventListener = {
            let watcher = watcher.clone();
            Arc::new(move |event, context| {
                let watcher = watcher.clone();
                let filter = filter.clone();
                Box::pin(async move {
                    if filter(&event) {
                        watcher.push(event, context);
                    }
                })
            })
        };
        self.inner
            .watch_listeners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(watch_listener.clone());
        let inner = self.inner.clone();
        watcher.set_unsubscribe(Arc::new(move || {
            inner
                .watch_listeners
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .retain(|candidate| !Arc::ptr_eq(candidate, &watch_listener));
        }));
        watcher
    }

    fn snapshot_recipients(&self, event: &HarnessEvent) -> Vec<UntypedEventListener> {
        let mut recipients = Vec::new();
        {
            let listeners = self
                .inner
                .listeners
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(entry) = listeners.get(event.event_type()) {
                recipients.extend(entry.iter().cloned());
            }
        }
        recipients.extend(
            self.inner
                .watch_listeners
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .iter()
                .cloned(),
        );
        recipients
    }
}

async fn deliver(
    inner: &Arc<BusInner>,
    event: HarnessEvent,
    recipients: &[UntypedEventListener],
    report_errors: bool,
    context: Context,
) {
    // The panic path needs only the type and lane, so the owned event moves into the last listener.
    let event_type = event.event_type();
    let lane = event.lane.clone();
    let last = recipients.len().saturating_sub(1);
    let mut owned = Some(event);
    for (index, listener) in recipients.iter().enumerate() {
        let delivered = if index == last {
            owned.take()
        } else {
            owned.clone()
        };
        let Some(delivered) = delivered else {
            break;
        };
        let result = std::panic::AssertUnwindSafe(listener(delivered, context.clone()))
            .catch_unwind()
            .await;
        if let Err(payload) = result {
            if !report_errors || event_type == "handler_error" {
                continue;
            }
            let message = panic_message(&payload);
            let handler_error =
                HarnessEvent::handler_error(message, "event", event_type, lane.clone());
            let recipients = snapshot_recipients_of(inner, &handler_error);
            Box::pin(deliver(
                inner,
                handler_error,
                &recipients,
                false,
                context.clone(),
            ))
            .await;
        }
    }
}

fn snapshot_recipients_of(
    inner: &Arc<BusInner>,
    event: &HarnessEvent,
) -> Vec<UntypedEventListener> {
    let mut recipients = Vec::new();
    {
        let listeners = inner
            .listeners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = listeners.get(event.event_type()) {
            recipients.extend(entry.iter().cloned());
        }
    }
    recipients.extend(
        inner
            .watch_listeners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .cloned(),
    );
    recipients
}

fn panic_message(payload: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<String>() {
        return message.clone();
    }
    if let Some(message) = payload.downcast_ref::<&str>() {
        return (*message).to_owned();
    }
    "unknown error".to_owned()
}

pub struct Unsubscribe {
    callback: Arc<dyn Fn() + Send + Sync>,
}

impl Unsubscribe {
    fn new(callback: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            callback: Arc::new(callback),
        }
    }

    pub fn call(&self) {
        (self.callback)();
    }
}

struct WatcherInner<T> {
    snapshot: Mutex<Option<T>>,
    resnapshot_callback: Mutex<Option<ResnapshotCapture<T>>>,
    bus: Mutex<Option<HarnessEventBus>>,
    on_error: Mutex<Option<WatcherErrorFn>>,
    buffer: Mutex<Vec<(HarnessEvent, Context, u64)>>,
    listener: Mutex<Option<UntypedEventListener>>,
    unsubscribe_callback: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    queue: Mutex<VecDeque<(HarnessEvent, Context, u64)>>,
    notify: Notify,
    epoch: Mutex<u64>,
    resnapshot_state: Mutex<Option<ResnapshotState>>,
    boundary: Notify,
    state: Mutex<WatcherState>,
}

struct ResnapshotState {
    phase: ResnapshotPhase,
    held: Vec<(HarnessEvent, Context)>,
}

impl<T> WatcherInner<T> {
    fn mark_resnapshot_boundary(&self) {
        {
            let mut state = self
                .resnapshot_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(state) = state
                .as_mut()
                .filter(|state| state.phase == ResnapshotPhase::Dropping)
            {
                state.phase = ResnapshotPhase::Holding;
            }
        }
        self.boundary.notify_waiters();
    }
}

#[derive(PartialEq)]
enum ResnapshotPhase {
    Dropping,
    Holding,
}

#[derive(PartialEq, Clone, Copy)]
enum WatcherState {
    Buffering,
    Started,
    Unsubscribed,
}

pub struct BufferedEventWatcher<T> {
    inner: Arc<WatcherInner<T>>,
}

impl<T: Clone + Send + Sync + 'static> BufferedEventWatcher<T> {
    fn new(snapshot: Option<T>, resnapshot_callback: Option<ResnapshotCapture<T>>) -> Self {
        let inner = Arc::new(WatcherInner {
            snapshot: Mutex::new(snapshot),
            resnapshot_callback: Mutex::new(resnapshot_callback),
            bus: Mutex::new(None),
            on_error: Mutex::new(None),
            buffer: Mutex::new(Vec::new()),
            listener: Mutex::new(None),
            unsubscribe_callback: Mutex::new(None),
            queue: Mutex::new(VecDeque::new()),
            notify: Notify::new(),
            epoch: Mutex::new(0),
            resnapshot_state: Mutex::new(None),
            boundary: Notify::new(),
            state: Mutex::new(WatcherState::Buffering),
        });
        let worker = inner.clone();
        maho_ai::wasm_rt::spawn(async move {
            loop {
                if *worker
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    == WatcherState::Unsubscribed
                {
                    break;
                }
                let job = {
                    let mut queue = worker
                        .queue
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    queue.pop_front()
                };
                match job {
                    Some((event, context, epoch)) => {
                        deliver_watcher(&worker, event, context, epoch).await
                    }
                    None => worker.notify.notified().await,
                }
            }
        });
        Self { inner }
    }

    pub fn snapshot(&self) -> T {
        self.inner
            .snapshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .expect("watch snapshot was not set")
    }

    pub(crate) fn set_snapshot(&self, snapshot: T) {
        *self
            .inner
            .snapshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(snapshot);
    }

    fn set_bus(&self, bus: HarnessEventBus) {
        *self
            .inner
            .bus
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(bus);
    }

    fn set_on_error(&self, on_error: WatcherErrorFn) {
        *self
            .inner
            .on_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(on_error);
    }

    fn state(&self) -> WatcherState {
        *self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub async fn start(&self, listener: UntypedEventListener) {
        {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if *state != WatcherState::Buffering {
                panic!("WatchHandle.start() may be called only once");
            }
            *state = WatcherState::Started;
        }
        *self
            .inner
            .listener
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(listener);
        let buffered = {
            let mut buffer = self
                .inner
                .buffer
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut *buffer)
        };
        for (event, context, epoch) in buffered {
            self.enqueue(event, context, epoch);
        }
    }

    pub async fn resnapshot(&self, context: Context) -> T {
        if self.state() == WatcherState::Unsubscribed {
            panic!("WatchHandle is unsubscribed");
        }
        let raw = self
            .inner
            .resnapshot_callback
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .expect("WatchHandle does not support resnapshot");
        let bus = self
            .inner
            .bus
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let weak = Arc::downgrade(&self.inner);
        let marked = Arc::new(AtomicBool::new(false));
        let mark: Arc<dyn Fn() + Send + Sync> = {
            let marked = marked.clone();
            Arc::new(move || {
                if marked.swap(true, Ordering::SeqCst) {
                    panic!("Resnapshot boundary was already marked");
                }
                let weak = weak.clone();
                if let Some(bus) = bus.clone() {
                    bus.push_job(Box::new(move || {
                        Box::pin(async move {
                            if let Some(watcher) = weak.upgrade() {
                                watcher.mark_resnapshot_boundary();
                            }
                        })
                    }));
                }
            })
        };
        {
            let mut state = self
                .inner
                .resnapshot_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.is_some() {
                panic!("WatchHandle resnapshot is already in progress");
            }
            *state = Some(ResnapshotState {
                phase: ResnapshotPhase::Dropping,
                held: Vec::new(),
            });
        }
        {
            let mut epoch = self
                .inner
                .epoch
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *epoch += 1;
        }
        let snapshot = raw(context, mark).await;
        if !marked.load(Ordering::SeqCst) {
            panic!("Resnapshot capture did not mark its boundary");
        }
        loop {
            {
                let state = self
                    .inner
                    .resnapshot_state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let holding = match state.as_ref() {
                    None => true,
                    Some(state) => state.phase == ResnapshotPhase::Holding,
                };
                if holding {
                    break;
                }
            }
            self.inner.boundary.notified().await;
        }
        self.set_snapshot(snapshot.clone());
        let held = {
            let mut state = self
                .inner
                .resnapshot_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.take().map(|state| state.held).unwrap_or_default()
        };
        for (event, context) in held {
            self.push(event, context);
        }
        snapshot
    }

    pub fn unsubscribe(&self) {
        {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if *state == WatcherState::Unsubscribed {
                return;
            }
            *state = WatcherState::Unsubscribed;
        }
        self.inner
            .buffer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        *self
            .inner
            .listener
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        let callback = self
            .inner
            .unsubscribe_callback
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(callback) = callback {
            callback();
        }
        self.inner.notify.notify_one();
    }

    fn set_unsubscribe(&self, callback: Arc<dyn Fn() + Send + Sync>) {
        *self
            .inner
            .unsubscribe_callback
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(callback);
    }

    fn push(&self, event: HarnessEvent, context: Context) {
        if self.state() == WatcherState::Unsubscribed {
            return;
        }
        {
            let mut state = self
                .inner
                .resnapshot_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(state) = state.as_mut() {
                match state.phase {
                    ResnapshotPhase::Dropping => return,
                    ResnapshotPhase::Holding => {
                        state.held.push((event, context));
                        return;
                    }
                }
            }
        }
        if self.state() == WatcherState::Buffering {
            let epoch = *self
                .inner
                .epoch
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.inner
                .buffer
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((event, context, epoch));
            return;
        }
        let epoch = *self
            .inner
            .epoch
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.enqueue(event, context, epoch);
    }

    fn enqueue(&self, event: HarnessEvent, context: Context, epoch: u64) {
        self.inner
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push_back((event, context, epoch));
        self.inner.notify.notify_one();
    }
}

async fn deliver_watcher<T: Clone + Send + Sync + 'static>(
    inner: &Arc<WatcherInner<T>>,
    event: HarnessEvent,
    context: Context,
    epoch: u64,
) {
    if *inner
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        != WatcherState::Started
    {
        return;
    }
    let current = *inner
        .epoch
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if epoch != current {
        return;
    }
    let listener = inner
        .listener
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    let Some(listener) = listener else {
        return;
    };
    let event_type = event.event_type();
    let lane = event.lane.clone();
    let result = std::panic::AssertUnwindSafe(listener(event, context.clone()))
        .catch_unwind()
        .await;
    if let Err(payload) = result {
        let on_error = inner
            .on_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(on_error) = on_error {
            let _ = std::panic::AssertUnwindSafe(on_error(
                panic_message(&payload),
                event_type,
                lane,
                context,
            ))
            .catch_unwind()
            .await;
        }
    }
}

#[cfg(test)]
mod wire_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn failed_compaction_serializes_the_operation_error() {
        // Given the original failure, including provider-specific details.
        let event = HarnessEvent::new(
            HarnessEventPayload::CompactionEnd {
                run_id: "op".into(),
                reason: "overflow".into(),
                ended_at: 9,
                status: "failed".into(),
                entry_id: None,
                error: Some(OperationError {
                    code: "provider_failure".into(),
                    message: "summary failed".into(),
                    details: Some(json!({"requestId": "req"})),
                }),
            },
            Some("main".into()),
        );
        // When the event crosses the public JSON boundary.
        let value = event_to_value(&event);
        // Then the complete failure survives, without a success-only entry ID.
        assert_eq!(
            value["error"],
            json!({"code": "provider_failure", "message": "summary failed", "details": {"requestId": "req"}})
        );
        assert!(value.get("entryId").is_none());
    }

    #[test]
    fn nonfailed_compaction_omits_error() {
        for status in ["completed", "declined", "aborted"] {
            // Given a nonfailed terminal event.
            let event = HarnessEvent::new(
                HarnessEventPayload::CompactionEnd {
                    run_id: "op".into(),
                    reason: "manual".into(),
                    ended_at: 9,
                    status: status.into(),
                    entry_id: (status == "completed").then(|| "entry".into()),
                    error: None,
                },
                None,
            );
            // When serialized, then no failure property is emitted.
            assert!(event_to_value(&event).get("error").is_none());
        }
    }

    #[test]
    fn hook_handler_error_carries_hook_kind_and_name() {
        let event = HarnessEvent::hook_handler_error("boom", "before_request", Some("main".into()));
        assert_eq!(
            event_to_value(&event),
            json!({"type": "handler_error", "lane": "main", "error": "boom", "kind": "hook", "hook": "before_request"})
        );
    }

    #[test]
    fn run_start_carries_type_lane_and_camelcase_fields() {
        let event = HarnessEvent::new(
            HarnessEventPayload::RunStart {
                run_id: "op".into(),
                started_at: 7,
            },
            Some("main".into()),
        );
        assert_eq!(
            event_to_value(&event),
            json!({"type": "run_start", "lane": "main", "runId": "op", "startedAt": 7})
        );
        assert_eq!(JsonValue::from(&event), event_to_value(&event));
        assert_eq!(JsonValue::from(event.clone()), event_to_value(&event));
    }

    #[test]
    fn run_end_reduces_to_the_pinned_record_shape() {
        let event = HarnessEvent::new(
            HarnessEventPayload::RunEnd(RunEndPayload {
                run_id: "op".into(),
                from_tip_id: Some("before".into()),
                tip_id: Some("after".into()),
                ended_at: 9,
                status: "completed".into(),
                error: None,
            }),
            Some("main".into()),
        );
        assert_eq!(
            event_to_value(&event),
            json!({"type": "run_end", "lane": "main", "runId": "op", "fromTipId": "before", "tipId": "after", "endedAt": 9, "status": "completed"})
        );
    }

    #[test]
    fn optional_fields_are_omitted_when_absent() {
        let event = HarnessEvent::new(
            HarnessEventPayload::MessageStart {
                run_id: None,
                message: crate::types::AgentMessage::Llm(maho_ai::types::Message::User(
                    maho_ai::types::UserMessage {
                        details: None,
                        content: maho_ai::types::UserContent::Text("hi".into()),
                        timestamp: 1,
                    },
                )),
            },
            None,
        );
        let value = event_to_value(&event);
        assert!(value.get("lane").is_none());
        assert!(value.get("runId").is_none());
        assert_eq!(value["type"], json!("message_start"));
    }

    #[test]
    fn required_nullable_fields_are_present_at_root() {
        // Given events without a current or previous tip.
        let cases = [
            (
                HarnessEventPayload::NavigationStart {
                    run_id: "op".into(),
                    target_id: None,
                    started_at: 1,
                },
                vec!["targetId"],
            ),
            (HarnessEventPayload::LaneCreated { at: None }, vec!["at"]),
            (
                HarnessEventPayload::RunEnd(RunEndPayload {
                    run_id: "op".into(),
                    from_tip_id: None,
                    tip_id: None,
                    ended_at: 2,
                    status: "completed".into(),
                    error: None,
                }),
                vec!["fromTipId", "tipId"],
            ),
            (
                HarnessEventPayload::NavigationEnd(NavigationEndPayload {
                    run_id: "op".into(),
                    from_tip_id: None,
                    tip_id: None,
                    ended_at: 2,
                    status: "completed".into(),
                    error: None,
                }),
                vec!["fromTipId", "tipId"],
            ),
        ];
        for (payload, fields) in cases {
            // When serializing the event.
            let value = event_to_value(&HarnessEvent::new(payload, None));
            // Then required nullable keys exist, unlike absent optional keys.
            for field in fields {
                assert_eq!(value.get(field), Some(&JsonValue::Null));
            }
            assert!(value.get("error").is_none());
        }
    }

    #[test]
    fn suspension_serializes_the_deferred_reason() {
        // Given a provider-deferred run.
        let event = HarnessEvent::new(
            HarnessEventPayload::RunSuspend {
                run_id: "op".into(),
                deferred: DeferredHandle {
                    provider: "p".into(),
                    model_id: "m".into(),
                    api: "a".into(),
                    id: "d".into(),
                    expires_at: None,
                    poll_after_ms: None,
                    data: None,
                },
                poll: 3,
            },
            None,
        );
        // When serializing its suspension.
        let value = event_to_value(&event);
        // Then the public discriminant and handle survive.
        assert_eq!(value["reason"], json!("deferred"));
        assert_eq!(value["deferred"]["id"], json!("d"));
        assert_eq!(value["poll"], json!(3));
    }

    #[test]
    fn queue_update_serializes_lane_queued_items() {
        let event = HarnessEvent::new(
            HarnessEventPayload::QueueUpdate {
                queues: vec![LaneQueuedItem {
                    entry_id: "entry".into(),
                    kind: "steer".into(),
                    item_type: "message".into(),
                    message: None,
                    custom_type: None,
                    data: None,
                }],
            },
            Some("main".into()),
        );
        assert_eq!(
            event_to_value(&event),
            json!({"type": "queue_update", "lane": "main", "queues": [{"entryId": "entry", "kind": "steer", "type": "message"}]})
        );
    }

    #[test]
    fn tool_update_carries_the_partial_result() {
        let partial_result = crate::types::AgentToolResult::text("partial");
        let event = HarnessEvent::new(
            HarnessEventPayload::ToolUpdate {
                run_id: "op".into(),
                turn_id: "turn".into(),
                tool_call_id: "call".into(),
                tool_name: "bash".into(),
                partial_result: partial_result.clone(),
            },
            Some("main".into()),
        );
        let value = event_to_value(&event);
        assert_eq!(value["type"], json!("tool_update"));
        assert_eq!(value["toolCallId"], json!("call"));
        assert_eq!(
            value["partialResult"],
            serde_json::to_value(&partial_result).expect("partial result wire")
        );
        assert_eq!(
            value["partialResult"]["content"][0]["text"],
            json!("partial")
        );
    }
}
