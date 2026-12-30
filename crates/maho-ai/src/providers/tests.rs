//! Ports of the senpi packages/ai provider test cases that need only providers/ plus the merged
//! todo-5 code. Cases that need another node's module are listed in the node rows file.

use super::all::{
    FORK_OWNED_CATALOGS, builtin_images_models, builtin_images_providers, builtin_models,
    builtin_providers, get_builtin_model, get_builtin_model_data_generated_at, get_builtin_models,
    get_builtin_providers,
};
use super::cloudflare_stream::resolve_cloudflare_model;
use super::faux::{
    FauxAssistantMessageOptions, FauxProviderState, FauxResponseStep, RegisterFauxProviderOptions,
    create_faux_core, faux_assistant_message, faux_streams, faux_text, faux_thinking,
    faux_tool_call,
};
use super::opencode_headers::with_open_code_session_header;
use crate::compat::register_faux_provider;
use crate::models::{
    CreateProviderOptions, ModelsRequestTransforms, ProviderApi, create_models, create_provider,
};
use crate::models_generated::{CLASSIFIER_MODELS, MODELS};
use crate::types::{
    AssistantMessageEvent, BoxFuture, CacheRetention, ContentBlock, Context, DeferredCancelOptions,
    DeferredHandle, DeferredOption, InputModality, Message, Model, ModelThinkingLevel, ProviderEnv,
    ProviderRequestOptions, ProviderStreams, SimpleStreamOptions, StopReason, StreamOptions,
    UserContent, UserMessage,
};
use serde_json::{Map, json};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

fn user_message(text: &str) -> Message {
    Message::User(UserMessage {
        details: None,
        content: UserContent::Text(text.to_owned()),
        timestamp: 0,
    })
}

fn simple_context() -> Context {
    Context {
        active_tool_names: None,
        system_prompt: None,
        messages: vec![user_message("hi")],
        tools: None,
    }
}

/// The TS \`fauxProvider()\` builds its provider with \`auth: { apiKey: { resolve: async () => ({ auth: {} }) } }\`;
/// the Rust seam for that is a \`ModelsAuth\` that resolves without a credential.
struct FauxModelsAuth;

impl crate::models::ModelsAuth for FauxModelsAuth {
    fn resolve<'a>(
        &'a self,
        _provider: &'a dyn crate::models::Provider,
        _overrides: &'a crate::models::AuthResolutionOverrides,
    ) -> crate::types::BoxFuture<
        'a,
        Result<Option<crate::models::AuthResolution>, crate::models::ModelsError>,
    > {
        Box::pin(async { Ok(Some(crate::models::AuthResolution::default())) })
    }

    fn refresh_credential<'a>(
        &'a self,
        _provider: &'a dyn crate::models::Provider,
        _stored: Option<&'a crate::models::Credential>,
        _signal: &'a crate::utils::abort::AbortSignal,
    ) -> crate::types::BoxFuture<
        'a,
        Result<Option<crate::models::Credential>, crate::models::ModelsError>,
    > {
        Box::pin(async { Ok(None) })
    }
}

fn faux_models() -> crate::models::Models {
    crate::models::create_models(Some(crate::models::CreateModelsOptions {
        models_store: None,
        auth: Some(Arc::new(FauxModelsAuth)),
    }))
}

#[test]
fn builtin_models_registers_every_builtin_provider_with_models() {
    let models = builtin_models(None).expect("builtin models");
    let providers = models.get_providers();

    let anthropic = models
        .get_model("anthropic", "claude-haiku-4-5")
        .expect("anthropic model");
    assert_eq!(anthropic.api, "anthropic-messages");
    assert!(models.get_models(None).len() > 500);

    // Static providers list models immediately; Radius, Ollama, B.AI and Cursor discover
    // account-specific availability only after authentication. TypeSafe is classifier-only:
    // its chat catalog is empty and its entries live in `CLASSIFIER_MODELS`.
    for provider in providers {
        let list = models.get_models(Some(provider.id()));
        if matches!(
            provider.id(),
            "radius" | "ollama" | "bai" | "cursor" | "typesafe"
        ) {
            assert!(
                list.is_empty(),
                "{} should ship no static catalog",
                provider.id()
            );
        } else {
            assert!(!list.is_empty(), "{} should ship a catalog", provider.id());
        }
        assert!(list.iter().all(|model| model.provider == provider.id()));
    }
}

