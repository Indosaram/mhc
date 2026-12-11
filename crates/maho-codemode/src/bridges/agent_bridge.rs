use super::{output_bridge::OutputExecuteTool, schema_bridge::EvalSchemaToolInfo};
use maho_ext_api::{
    AgentToolResult, ContentBlock, ExecuteToolError, ExecuteToolErrorCode, ExecuteToolOptions,
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
};

pub type AgentStatusEmitter = Arc<dyn Fn(Value) + Send + Sync>;

/// `agent()` options forwarded to the task tool only when its live schema lists them.
const OPTIONAL_TASK_KEYS: [&str; 4] = ["tools", "isolated", "apply", "merge"];

/// Task tool parameter that keeps a foreground run waited for past the prompt-cache budget: the
/// cell blocks on the answer anyway, so a promotion would only replace it with a notice.
const PROMOTE_KEY: &str = "promote";

#[derive(Default)]
pub struct AgentBridge {
    /// Task tool name -> which of [`OPTIONAL_TASK_KEYS`] its schema lists (probed once).
    task_capabilities: Mutex<HashMap<String, HashSet<&'static str>>>,
}

#[derive(Debug, thiserror::Error)]
pub enum AgentBridgeError {
    #[error("agent() received invalid arguments: {0}")]
    Arguments(String),
    #[error("agent() unavailable: no \"{0}\" tool is registered in this session")]
    Unavailable(String),
    #[error(
        "agent() requires successful task details with a valid task_id and a run_epoch of at least 1"
    )]
    InvalidHandle,
    #[error("agent() isolated changes were not applied{0}")]
    IsolationNotApplied(String),
    #[error(
        "agent() task {0} outlasted the foreground wait and moved to the background; its result arrives later as a message (use handle: true to wait on it from the cell)"
    )]
    Promoted(String),
    #[error(transparent)]
    Tool(#[from] ExecuteToolError),
}

impl AgentBridgeError {
    pub fn code(&self) -> Option<&'static str> {
        match self {
            Self::InvalidHandle => Some("invalid_task_handle"),
            Self::IsolationNotApplied(_) => Some("isolation_not_applied"),
            Self::Promoted(_) => Some("task_promoted"),
            _ => None,
        }
    }
}

/// The JSON schema typebox 1.3.34 emits for upstream `agentArgsSchema`.
static AGENT_ARGS_SCHEMA: std::sync::LazyLock<Value> = std::sync::LazyLock::new(
    || json!({"type":"object","required":["prompt"],"properties":{"prompt":{"type":"string","minLength":1},"agent":{"type":"string","minLength":1},"model":{"type":"string","minLength":1},"label":{"type":"string"},"schema":{},"handle":{"type":"boolean"},"tools":{"type":"array","items":{"type":"string","minLength":1}},"isolated":{"type":"boolean"},"apply":{"type":"boolean"},"merge":{"anyOf":[{"type":"boolean"},{"type":"string","const":"patch"},{"type":"string","const":"branch"}]}},"additionalProperties":false}),
);

pub struct AgentBridgeOptions<'a> {
    pub call_id: &'a str,
    pub task_tool_name: &'a str,
    pub executor: &'a dyn OutputExecuteTool,
    pub tools: Option<&'a [EvalSchemaToolInfo]>,
    pub execute_options: ExecuteToolOptions,
    pub emit_status: Option<AgentStatusEmitter>,
}

impl AgentBridge {
    pub fn for_executor(executor: &Arc<dyn OutputExecuteTool>) -> Arc<Self> {
        type Entry = (std::sync::Weak<dyn OutputExecuteTool>, Arc<AgentBridge>);
        static BRIDGES: std::sync::OnceLock<Mutex<Vec<Entry>>> = std::sync::OnceLock::new();
        let mut bridges = BRIDGES
            .get_or_init(|| Mutex::new(Vec::new()))
            .lock()
            .expect("executor bridge cache lock");
        bridges.retain(|(owner, _)| owner.strong_count() > 0);
        let owner = Arc::downgrade(executor);
        if let Some((_, bridge)) = bridges
            .iter()
            .find(|(existing, _)| std::sync::Weak::ptr_eq(existing, &owner))
        {
            return bridge.clone();
        }
        let bridge = Arc::new(Self::default());
        bridges.push((owner, bridge.clone()));
        bridge
    }

