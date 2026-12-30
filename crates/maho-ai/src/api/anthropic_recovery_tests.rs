use super::*;
use std::sync::Arc;
use std::time::Duration;

#[test]
fn haiku_55_uses_adaptive_xhigh_without_disabled_thinking() -> anyhow::Result<()> {
    let mut model = crate::models_generated::MODELS
        .get("anthropic")
        .and_then(|models| models.values().next())
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("missing Anthropic fixture"))?;
    model.id = "claude-haiku-5-5".into();
    model.compat = None;
    model.thinking_level_map = None;
    assert!(supports_adaptive_thinking(&model));
    assert_eq!(
        map_thinking_level_to_effort(&model, Some(ThinkingLevel::Xhigh)),
        "xhigh"
    );
    let mut options = StreamOptions::default();
    options.extra.insert("thinkingEnabled".into(), json!(false));
    let params =
        build_params(&model, &Context::default(), &options, "text").map_err(anyhow::Error::msg)?;
    assert_ne!(
        params.get("thinking").and_then(|value| value.get("type")),
        Some(&json!("disabled"))
    );
    Ok(())
}

#[tokio::test]
async fn expired_search_retries_and_remembers_only_for_its_session() -> anyhow::Result<()> {
    let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
    let requests = captured.clone();
    let app = axum::Router::new().route("/v1/messages", axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
        let requests = requests.clone();
        async move {
            let native = body["messages"][0]["content"][0]["type"] == "web_search_tool_result";
            requests.lock().unwrap_or_else(|p| p.into_inner()).push(body);
            if native {
                (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error":{"type":"invalid_request_error","message":"messages.0.content.0: Invalid `encrypted_content` in `search_result` block"}})))
            } else {
                (axum::http::StatusCode::OK, axum::Json(json!({})))
            }
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let mut model = crate::models_generated::MODELS
        .get("anthropic")
        .and_then(|models| models.values().next())
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("missing Anthropic fixture"))?;
    model.base_url = format!("http://{address}");
    let mut options = StreamOptions::default();
    options.request.on_payload = Some(Arc::new(|payload, _, _| {
        let mut payload = payload.clone();
        payload["messages"] = json!([{"role":"assistant","content":[{"type":"web_search_tool_result","tool_use_id":"expired","content":[]}]}]);
        Some(payload)
    }));
    let context = Context::default();
    let client = create_client(&model, &context, &options, Some("key"), None, None);
    let replay = Mutex::new("text");
    let omitted_tools = Mutex::new(0);
    let key = unsigned_thinking_fallback_key(&model, Some("expiry-test"));
    LazyLock::force(&UNSIGNED_THINKING_CLEANUP);
    for _ in 0..2 {
        tokio::time::timeout(
            Duration::from_secs(5),
            attempt_request(
                &model,
                &context,
                &client,
                &options,
                Some("key"),
                RequestReplay {
                    unsigned_thinking: &replay,
                    fallback_key: key.as_deref(),
                    omitted_tools: &omitted_tools,
                    thinking_binding: &ThinkingBindingRecovery::new(key.as_deref()),
                },
            ),
        )
        .await?
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    }
    assert_eq!(captured.lock().unwrap_or_else(|p| p.into_inner()).len(), 3);
    let prefix = format!("{}\0", key.as_deref().unwrap_or_default());
    assert!(
        EXPIRED_WEB_SEARCH_REPLAYS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&format!("{prefix}expired"))
    );
    crate::session_resources::cleanup_session_resources(Some("expiry-test"))?;
    assert!(
        !EXPIRED_WEB_SEARCH_REPLAYS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .any(|key| key.starts_with(&prefix))
    );
    server.abort();
    Ok(())
}

#[tokio::test]
async fn invalid_thinking_signature_rebuilds_once_without_signed_thinking_and_remembers_it()
-> anyhow::Result<()> {
    let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
    let requests = captured.clone();
    let app = axum::Router::new().route("/v1/messages", axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
        let requests = requests.clone();
        async move {
            let replays_signed_thinking = body["messages"].as_array().into_iter().flatten().any(|message| {
                message["content"].as_array().into_iter().flatten().any(|block| block["type"] == "thinking")
            });
            requests.lock().unwrap_or_else(|p| p.into_inner()).push(body);
            if replays_signed_thinking {
                (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"type":"error","error":{"type":"invalid_request_error","message":"messages.1.content.0: Invalid `signature` in `thinking` block"}})))
            } else {
                (axum::http::StatusCode::OK, axum::Json(json!({})))
            }
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let mut model = crate::models_generated::MODELS
        .get("anthropic")
        .and_then(|models| models.values().next())
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("missing Anthropic fixture"))?;
    model.base_url = format!("http://{address}");
    let mut assistant = crate::providers::faux::faux_assistant_message(
        vec![
            ContentBlock::Thinking(crate::types::ThinkingContent {
                thinking_signature: Some("minted-elsewhere".into()),
                ..Default::default()
            }),
            crate::providers::faux::faux_text("earlier answer"),
        ],
        Default::default(),
    );
    assistant.api = model.api.clone();
    assistant.provider = model.provider.clone();
    assistant.model = model.id.clone();
    assistant.response_id = Some("msg_bound_elsewhere".into());
    let context = Context {
        messages: vec![
            Message::User(UserMessage {
                details: None,
                content: UserContent::Text("hi".into()),
                timestamp: 1,
            }),
            Message::Assistant(Arc::new(assistant)),
            Message::User(UserMessage {
                details: None,
                content: UserContent::Text("again".into()),
                timestamp: 3,
            }),
        ],
        ..Context::default()
    };
    let options = StreamOptions::default();
    let client = create_client(&model, &context, &options, Some("key"), None, None);
    let replay = Mutex::new("text");
    let omitted_tools = Mutex::new(0);
    let key = unsigned_thinking_fallback_key(&model, Some("thinking-binding-test"));
    LazyLock::force(&UNSIGNED_THINKING_CLEANUP);
    let mut removed = Vec::new();
    for _ in 0..2 {
        let thinking_binding = ThinkingBindingRecovery::new(key.as_deref());
        tokio::time::timeout(
            Duration::from_secs(5),
            attempt_request(
                &model,
                &context,
                &client,
                &options,
                Some("key"),
                RequestReplay {
                    unsigned_thinking: &replay,
                    fallback_key: key.as_deref(),
                    omitted_tools: &omitted_tools,
                    thinking_binding: &thinking_binding,
                },
            ),
        )
        .await?
        .map_err(|error| anyhow::anyhow!("{error}"))?;
        removed.push(thinking_binding.removed_blocks());
    }
    // The first turn is refused once and rebuilt; the next turn strips the remembered block up front.
    assert_eq!(removed, [1, 0]);
    let requests = captured.lock().unwrap_or_else(|p| p.into_inner()).clone();
    assert_eq!(requests.len(), 3);
    let replays_thinking = |request: &Value| {
        request["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|message| {
                message["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|block| block["type"] == "thinking")
            })
    };
    assert_eq!(
        requests.iter().map(replays_thinking).collect::<Vec<_>>(),
        [true, false, false]
    );
    assert!(requests[1].to_string().contains("earlier answer"));
    crate::session_resources::cleanup_session_resources(Some("thinking-binding-test"))?;
    assert!(
        !REJECTED_THINKING_TURNS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .any(|turn| turn.starts_with("thinking-binding-test\0"))
    );
    server.abort();
    Ok(())
}