/// Every built-in provider id must be constructible, and every constructor except the four
/// auth-discovered providers must resolve back to a catalog entry. This replaces the old
/// count-only check (`providers.len() == builtin_providers().len()`), which compared the freshly
/// built vec with itself and therefore could not notice a provider that was never registered.
#[test]
fn builtin_providers_cover_catalog() {
    // The union of every id a built-in catalog knows about.
    //
    // (i) `data/models.json` keys (42) and (iii) the hand-written `meta` catalog that
    // `models_generated.rs:50-53` inserts into the same map. `MODELS` is a `LazyLock`, so the
    // insertion has already run by the time this test reads it: one read carries both.
    let mut catalog: BTreeSet<String> = MODELS.keys().cloned().collect();
    assert!(
        MODELS.contains_key("meta"),
        "models_generated.rs:50-53 must inject the meta catalog into MODELS"
    );
    // (ii) `all.rs:15-27`: fork-owned hand catalogs models.dev does not describe (kimi-coding).
    let fork_owned: BTreeSet<String> = FORK_OWNED_CATALOGS.keys().cloned().collect();
    assert_eq!(fork_owned, BTreeSet::from(["kimi-coding".to_owned()]));
    catalog.extend(fork_owned);
    // (iv) classifier-only catalogs (typesafe). cloudflare-workers-ai and vercel-ai-gateway are
    // also classifier keys, but they already exist as models.json keys.
    let classifier: BTreeSet<String> = CLASSIFIER_MODELS.keys().cloned().collect();
    assert!(classifier.contains("typesafe"));
    catalog.extend(classifier);

    // 42 models.json keys + kimi-coding + meta + typesafe = 45. The meta shard is injected into
    // MODELS itself, so the read above already includes it.
    assert_eq!(catalog.len(), 45, "catalog union drifted");

    let providers = builtin_providers().expect("builtin providers");
    // 47 constructors before meta/typesafe were registered, +2 = 49.
    assert_eq!(
        providers.len(),
        49,
        "builtin_providers() constructor count drifted"
    );
    let constructed: BTreeSet<String> = providers
        .iter()
        .map(|provider| provider.id().to_owned())
        .collect();
    assert_eq!(
        constructed.len(),
        providers.len(),
        "builtin_providers() returned duplicate ids"
    );

    // (a) every catalog id is constructible.
    for id in &catalog {
        assert!(
            constructed.contains(id),
            "catalog provider {id} is not constructed by builtin_providers()"
        );
    }

    // (b) every constructor resolves in the catalog, except exactly four:
    //   cursor/ollama/radius discover their catalog only after authentication, and
    //   devin ships a hand-written fork seed (`providers/devin_models.rs:41 devin_models()`,
    //   reached from `providers/devin.rs:31`).
    let expected_exceptions: BTreeSet<String> = ["cursor", "ollama", "radius", "devin"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let exceptions: BTreeSet<String> = constructed.difference(&catalog).cloned().collect();
    assert_eq!(
        exceptions, expected_exceptions,
        "constructed providers outside the catalog union"
    );
    assert_eq!(exceptions.len(), 4, "exception count drifted");

    // 49 constructors - 4 exceptions = 45 = union size, so no union entry is left unconstructed
    // and no constructor is silently absent from every catalog.
    let covered = constructed.intersection(&catalog).count();
    assert_eq!(covered, 45, "covered provider count drifted");
    assert_eq!(providers.len() - exceptions.len(), catalog.len());

    // Positive proof that both registered providers reach the runtime registry by id.
    let models = builtin_models(None).expect("builtin models");
    let meta = models.get_provider("meta").expect("meta registered");
    assert_eq!(meta.id(), "meta");
    assert!(!models.get_models(Some("meta")).is_empty());
    let typesafe = models
        .get_provider("typesafe")
        .expect("typesafe registered");
    assert_eq!(typesafe.id(), "typesafe");
    // typesafe ships no chat models: it is classifier-only.
    assert!(models.get_models(Some("typesafe")).is_empty());
    assert!(typesafe.supports_classification());
    assert!(!models.get_classifier_models(Some("typesafe")).is_empty());
}

#[test]
fn ships_bai_standard_metadata_while_leaving_availability_credential_scoped() {
    let model = get_builtin_model("bai", "gpt-5.6-sol").expect("bai flagship");
    assert_eq!(model.api, "openai-responses");
    assert_eq!(model.provider, "bai");
    assert_eq!(model.base_url, "https://api.b.ai/v1");
    assert!(model.reasoning);
    assert_eq!(model.cost.input, 4.0);
    assert_eq!(model.cost.output, 20.0);
    assert_eq!(model.cost.cache_read, 0.4);
    assert_eq!(model.cost.cache_write, 5.0);
    assert_eq!(model.context_window, 922_000);
    assert_eq!(model.max_tokens, 128_000);

    let anthropic = get_builtin_model("bai", "claude-sonnet-5").expect("bai anthropic entry");
    assert_eq!(anthropic.api, "anthropic-messages");
    assert_eq!(anthropic.base_url, "https://api.b.ai");

    assert_eq!(get_builtin_models("bai").len(), 56);
    assert!(
        !get_builtin_models("bai")
            .iter()
            .any(|model| model.id == "gpt-image-2")
    );
}

#[test]
fn stores_native_constrained_sampling_capabilities_in_model_metadata() {
    let gpt_4o = get_builtin_model("openai", "gpt-4o").expect("gpt-4o");
    let compat = gpt_4o.compat.expect("compat");
    assert_eq!(compat.get("supportsStrictMode"), Some(&json!(true)));

    let gpt_5_4 = get_builtin_model("openai", "gpt-5.4").expect("gpt-5.4");
    let compat = gpt_5_4.compat.expect("compat");
    assert_eq!(compat.get("supportsStrictMode"), Some(&json!(true)));

    let anthropic = get_builtin_model("anthropic", "claude-haiku-4-5").expect("anthropic");
    assert_eq!(
        anthropic.compat.expect("compat").get("supportsStrictTools"),
        Some(&json!(true))
    );
}

#[test]
fn uses_official_kimi_k3_pricing_for_moonshot_providers() {
    for provider in ["moonshotai", "moonshotai-cn"] {
        let model = get_builtin_model(provider, "kimi-k3").expect("kimi-k3");
        assert_eq!(model.cost.input, 3.0);
        assert_eq!(model.cost.output, 15.0);
        assert_eq!(model.cost.cache_read, 0.3);
        assert_eq!(model.cost.cache_write, 3.0);
    }
}

type ModelCostTuple = (f64, f64, f64, f64);
type ExpectedModelCost = (&'static str, ModelCostTuple);

#[test]
fn uses_official_kimi_k3_1_pro_list_pricing_on_both_moonshot_providers() {
    let expected: [ExpectedModelCost; 2] = [
        ("kimi-k3.1-pro", (2.0, 10.0, 0.2, 2.0)),
        ("kimi-k3.1-pro-highspeed", (4.0, 20.0, 0.2, 4.0)),
    ];
    for provider in ["moonshotai", "moonshotai-cn"] {
        for (model_id, cost) in expected {
            let model = get_builtin_model(provider, model_id).expect("moonshot model");
            assert_eq!(
                (
                    model.cost.input,
                    model.cost.output,
                    model.cost.cache_read,
                    model.cost.cache_write
                ),
                cost,
                "{provider}/{model_id}"
            );
        }
    }
}

#[test]
fn gives_moonshot_kimi_k3_1_pro_the_kimi_k3_request_contract() {
    for provider in ["moonshotai", "moonshotai-cn"] {
        for model_id in ["kimi-k3", "kimi-k3.1-pro", "kimi-k3.1-pro-highspeed"] {
            let model = get_builtin_model(provider, model_id).expect("moonshot model");
            let compat = model.compat.expect("compat");
            for (key, value) in [
                ("supportsReasoningEffort", json!(true)),
                ("thinkingFormat", json!("openai")),
                ("requiresReasoningContentOnAssistantMessages", json!(true)),
                ("supportsMidConvoSystemMessages", json!(true)),
                ("supportsMidConvoToolAdditions", json!(true)),
            ] {
                assert_eq!(compat.get(key), Some(&value), "{provider}/{model_id} {key}");
            }
            let map = model.thinking_level_map.expect("thinking level map");
            for (level, expected) in [
                (ModelThinkingLevel::Off, None),
                (ModelThinkingLevel::Minimal, None),
                (ModelThinkingLevel::Low, Some("low")),
                (ModelThinkingLevel::Medium, None),
                (ModelThinkingLevel::High, Some("high")),
                (ModelThinkingLevel::Xhigh, None),
                (ModelThinkingLevel::Max, Some("max")),
            ] {
                assert_eq!(
                    map.get(&level).cloned().flatten().as_deref(),
                    expected,
                    "{provider}/{model_id} {level:?}"
                );
            }
        }
    }
}

#[test]
fn registers_kimi_coding_k3_1_pro_rows_with_the_documented_limits() {
    for (id, name, cost) in [
        ("k3.1-pro", "Kimi K3.1 Pro", (2.0, 10.0, 0.2, 2.0)),
        (
            "k3.1-pro-highspeed",
            "Kimi K3.1 Pro Highspeed",
            (4.0, 20.0, 0.2, 4.0),
        ),
    ] {
        let model = get_builtin_model("kimi-coding", id).expect("kimi-coding model");
        assert_eq!(model.id, id);
        assert_eq!(model.name, name);
        assert_eq!(model.api, "anthropic-messages");
        assert_eq!(model.base_url, "https://api.kimi.com/coding");
        assert!(model.reasoning);
        assert_eq!(
            (model.context_window, model.max_tokens),
            (1_048_576, 131_072)
        );
        assert_eq!(
            model.input,
            vec![
                InputModality::Text,
                InputModality::Image,
                InputModality::Video
            ]
        );
        assert_eq!(
            (
                model.cost.input,
                model.cost.output,
                model.cost.cache_read,
                model.cost.cache_write
            ),
            cost
        );
        let compat = model.compat.expect("compat");
        assert_eq!(compat.get("forceAdaptiveThinking"), Some(&json!(true)));
        assert_eq!(compat.get("allowEmptySignature"), Some(&json!(true)));
    }
}

#[test]
fn uses_api_equivalent_implied_pricing_for_kimi_coding_subscription_models() {
    let expected: [(&str, (f64, f64, f64)); 5] = [
        ("kimi-for-coding", (0.95, 4.0, 0.19)),
        ("k3", (3.0, 15.0, 0.3)),
        ("kimi-for-coding-highspeed", (1.9, 8.0, 0.38)),
        ("k3.1-pro", (2.0, 10.0, 0.2)),
        ("k3.1-pro-highspeed", (4.0, 20.0, 0.2)),
    ];
    for (model_id, cost) in expected {
        let model = get_builtin_model("kimi-coding", model_id).expect("kimi-coding model");
        assert_eq!(
            (model.cost.input, model.cost.output, model.cost.cache_read),
            cost,
            "{model_id}"
        );
    }
}

#[test]
fn keeps_a_fork_owned_provider_out_of_the_generated_aggregate() {
    assert!(!MODELS.contains_key("kimi-coding"));
    assert!(get_builtin_providers().contains(&"kimi-coding"));
    let model = get_builtin_model("kimi-coding", "kimi-for-coding").expect("kimi-for-coding");
    assert_eq!(model.provider, "kimi-coding");
    assert_eq!(model.api, "anthropic-messages");
    let models = get_builtin_models("kimi-coding");
    assert!(!models.is_empty());
    assert!(models.iter().all(|model| model.provider == "kimi-coding"));
}

#[test]
fn normalizes_the_anthropic_model_thinking_level_map() {
    let model = get_builtin_model("anthropic", "claude-opus-4-8").expect("anthropic model");
    let map = model.thinking_level_map.expect("thinking level map");
    assert_eq!(
        map.get(&ModelThinkingLevel::Max),
        Some(&Some("max".to_owned()))
    );
    assert_eq!(
        get_builtin_model_data_generated_at(),
        Some(1_793_114_501_669)
    );
}

#[test]
fn lists_every_builtin_images_provider() {
    let providers = builtin_images_providers();
    let ids: Vec<&str> = providers.iter().map(|provider| provider.id()).collect();
    assert_eq!(ids, ["openrouter", "openai"]);
    let models = builtin_images_models(None);
    assert_eq!(models.get_providers().len(), 2);
    assert!(!models.get_models(Some("openai")).is_empty());
    assert!(!models.get_models(Some("openrouter")).is_empty());
}

#[test]
fn resolves_cloudflare_model_placeholders_from_provider_env() {
    let model = get_builtin_model(
        "cloudflare-ai-gateway",
        "workers-ai/@cf/meta/llama-3.3-70b-instruct-fp8-fast",
    )
    .expect("workers-ai gateway entry");
    assert_eq!(resolve_cloudflare_model(&model, None), model);

    let mut env = ProviderEnv::new();
    env.insert("CLOUDFLARE_ACCOUNT_ID".to_owned(), "account-id".to_owned());
    env.insert("CLOUDFLARE_GATEWAY_ID".to_owned(), "gateway-id".to_owned());
    let resolved = resolve_cloudflare_model(&model, Some(&env));
    assert_eq!(
        resolved.base_url,
        "https://gateway.ai.cloudflare.com/v1/account-id/gateway-id/compat"
    );
}

struct EchoStreams;

impl ProviderStreams for EchoStreams {
    fn stream(
        &self,
        model: &Model,
        _context: &Context,
        options: Option<StreamOptions>,
    ) -> crate::types::AssistantMessageEventStream {
        let stream = crate::utils::event_stream::create_assistant_message_event_stream();
        let mut message = faux_assistant_message("ok", FauxAssistantMessageOptions::default());
        message.model = model.id.clone();
        message.response_id = options
            .and_then(|options| options.request.headers)
            .and_then(|headers| {
                headers
                    .iter()
                    .find(|(key, _)| key.to_lowercase() == "x-opencode-session")
                    .and_then(|(_, value)| value.clone())
            });
        stream.push(AssistantMessageEvent::Done {
            reason: crate::types::DoneReason::Stop,
            message: message.clone(),
        });
        stream.end(Some(message));
        stream
    }

    fn stream_simple(
        &self,
        model: &Model,
        context: &Context,
        options: Option<SimpleStreamOptions>,
    ) -> crate::types::AssistantMessageEventStream {
        self.stream(model, context, options.map(|options| options.stream))
    }
}

#[tokio::test]
async fn adds_the_opencode_session_header_before_dispatch() {
    let model = get_builtin_model("opencode", "claude-sonnet-5").expect("opencode model");
    let wrapped = with_open_code_session_header(Arc::new(EchoStreams));

    let mut options = StreamOptions {
        session_id: Some("session-1".to_owned()),
        ..StreamOptions::default()
    };
    let message = wrapped
        .stream(&model, &simple_context(), Some(options.clone()))
        .result()
        .await
        .expect("result");
    assert_eq!(message.response_id.as_deref(), Some("session-1"));

    options.session_id = None;
    let message = wrapped
        .stream(&model, &simple_context(), Some(options))
        .result()
        .await
        .expect("result");
    assert_eq!(message.response_id, None);

    let mut headers = Map::new();
    headers.insert("X-OpenCode-Session".to_owned(), json!("pinned"));
    let mut options = StreamOptions {
        session_id: Some("session-2".to_owned()),
        ..StreamOptions::default()
    };
    options.request.headers = Some(
        [("X-OpenCode-Session".to_owned(), Some("pinned".to_owned()))]
            .into_iter()
            .collect(),
    );
    let message = wrapped
        .stream(&model, &simple_context(), Some(options))
        .result()
        .await
        .expect("result");
    assert_eq!(message.response_id.as_deref(), Some("pinned"));
}

fn fixed_chunk_options() -> RegisterFauxProviderOptions {
    RegisterFauxProviderOptions {
        token_size: Some(super::faux::FauxTokenSize {
            min: Some(1),
            max: Some(1),
        }),
        ..RegisterFauxProviderOptions::default()
    }
}

#[tokio::test]
async fn faux_streams_queued_responses_through_a_models_collection() {
    let faux =
        super::faux::faux_provider(RegisterFauxProviderOptions::default()).expect("faux provider");
    let models = faux_models();
    models.set_provider(faux.provider.clone());
    faux.set_responses(vec![
        faux_assistant_message("hello from faux", FauxAssistantMessageOptions::default()).into(),
    ]);

    let model = models
        .get_models(Some(faux.provider.id()))
        .into_iter()
        .next()
        .expect("faux model");
    let result = models
        .complete_simple(&model, &simple_context(), None, Default::default())
        .await
        .expect("result");
    assert_eq!(result.stop_reason, StopReason::Stop);
    assert_eq!(
        result.content,
        vec![ContentBlock::Text(crate::types::TextContent {
            text: "hello from faux".to_owned(),
            ..Default::default()
        })]
    );
    assert_eq!(faux.state().call_count, 1);
}

#[tokio::test]
async fn faux_streams_an_exact_event_order_for_fixed_size_chunks() {
    let core = create_faux_core(&fixed_chunk_options());
    let message = faux_assistant_message(
        vec![
            faux_thinking("go"),
            faux_text("ok"),
            faux_tool_call("echo", Map::new(), Some("tool-1")),
        ],
        FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::ToolUse),
            ..Default::default()
        },
    );
    core.set_responses(vec![message.into()]);

    let model = core.get_model(None).expect("faux model");
    let events = faux_streams(core)
        .stream(&model, &simple_context(), None)
        .collect()
        .await
        .expect("events");
    let types: Vec<&str> = events.iter().map(event_kind).collect();
    assert_eq!(
        types,
        [
            "start",
            "thinking_start",
            "thinking_delta",
            "thinking_end",
            "text_start",
            "text_delta",
            "text_end",
            "toolcall_start",
            "toolcall_delta",
            "toolcall_end",
            "done",
        ]
    );
    match &events[0] {
        AssistantMessageEvent::Start { partial } => {
            assert_eq!(partial.stop_reason, StopReason::Pending)
        }
        other => panic!("unexpected first event: {other:?}"),
    }
}

