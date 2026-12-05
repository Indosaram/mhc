//! Cross-platform (`wasm32` `fetch` + native `rustls`) HTTP/SSE LLM provider for `mhc-fx-wasm`.
//!
//! Bridges `!Send` WASM `reqwest` `JsFuture` streams onto `wasm_bindgen_futures::spawn_local`
//! over a `Send` channel so the session loop stays `Send + Sync` across targets without
//! invasive modifications to native CLI crates.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;

use eventsource_stream::Eventsource;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::oneshot;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatRole {
    User,
    Assistant,
    Tool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCallSpec {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCallSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolDefinitionSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input: u64,
    pub output: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AssistantTurn {
    pub text: String,
    pub tool_calls: Vec<ToolCallSpec>,
    pub usage: TokenUsage,
}

#[derive(Clone, Debug)]
pub struct ModelConfig {
    pub provider: String,
    pub model_id: String,
    pub api: String,
    pub base_url: String,
    pub api_key: Option<String>,
}

pub trait ModelProvider: Send + Sync {
    fn complete_turn(
        &self,
        model: ModelConfig,
        system_prompt: String,
        messages: Vec<ChatMessage>,
        tools: Vec<ToolDefinitionSpec>,
    ) -> BoxFuture<'static, Result<AssistantTurn, String>>;
}

#[derive(Default)]
pub struct HttpSseProvider;

impl ModelProvider for HttpSseProvider {
    fn complete_turn(
        &self,
        model: ModelConfig,
        system_prompt: String,
        messages: Vec<ChatMessage>,
        tools: Vec<ToolDefinitionSpec>,
    ) -> BoxFuture<'static, Result<AssistantTurn, String>> {
        let (tx, rx) = oneshot::channel();
        spawn_http_task(async move {
            let res = execute_http_sse(model, system_prompt, messages, tools).await;
            let _ = tx.send(res);
        });
        Box::pin(async move {
            rx.await
                .unwrap_or_else(|_| Err("provider stream channel dropped".to_owned()))
        })
    }
}

#[cfg(target_arch = "wasm32")]
fn spawn_http_task<F>(future: F)
where
    F: Future<Output = ()> + 'static,
{
    wasm_bindgen_futures::spawn_local(future);
}

#[cfg(not(target_arch = "wasm32"))]
fn spawn_http_task<F>(future: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(future);
}

async fn execute_http_sse(
    model: ModelConfig,
    system_prompt: String,
    messages: Vec<ChatMessage>,
    tools: Vec<ToolDefinitionSpec>,
) -> Result<AssistantTurn, String> {
    let api_key = model
        .api_key
        .as_deref()
        .filter(|k| !k.is_empty())
        .ok_or_else(|| format!("missing API key for provider '{}'", model.provider))?;

    let client = reqwest::Client::new();
    if model.provider == "anthropic" || model.api == "anthropic-messages" {
        stream_anthropic(&client, &model, api_key, &system_prompt, &messages, &tools).await
    } else {
        stream_openai_chat(&client, &model, api_key, &system_prompt, &messages, &tools).await
    }
}

async fn stream_openai_chat(
    client: &reqwest::Client,
    model: &ModelConfig,
    api_key: &str,
    system_prompt: &str,
    messages: &[ChatMessage],
    tools: &[ToolDefinitionSpec],
) -> Result<AssistantTurn, String> {
    let mut wire_msgs = Vec::new();
    if !system_prompt.is_empty() {
        wire_msgs.push(json!({ "role": "system", "content": system_prompt }));
    }
    for msg in messages {
        match msg.role {
            ChatRole::User => wire_msgs.push(json!({ "role": "user", "content": msg.content })),
            ChatRole::Assistant => {
                if msg.tool_calls.is_empty() {
                    wire_msgs.push(json!({ "role": "assistant", "content": msg.content }));
                } else {
                    let calls: Vec<Value> = msg
                        .tool_calls
                        .iter()
                        .map(|tc| {
                            json!({
                                "id": tc.id,
                                "type": "function",
                                "function": {
                                    "name": tc.name,
                                    "arguments": tc.arguments.to_string(),
                                }
                            })
                        })
                        .collect();
                    wire_msgs.push(json!({
                        "role": "assistant",
                        "content": msg.content,
                        "tool_calls": calls,
                    }));
                }
            }
            ChatRole::Tool => {
                wire_msgs.push(json!({
                    "role": "tool",
                    "tool_call_id": msg.tool_call_id.clone().unwrap_or_default(),
                    "content": msg.content,
                }));
            }
        }
    }

    let mut body = json!({
        "model": model.model_id,
        "messages": wire_msgs,
        "stream": true,
    });
    if !tools.is_empty() {
        let wire_tools: Vec<Value> = tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters,
                    }
                })
            })
            .collect();
        body["tools"] = json!(wire_tools);
    }

    let url = format!("{}/chat/completions", model.base_url.trim_end_matches('/'));
    let resp = client
        .post(&url)
        .bearer_auth(api_key)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("HTTP request failed: {e}"))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let detail = resp.text().await.unwrap_or_default();
        return Err(format!("provider HTTP {status}: {detail}"));
    }

    let mut sse = resp.bytes_stream().eventsource();
    let mut text = String::new();
    let mut tool_acc: BTreeMap<usize, (String, String, String)> = BTreeMap::new();
    let mut usage = TokenUsage::default();

    while let Some(item) = sse.next().await {
        let ev = item.map_err(|e| format!("SSE stream error: {e}"))?;
        if ev.data.trim() == "[DONE]" {
            break;
        }
        let Ok(chunk) = serde_json::from_str::<Value>(&ev.data) else {
            continue;
        };
        if let Some(u) = chunk.get("usage") {
            usage.input = u.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(usage.input);
            usage.output = u
                .get("completion_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(usage.output);
        }
        if let Some(delta) = chunk.pointer("/choices/0/delta") {
            if let Some(piece) = delta.get("content").and_then(Value::as_str) {
                text.push_str(piece);
            }
            if let Some(tcs) = delta.get("tool_calls").and_then(Value::as_array) {
                for tc in tcs {
                    let idx = tc
                        .get("index")
                        .and_then(Value::as_u64)
                        .and_then(|n| usize::try_from(n).ok())
                        .unwrap_or(0);
                    let entry = tool_acc.entry(idx).or_default();
                    if let Some(id) = tc.get("id").and_then(Value::as_str) {
                        entry.0 = id.to_owned();
                    }
                    if let Some(name) = tc.pointer("/function/name").and_then(Value::as_str) {
                        entry.1.push_str(name);
                    }
                    if let Some(args) = tc.pointer("/function/arguments").and_then(Value::as_str) {
                        entry.2.push_str(args);
                    }
                }
            }
        }
    }

    let mut tool_calls = Vec::new();
    for (idx, (id, name, raw_args)) in tool_acc {
        let call_id = if id.is_empty() {
            format!("call-{idx}")
        } else {
            id
        };
        let args = serde_json::from_str::<Value>(&raw_args).unwrap_or_else(|_| json!({}));
        tool_calls.push(ToolCallSpec {
            id: call_id,
            name,
            arguments: args,
        });
    }

    Ok(AssistantTurn {
        text,
        tool_calls,
        usage,
    })
}