#[tokio::test]
async fn a_repeated_thinking_signature_refusal_ends_with_one_actionable_error() -> anyhow::Result<()>
{
    let app = axum::Router::new().route("/v1/messages", axum::routing::post(|| async {
        (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"type":"error","error":{"type":"invalid_request_error","message":"messages.1.content.0: Invalid `signature` in `thinking` block"}})))
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let mut model = crate::models_generated::MODELS
        .get("anthropic")
        .and_then(|models| models.values().next())
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("missing Anthropic fixture"))?;
    model.base_url = format!("http://{address}");
    let context = Context::default();
    let options = StreamOptions::default();
    let client = create_client(&model, &context, &options, Some("key"), None, None);
    let replay = Mutex::new("text");
    let omitted_tools = Mutex::new(0);
    let error = tokio::time::timeout(
        Duration::from_secs(5),
        attempt_request(
            &model,
            &context,
            &client,
            &options,
            Some("key"),
            RequestReplay {
                unsigned_thinking: &replay,
                fallback_key: None,
                omitted_tools: &omitted_tools,
                thinking_binding: &ThinkingBindingRecovery::new(None),
            },
        ),
    )
    .await?
    .err()
    .ok_or_else(|| anyhow::anyhow!("a refused request must fail"))?;
    assert_eq!(error.status(), Some(400));
    assert!(
        error
            .to_string()
            .starts_with("Anthropic rejected this session's earlier reasoning")
    );
    assert!(
        error
            .to_string()
            .contains("Invalid `signature` in `thinking` block")
    );
    server.abort();
    Ok(())
}