fn event_kind(event: &AssistantMessageEvent) -> &'static str {
    match event {
        AssistantMessageEvent::Start { .. } => "start",
        AssistantMessageEvent::TextStart { .. } => "text_start",
        AssistantMessageEvent::TextDelta { .. } => "text_delta",
        AssistantMessageEvent::TextEnd { .. } => "text_end",
        AssistantMessageEvent::ThinkingStart { .. } => "thinking_start",
        AssistantMessageEvent::ThinkingDelta { .. } => "thinking_delta",
        AssistantMessageEvent::ThinkingEnd { .. } => "thinking_end",
        AssistantMessageEvent::ToolcallStart { .. } => "toolcall_start",
        AssistantMessageEvent::ToolcallDelta { .. } => "toolcall_delta",
        AssistantMessageEvent::ToolcallEnd { .. } => "toolcall_end",
        AssistantMessageEvent::Done { .. } => "done",
        AssistantMessageEvent::Error { .. } => "error",
    }
}

#[tokio::test]
async fn faux_simulates_prompt_caching_per_session_id() {
    let core = create_faux_core(&RegisterFauxProviderOptions::default());
    core.set_responses(vec![
        faux_assistant_message("first", FauxAssistantMessageOptions::default()).into(),
        faux_assistant_message("second", FauxAssistantMessageOptions::default()).into(),
    ]);
    let model = core.get_model(None).expect("faux model");
    let streams = faux_streams(core.clone());

    let mut context = Context {
        active_tool_names: None,
        system_prompt: Some("Be concise.".to_owned()),
        messages: vec![user_message("hello")],
        tools: None,
    };
    let options = StreamOptions {
        session_id: Some("session-1".to_owned()),
        cache_retention: Some(CacheRetention::Short),
        ..StreamOptions::default()
    };
    let first = streams
        .stream(&model, &context, Some(options.clone()))
        .result()
        .await
        .expect("first");
    assert_eq!(first.usage.cache_read, 0);
    assert!(first.usage.cache_write > 0);

    context
        .messages
        .push(Message::Assistant(std::sync::Arc::new(first)));
    context.messages.push(user_message("follow up"));

    let second = streams
        .stream(&model, &context, Some(options))
        .result()
        .await
        .expect("second");
    assert!(second.usage.cache_read > 0);
    assert!(second.usage.input + second.usage.cache_read > second.usage.input);
}