async fn stream_anthropic(
    client: &reqwest::Client,
    model: &ModelConfig,
    api_key: &str,
    system_prompt: &str,
    messages: &[ChatMessage],
    tools: &[ToolDefinitionSpec],
) -> Result<AssistantTurn, String> {
    let mut wire_msgs = Vec::new();
    for msg in messages {
        match msg.role {
            ChatRole::User => wire_msgs.push(json!({ "role": "user", "content": msg.content })),
            ChatRole::Assistant => {
                let mut blocks = Vec::new();
                if !msg.content.is_empty() {
                    blocks.push(json!({ "type": "text", "text": msg.content }));
                }
                for tc in &msg.tool_calls {
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": tc.id,
                        "name": tc.name,
                        "input": tc.arguments,
                    }));
                }
                wire_msgs.push(json!({ "role": "assistant", "content": blocks }));
            }
            ChatRole::Tool => {
                wire_msgs.push(json!({
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": msg.tool_call_id.clone().unwrap_or_default(),
                        "content": msg.content,
                    }]
                }));
            }
        }
    }

    let mut body = json!({
        "model": model.model_id,
        "max_tokens": 8192,
        "messages": wire_msgs,
        "stream": true,
    });
    if !system_prompt.is_empty() {
        body["system"] = json!(system_prompt);
    }
    if !tools.is_empty() {
        let wire_tools: Vec<Value> = tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.parameters,
                })
            })
            .collect();
        body["tools"] = json!(wire_tools);
    }

    let base = model.base_url.trim_end_matches('/');
    let url = if base.ends_with("/v1") {
        format!("{base}/messages")
    } else {
        format!("{base}/v1/messages")
    };
    let resp = client
        .post(&url)
        .header("x-api-key", api_key)
        .header("anthropic-version", "2023-06-01")
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("Anthropic HTTP request failed: {e}"))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let detail = resp.text().await.unwrap_or_default();
        return Err(format!("Anthropic HTTP {status}: {detail}"));
    }

    let mut sse = resp.bytes_stream().eventsource();
    let mut text = String::new();
    let mut tool_acc: BTreeMap<usize, (String, String, String)> = BTreeMap::new();
    let mut usage = TokenUsage::default();

    while let Some(item) = sse.next().await {
        let ev = item.map_err(|e| format!("Anthropic SSE error: {e}"))?;
        let Ok(chunk) = serde_json::from_str::<Value>(&ev.data) else {
            continue;
        };
        match chunk.get("type").and_then(Value::as_str) {
            Some("message_start") => {
                if let Some(inp) = chunk.pointer("/message/usage/input_tokens").and_then(Value::as_u64) {
                    usage.input = inp;
                }
            }
            Some("content_block_start") => {
                let idx = chunk
                    .get("index")
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok())
                    .unwrap_or(0);
                if chunk.pointer("/content_block/type").and_then(Value::as_str) == Some("tool_use") {
                    let id = chunk
                        .pointer("/content_block/id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let name = chunk
                        .pointer("/content_block/name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    tool_acc.insert(idx, (id, name, String::new()));
                }
            }
            Some("content_block_delta") => {
                let idx = chunk
                    .get("index")
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok())
                    .unwrap_or(0);
                if let Some(piece) = chunk.pointer("/delta/text").and_then(Value::as_str) {
                    text.push_str(piece);
                }
                if let Some(part) = chunk.pointer("/delta/partial_json").and_then(Value::as_str)
                    && let Some(entry) = tool_acc.get_mut(&idx)
                {
                    entry.2.push_str(part);
                }
            }
            Some("message_delta") => {
                if let Some(out) = chunk.pointer("/usage/output_tokens").and_then(Value::as_u64) {
                    usage.output = out;
                }
            }
            _ => {}
        }
    }

    let mut tool_calls = Vec::new();
    for (idx, (id, name, raw_args)) in tool_acc {
        let call_id = if id.is_empty() {
            format!("toolu-{idx}")
        } else {
            id
        };
        let args = serde_json::from_str::<Value>(&raw_args).unwrap_or_else(|_| json!({}));
        tool_calls.push(ToolCallSpec {
            id: call_id,
            name,
            arguments: args,
        });
    }

    Ok(AssistantTurn {
        text,
        tool_calls,
        usage,
    })
}