// senpi#8628: past four cache_control markers the request builder drops the oldest turn markers.
#[test]
fn build_params_caps_replayed_cache_markers_at_four() -> anyhow::Result<()> {
    let model = crate::models_generated::MODELS
        .get("anthropic")
        .and_then(|models| models.values().next())
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("missing Anthropic fixture"))?;
    let mut assistant = create_output(&model, &StreamOptions::default());
    assistant.content = (0..6)
        .map(|index| {
            crate::types::ContentBlock::ProviderNative(crate::types::ProviderNativeContent {
                subtype: "container_upload".into(),
                raw: json!({
                    "type": "container_upload",
                    "file_id": format!("file_{index}"),
                    "cache_control": { "type": "ephemeral" }
                }),
            })
        })
        .collect();
    assistant.stop_reason = StopReason::Stop;
    let context = Context {
        messages: vec![
            Message::User(crate::types::UserMessage {
                details: None,
                content: UserContent::Text("upload".into()),
                timestamp: 1,
            }),
            Message::Assistant(Arc::new(assistant)),
            Message::User(crate::types::UserMessage {
                details: None,
                content: UserContent::Text("continue".into()),
                timestamp: 2,
            }),
        ],
        ..Context::default()
    };
    let params = build_params(&model, &context, &StreamOptions::default(), "text")
        .map_err(anyhow::Error::msg)?;
    let replayed = params
        .get("messages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .filter(|block| block["type"] == "container_upload")
        .count();
    assert_eq!(replayed, 6, "every native block replays");
    assert_eq!(
        crate::api::anthropic_cache_breakpoints::count_cache_breakpoints(&params),
        crate::api::anthropic_cache_breakpoints::MAX_ANTHROPIC_CACHE_BREAKPOINTS
    );
    Ok(())
}

// senpi#8792: the stream's provider diagnostic reads the unified-status header off a 429.
#[tokio::test]
async fn a_rejected_unified_429_ends_the_stream_with_a_quota_diagnostic_and_its_reset()
-> anyhow::Result<()> {
    let app = axum::Router::new().route(
        "/v1/messages",
        axum::routing::post(|| async {
            (
                axum::http::StatusCode::TOO_MANY_REQUESTS,
                [
                    ("anthropic-ratelimit-unified-status", "rejected"),
                    ("anthropic-ratelimit-unified-reset", "4000000000"),
                ],
                axum::Json(json!({
                    "type": "error",
                    "error": { "type": "rate_limit_error", "message": "Rate limited" }
                })),
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let mut model = crate::models_generated::MODELS
        .get("anthropic")
        .and_then(|models| models.values().next())
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("missing Anthropic fixture"))?;
    model.base_url = format!("http://{address}");
    let mut options = StreamOptions::default();
    options.request.api_key = Some("key".into());
    options.request.max_retries = Some(0);
    let output = tokio::time::timeout(
        Duration::from_secs(5),
        stream(&model, &Context::default(), Some(options)).result(),
    )
    .await?
    .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    server.abort();
    assert_eq!(output.stop_reason, StopReason::Error);
    let diagnostic = output
        .provider_diagnostic
        .ok_or_else(|| anyhow::anyhow!("missing provider diagnostic"))?;
    assert_eq!(
        diagnostic.category,
        crate::types::ProviderDiagnosticCategory::Quota
    );
    assert_eq!(diagnostic.http_status, Some(429));
    assert_eq!(diagnostic.resets_at, Some(4_000_000_000_000));
    Ok(())
}