#[tokio::test]
async fn faux_does_not_simulate_caching_when_cache_retention_is_none() {
    let core = create_faux_core(&RegisterFauxProviderOptions::default());
    core.set_responses(vec![
        faux_assistant_message("first", FauxAssistantMessageOptions::default()).into(),
        faux_assistant_message("second", FauxAssistantMessageOptions::default()).into(),
    ]);
    let model = core.get_model(None).expect("faux model");
    let streams = faux_streams(core.clone());

    let mut context = Context {
        active_tool_names: None,
        system_prompt: None,
        messages: vec![user_message("hello")],
        tools: None,
    };
    let options = StreamOptions {
        session_id: Some("session-1".to_owned()),
        cache_retention: Some(CacheRetention::None),
        ..StreamOptions::default()
    };
    streams
        .stream(&model, &context, Some(options.clone()))
        .result()
        .await
        .expect("first");
    context.messages.push(user_message("follow up"));
    let second = streams
        .stream(&model, &context, Some(options))
        .result()
        .await
        .expect("second");
    assert_eq!(second.usage.cache_read, 0);
    assert_eq!(second.usage.cache_write, 0);
}

#[tokio::test]
async fn faux_emits_an_error_when_a_response_factory_throws() {
    let core = create_faux_core(&RegisterFauxProviderOptions::default());
    core.set_responses(vec![FauxResponseStep::Factory(Arc::new(
        |_context, _options, _state, _model| Box::pin(async { panic!("boom") }),
    ))]);
    let model = core.get_model(None).expect("faux model");
    let events = faux_streams(core)
        .stream(&model, &simple_context(), None)
        .collect()
        .await
        .expect("events");
    assert_eq!(events.len(), 1);
    match &events[0] {
        AssistantMessageEvent::Error { error, .. } => {
            assert_eq!(error.stop_reason, StopReason::Error);
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

#[tokio::test]
async fn faux_registers_and_unregisters_an_api_provider() {
    let registration = register_faux_provider(RegisterFauxProviderOptions::default())
        .expect("register compat API provider");
    registration.set_responses(vec![
        faux_assistant_message("hello", FauxAssistantMessageOptions::default()).into(),
    ]);
    let model = registration.get_model(None).expect("faux model");
    let message = crate::compat::complete(&model, &simple_context(), None)
        .await
        .expect("result");
    assert_eq!(message.stop_reason, StopReason::Stop);
    registration
        .unregister()
        .expect("unregister compat API provider");
    let failed = crate::compat::stream(&model, &simple_context(), None)
        .result()
        .await
        .expect("result");
    assert_eq!(failed.stop_reason, StopReason::Error);
    assert_eq!(
        failed.error_message.as_deref(),
        Some(&*format!(
            "No API provider registered for api: {}",
            registration.api
        ))
    );
}

#[tokio::test]
async fn faux_records_call_log_and_pending_responses() {
    let core = create_faux_core(&RegisterFauxProviderOptions::default());
    assert_eq!(core.get_pending_response_count(), 0);
    core.set_responses(vec![
        faux_assistant_message("one", FauxAssistantMessageOptions::default()).into(),
    ]);
    core.append_responses(vec![
        faux_assistant_message("two", FauxAssistantMessageOptions::default()).into(),
    ]);
    assert_eq!(core.get_pending_response_count(), 2);

    let model = core.get_model(None).expect("faux model");
    faux_streams(core.clone())
        .stream(&model, &simple_context(), None)
        .result()
        .await
        .expect("result");
    assert_eq!(core.get_pending_response_count(), 1);
    let log = core.get_call_log();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].model_id, model.id);
    let state: FauxProviderState = core.state();
    assert_eq!(state.call_count, 1);
}

/// The `(model, handle, options)` triples a recording provider was asked to cancel.
type CancelCalls = Arc<Mutex<Vec<(Model, DeferredHandle, Option<DeferredCancelOptions>)>>>;

/// Pinned `providers.test.ts` "applies resolved request options to deferred fetch and cancellation":
/// `Models.cancelDeferred` resolves the provider, runs `applyAuth`, and hands the provider the
/// request model plus the resolved options (apiKey/headers/env/transformHeaders).
struct CancelRecordingStreams {
    calls: CancelCalls,
}

impl ProviderStreams for CancelRecordingStreams {
    fn stream(
        &self,
        model: &Model,
        _context: &Context,
        _options: Option<StreamOptions>,
    ) -> crate::types::AssistantMessageEventStream {
        let stream = crate::utils::event_stream::create_assistant_message_event_stream();
        let mut message = faux_assistant_message("ok", FauxAssistantMessageOptions::default());
        message.model = model.id.clone();
        stream.push(AssistantMessageEvent::Done {
            reason: crate::types::DoneReason::Stop,
            message: message.clone(),
        });
        stream.end(Some(message));
        stream
    }

    fn stream_simple(
        &self,
        model: &Model,
        context: &Context,
        options: Option<SimpleStreamOptions>,
    ) -> crate::types::AssistantMessageEventStream {
        self.stream(model, context, options.map(|options| options.stream))
    }

    fn cancel_deferred<'a>(
        &'a self,
        model: &'a Model,
        handle: &'a DeferredHandle,
        options: Option<DeferredCancelOptions>,
    ) -> BoxFuture<'a, Result<(), String>> {
        let recorded = (model.clone(), handle.clone(), options);
        Box::pin(async move {
            self.calls.lock().expect("cancel calls").push(recorded);
            Ok(())
        })
    }

    fn supports_cancel_deferred(&self) -> bool {
        true
    }
}