    pub async fn run(
        &self,
        args: &Value,
        options: AgentBridgeOptions<'_>,
    ) -> Result<Value, AgentBridgeError> {
        if let Some(summary) = super::value_errors::summarize(&AGENT_ARGS_SCHEMA, args) {
            return Err(AgentBridgeError::Arguments(summary));
        }
        let (Some(object), Some(prompt)) = (args.as_object(), args["prompt"].as_str()) else {
            return Err(AgentBridgeError::Arguments("invalid value".into()));
        };
        let structured = object.contains_key("schema");
        let supported = {
            let mut capabilities = self
                .task_capabilities
                .lock()
                .expect("agent capability cache poisoned");
            capabilities
                .entry(options.task_tool_name.into())
                .or_insert_with(|| {
                    let schema = options
                        .tools
                        .and_then(|tools| {
                            tools
                                .iter()
                                .find(|tool| tool.name == options.task_tool_name)
                        })
                        .and_then(|tool| tool.parameters.as_ref());
                    OPTIONAL_TASK_KEYS
                        .into_iter()
                        .chain([PROMOTE_KEY])
                        .filter(|key| {
                            schema.is_some_and(|schema| schema["properties"].get(*key).is_some())
                        })
                        .collect()
                })
                .clone()
        };
        let dropped = OPTIONAL_TASK_KEYS
            .into_iter()
            .filter(|key| object.contains_key(*key) && !supported.contains(key))
            .collect::<Vec<_>>();
        let fallback_id = object
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or(options.call_id)
            .to_owned();
        if !dropped.is_empty()
            && let Some(emit) = &options.emit_status
        {
            let warning = format!(
                "the task tool does not accept {}; not sent",
                dropped.join(", ")
            );
            emit(json!({"op":"agent","id":fallback_id,"status":"running","warning":warning}));
        }
        if options.executor.is_tool_available(options.task_tool_name) == Some(false) {
            return Err(AgentBridgeError::Unavailable(options.task_tool_name.into()));
        }
        let prompt = if structured {
            format!(
                "{prompt}\n\nRespond ONLY with JSON matching this JSON-Schema:\n{}",
                args["schema"]
            )
        } else {
            prompt.into()
        };
        let handle = args["handle"] == true;
        let mut params = json!({"task":prompt,"background":handle});
        if !handle && supported.contains(&PROMOTE_KEY) {
            params[PROMOTE_KEY] = json!(false);
        }
        for (source, target) in [("agent", "agent"), ("model", "model"), ("label", "name")] {
            if let Some(value) = object.get(source) {
                params[target] = value.clone();
            }
        }
        for key in OPTIONAL_TASK_KEYS {
            if let Some(value) = object.get(key)
                && supported.contains(&key)
            {
                params[key] = match (key, value.as_bool()) {
                    ("merge", Some(true)) => json!("branch"),
                    ("merge", Some(false)) => json!("patch"),
                    _ => value.clone(),
                };
            }
        }
        let mut execute_options = options.execute_options;
        if let Some(emit) = options.emit_status {
            execute_options.on_update = Some(Arc::new(move |update| {
                let first = |keys: &[&str]| {
                    keys.iter().find_map(|key| {
                        update.details[*key]
                            .as_str()
                            .filter(|text| !text.is_empty())
                            .map(str::to_owned)
                    })
                };
                let mut event = json!({"op":"agent","id":first(&["task_id","taskId","id"]).unwrap_or_else(|| fallback_id.clone()),"status":first(&["status"]).unwrap_or_else(|| "running".into())});
                if let Some(agent) = first(&["subagent_type", "agent"]) {
                    event["agent"] = json!(agent);
                }
                emit(event);
            }));
        }
        let result = options
            .executor
            .execute_tool(options.task_tool_name, params, execute_options)
            .await
            .map_err(|error| match error.code {
                ExecuteToolErrorCode::UnknownTool | ExecuteToolErrorCode::InactiveTool => {
                    AgentBridgeError::Unavailable(options.task_tool_name.into())
                }
                _ => AgentBridgeError::Tool(error),
            })?;
        format_result(&result, structured, handle)
    }
}

fn format_result(
    result: &AgentToolResult,
    structured: bool,
    handle: bool,
) -> Result<Value, AgentBridgeError> {
    // The child's final answer when the task tool reports it, else the displayed text.
    let text = match result.details["result"].as_str() {
        Some(answer) if !handle => answer.to_owned(),
        _ => result
            .content
            .iter()
            .filter_map(|part| match part {
                ContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
    };
    let mut value = json!({"text":text});
    let isolation = result.details["isolation"].as_object();
    if let Some(isolation) = isolation {
        value["details"] = json!({"isolation":isolation});
    }
    if handle {
        // The task id alphabet: 1-64 characters of `[A-Za-z0-9_-]`.
        let id = result.details["task_id"].as_str().filter(|id| {
            (1..=64).contains(&id.len())
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        });
        let epoch = result
            .details
            .get("run_epoch")
            .filter(|epoch| crate::bridge::protocol::integer(epoch, 1));
        if result.is_error == Some(true)
            || result.details["isError"] == true
            || result.details.get("error").is_some()
            || id.is_none()
            || epoch.is_none()
        {
            return Err(AgentBridgeError::InvalidHandle);
        }
        if let (Some(id), Some(epoch)) = (id, epoch) {
            value["id"] = json!(id);
            value["handle"] = json!(format!("agent://{id}"));
            value["run_epoch"] = json!(epoch);
        }
    } else {
        // A task tool without `promote` can still move the run to the background: its text is then
        // a notice, not the answer, and must not be returned as one.
        if let Some(id) = result.details["promoted"]
            .as_array()
            .and_then(|promoted| promoted.first())
        {
            return Err(AgentBridgeError::Promoted(
                id.as_str().map_or_else(|| id.to_string(), str::to_owned),
            ));
        }
        if let Some(isolation) = isolation
            && isolation.get("changes_applied") == Some(&json!(false))
        {
            let recovery = ["patch_path", "branch_name", "manual_command"]
                .iter()
                .filter_map(|key| {
                    isolation
                        .get(*key)
                        .and_then(Value::as_str)
                        .map(|value| format!("{key}: {value}"))
                })
                .collect::<Vec<_>>()
                .join("; ");
            return Err(AgentBridgeError::IsolationNotApplied(
                if recovery.is_empty() {
                    String::new()
                } else {
                    format!("; {recovery}")
                },
            ));
        }
        if structured {
            match serde_json::from_str::<Value>(&text) {
                Ok(data) => value["data"] = data,
                Err(error) => value["parseError"] = json!(error.to_string()),
            }
        }
    }
    Ok(value)
}