#[tokio::test]
async fn provider_cancel_deferred_receives_the_resolved_model_and_request_options() {
    let base = get_builtin_model("openai", "gpt-4o").expect("openai model");
    let mut model = base.clone();
    model.provider = "cancel-recording".into();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let models = create_models(None);
    models.set_provider(
        create_provider(CreateProviderOptions {
            id: "cancel-recording".into(),
            name: None,
            base_url: None,
            headers: None,
            auth: None,
            models: vec![model.clone()],
            fetch_models: None,
            restore_models: None,
            filter_models: None,
            images: indexmap::IndexMap::new(),
            api: ProviderApi::Single(Arc::new(CancelRecordingStreams {
                calls: calls.clone(),
            })),
        })
        .expect("provider"),
    );
    let handle = DeferredHandle {
        provider: model.provider.clone(),
        model_id: model.id.clone(),
        api: model.api.clone(),
        id: "response-1".into(),
        expires_at: None,
        poll_after_ms: None,
        data: None,
    };
    let options = ProviderRequestOptions {
        api_key: Some("request-key".into()),
        timeout_ms: Some(200),
        ..ProviderRequestOptions::default()
    };

    models
        .cancel_deferred(&model, &handle, Some(options))
        .await
        .expect("cancel forwards to the provider");

    let calls = calls.lock().expect("cancel calls");
    assert_eq!(calls.len(), 1);
    let (forwarded_model, forwarded_handle, forwarded_options) = &calls[0];
    assert_eq!(forwarded_model.id, model.id);
    assert_eq!(forwarded_handle.id, "response-1");
    let forwarded_options = forwarded_options.as_ref().expect("resolved options");
    assert_eq!(forwarded_options.api_key.as_deref(), Some("request-key"));
    assert_eq!(forwarded_options.timeout_ms, Some(200));
}

#[tokio::test]
async fn models_cancel_deferred_reports_unsupported_capability_and_unknown_providers() {
    let base = get_builtin_model("openai", "gpt-4o").expect("openai model");
    let handle = DeferredHandle {
        provider: "no-cancel".into(),
        model_id: base.id.clone(),
        api: base.api.clone(),
        id: "h".into(),
        expires_at: None,
        poll_after_ms: None,
        data: None,
    };

    let models = create_models(None);
    let mut model = base.clone();
    model.provider = "no-cancel".into();
    models.set_provider(
        create_provider(CreateProviderOptions {
            id: "no-cancel".into(),
            name: None,
            base_url: None,
            headers: None,
            auth: None,
            models: vec![model.clone()],
            fetch_models: None,
            restore_models: None,
            filter_models: None,
            images: indexmap::IndexMap::new(),
            api: ProviderApi::Single(Arc::new(EchoStreams)),
        })
        .expect("provider"),
    );
    let error = models
        .cancel_deferred(&model, &handle, None)
        .await
        .expect_err("unsupported capability");
    assert_eq!(
        error,
        "Provider no-cancel does not support deferred responses"
    );

    let mut unknown = base.clone();
    unknown.provider = "nobody".into();
    let error = models
        .cancel_deferred(&unknown, &handle, None)
        .await
        .expect_err("unknown provider");
    assert_eq!(error, "Unknown provider: nobody");
}

#[tokio::test]
async fn faux_records_cancellation_and_reports_the_cancelled_fetch_in_band() {
    // Pinned providers.test.ts "records cancellation and returns deferred fetch failures in-band".
    let faux =
        super::faux::faux_provider(RegisterFauxProviderOptions::default()).expect("faux provider");
    let models = faux_models();
    models.set_provider(faux.provider.clone());
    faux.set_responses(vec![
        faux_assistant_message("cancelled", FauxAssistantMessageOptions::default()).into(),
    ]);
    let model = models
        .get_models(Some(faux.provider.id()))
        .into_iter()
        .next()
        .expect("faux model");

    let submission = models
        .complete_simple(
            &model,
            &simple_context(),
            Some(SimpleStreamOptions {
                deferred: Some(DeferredOption::Enabled(true)),
                ..SimpleStreamOptions::default()
            }),
            ModelsRequestTransforms::default(),
        )
        .await
        .expect("deferred submission");
    let handle = submission.deferred.clone().expect("deferred handle");

    models
        .cancel_deferred(&model, &handle, None)
        .await
        .expect("cancel forwards to faux");
    assert_eq!(faux.state().cancelled_deferred, vec![handle.clone()]);

    let cancelled = models
        .stream_deferred(&model, &handle, None, ModelsRequestTransforms::default())
        .result()
        .await
        .expect("result");
    assert_eq!(cancelled.stop_reason, StopReason::Error);
    assert!(
        cancelled
            .error_message
            .as_deref()
            .is_some_and(|message| message.contains("was cancelled"))
    );
}

#[tokio::test]
async fn shared_openai_provider_dispatches_its_concrete_image_implementation() {
    // Given a shared provider and an image model with an invalid endpoint.
    let provider = super::openai::openai_provider().expect("provider");
    let mut model = crate::image_models::get_image_model("openai", "gpt-image-2.5-sunburst")
        .expect("model")
        .clone();
    model.base_url = "file:///images".into();
    let mut options = crate::types::ImagesOptions::default();
    options.request.api_key = Some("fixture-key".into());
    // When the provider dispatches image generation without network access.
    let result = provider
        .generate_images(
            &model,
            &crate::types::ImagesContext {
                input: vec![faux_text("draw")],
            },
            Some(options),
        )
        .await
        .expect("image operation");
    // Then the concrete adapter, not a missing-route fallback, reports its setup error.
    assert_eq!(
        result.error_message.as_deref(),
        Some("OpenAI images base URL must use HTTP or HTTPS")
    );
    assert!(
        provider
            .get_all_models()
            .iter()
            .any(|model| matches!(model, crate::types::AnyModel::Image(_)))
    );
}

#[test]
fn shared_openrouter_provider_exposes_image_and_classifier_catalogs() {
    // Given the shared OpenRouter provider.
    let provider = super::openrouter::openrouter_provider().expect("provider");
    // When the heterogeneous catalog is read.
    let models = provider.get_all_models();
    // Then both non-chat operations remain reachable alongside chat models.
    assert!(provider.supports_classification());
    assert!(
        models
            .iter()
            .any(|model| matches!(model, crate::types::AnyModel::Image(_)))
    );
    assert!(
        models
            .iter()
            .any(|model| matches!(model, crate::types::AnyModel::Classifier(_)))
    );
}
