use maho_ai::{
    models::{ModelsPublication, RefreshModelsContext},
    models_store::ModelsStoreEntry,
    oauth::{OAuthCredentials, OAuthLoginCallbacks},
    utils::abort::AbortSignal,
};
use maho_ext_api::{
    EventKind, EventResult, Extension, ExtensionApi, ExtensionEvent, ExtensionFuture,
    ExtensionOAuthConfig, ProviderConfig,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::Write,
    path::Path,
    sync::{Arc, Mutex, OnceLock},
};

#[derive(Default)]
struct Runtime {
    credential: Option<(String, String)>,
    ticket: Option<crate::offpeak::Ticket>,
    task_id: Option<String>,
    pending: Option<PendingTicket>,
}
struct PendingTicket {
    key: String,
    jwt: String,
    receiver: tokio::sync::watch::Receiver<Option<Option<String>>>,
}
async fn acquire_ticket(
    runtime: Arc<Mutex<Runtime>>,
    headers: BTreeMap<String, String>,
    key: String,
    jwt: String,
) -> Option<String> {
    acquire_ticket_from(
        runtime,
        crate::offpeak::TicketClient::new(headers),
        key,
        jwt,
    )
    .await
}
async fn acquire_ticket_from(
    runtime: Arc<Mutex<Runtime>>,
    client: crate::offpeak::TicketClient,
    key: String,
    jwt: String,
) -> Option<String> {
    let mut receiver = {
        let mut state = runtime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(ticket) = &state.ticket
            && ticket.fresh((client.now)(), &key, &jwt)
        {
            return Some(ticket.id.clone());
        }
        if let Some(pending) = &state.pending
            && pending.key == key
            && pending.jwt == jwt
        {
            pending.receiver.clone()
        } else {
            let task = state
                .task_id
                .get_or_insert_with(|| format!("omo-offpeak-{}", uuid::Uuid::new_v4()))
                .clone();
            let (sender, receiver) = tokio::sync::watch::channel(None);
            state.pending = Some(PendingTicket {
                key: key.clone(),
                jwt: jwt.clone(),
                receiver: receiver.clone(),
            });
            let runtime = Arc::clone(&runtime);
            let now = client.now.clone();
            tokio::spawn(async move {
                let id = client.ensure(&jwt, &key, &task).await;
                let mut state = runtime
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if state.credential.as_ref() == Some(&(key.clone(), jwt.clone()))
                    && let Some(id) = &id
                {
                    state.ticket = Some(crate::offpeak::Ticket::new(&key, &jwt, id.clone(), now()));
                }
                if state
                    .pending
                    .as_ref()
                    .is_some_and(|pending| pending.key == key && pending.jwt == jwt)
                {
                    state.pending = None;
                }
                sender.send_replace(Some(id));
            });
            receiver
        }
    };
    loop {
        if let Some(result) = receiver.borrow_and_update().clone() {
            return result;
        }
        if receiver.changed().await.is_err() {
            return None;
        }
    }
}
struct Auth {
    client: crate::oauth::OAuthClient,
    runtime: Arc<Mutex<Runtime>>,
}
impl ExtensionOAuthConfig for Auth {
    fn name(&self) -> &str {
        "GLM ZCode (unofficial)"
    }
    fn login<'a>(
        &'a self,
        callbacks: &'a dyn OAuthLoginCallbacks,
    ) -> ExtensionFuture<'a, OAuthCredentials> {
        Box::pin(self.client.login(callbacks))
    }
    fn refresh_token<'a>(
        &'a self,
        credential: &'a OAuthCredentials,
        signal: &'a AbortSignal,
    ) -> ExtensionFuture<'a, OAuthCredentials> {
        Box::pin(self.client.refresh(credential, signal))
    }
    fn get_api_key(&self, credential: &OAuthCredentials) -> String {
        let jwt = credential
            .get_extra_str("zcodeJwtToken")
            .filter(|value| !value.is_empty());
        let mut runtime = self
            .runtime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        runtime.credential = jwt.map(|jwt| (credential.access.clone(), jwt.into()));
        if runtime.ticket.as_ref().is_some_and(|ticket| {
            ticket.api_key != credential.access || Some(ticket.jwt.as_str()) != jwt
        }) {
            runtime.ticket = None;
        }
        credential.access.clone()
    }
}
fn ascii_env(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty() && value.bytes().all(|byte| (32..=126).contains(&byte)))
}
pub fn device_mid(path: &Path) -> Option<String> {
    let read = || {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|state| {
                state
                    .get("deviceMid")
                    .and_then(Value::as_str)
                    .map(|value| value.trim().to_owned())
            })
            .filter(|value| {
                !value.is_empty() && value.bytes().all(|byte| (32..=126).contains(&byte))
            })
    };
    match std::fs::read_to_string(path) {
        Ok(_) => return read(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    std::fs::create_dir_all(path.parent()?).ok()?;
    let mid = uuid::Uuid::new_v4().to_string();
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(mut file) => {
            file.write_all(
                serde_json::to_string_pretty(&json!({"deviceMid":mid}))
                    .ok()?
                    .as_bytes(),
            )
            .ok()?;
            Some(mid)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => read(),
        Err(_) => None,
    }
}
pub fn source_headers() -> BTreeMap<String, String> {
    source_headers_from(|key| std::env::var(key).ok())
}
pub fn source_headers_from(env: impl Fn(&str) -> Option<String>) -> BTreeMap<String, String> {
    let platform = if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    };
    let arch = if cfg!(target_arch = "x86_64") {
        "x64"
    } else {
        std::env::consts::ARCH
    };
    let version = crate::models::app_version_from(&env);
    let channel = crate::models::printable_ascii(
        &env("ZCODE_RELEASE_CHANNEL")
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "production".into()),
    );
    let os_version = host_os_version().to_owned();
    let locale = ["LC_ALL", "LC_TIME", "LANG"]
        .into_iter()
        .find_map(|key| env(key).filter(|value| !value.is_empty()))
        .unwrap_or_else(|| "en-US".into());
    let language = locale
        .split(['.', '@'])
        .next()
        .unwrap_or("en-US")
        .replace('_', "-");
    let language = if matches!(language.as_str(), "C" | "POSIX") {
        "en-US".into()
    } else {
        language
    };
    let timezone = iana_time_zone::get_timezone().unwrap_or_else(|_| "UTC".into());
    [
        (
            "User-Agent",
            format!("ZCode/{version} ai-sdk/provider-utils/4.0.27 runtime/node.js/22.15.0"),
        ),
        ("HTTP-Referer", "https://zcode.z.ai".into()),
        ("X-Title", "Z Code@electron".into()),
        ("X-ZCode-App-Version", version),
        ("X-Release-Channel", channel),
        ("X-Platform", format!("{platform}-{arch}")),
        ("X-Os-Category", crate::models::os_category(platform).into()),
        ("X-Os-Version", os_version),
        ("X-Client-Language", language),
        ("X-Client-Timezone", timezone),
        ("X-ZCode-Agent", "glm".into()),
    ]
    .into_iter()
    .map(|(key, value)| (key.into(), crate::models::printable_ascii(&value)))
    .filter(|(_, value)| !value.is_empty())
    .collect()
}
// PERF-DIVERGENCE(glm-zcode/index.ts): the port spawned `uname -v` every time the extension registered, on the startup path; the string is now looked up once per process and Linux reads it from procfs. The header value is identical.
/// `uname -v` (`ver` on Windows), looked up once per process.
fn host_os_version() -> &'static str {
    static VERSION: OnceLock<String> = OnceLock::new();
    VERSION.get_or_init(|| {
        if cfg!(target_os = "linux")
            && let Ok(version) = std::fs::read_to_string("/proc/sys/kernel/version")
        {
            return version.trim().to_owned();
        }
        std::process::Command::new(if cfg!(windows) { "cmd" } else { "uname" })
            .args(if cfg!(windows) {
                &["/C", "ver"][..]
            } else {
                &["-v"][..]
            })
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
            .unwrap_or_default()
    })
}
async fn refresh(
    context: RefreshModelsContext,
    headers: BTreeMap<String, String>,
    runtime: Arc<Mutex<Runtime>>,
) -> Result<Vec<maho_ext_api::ProviderModelConfig>, maho_ext_api::ExtensionFailure> {
    refresh_from(
        context,
        headers,
        runtime,
        crate::live_catalog::LIVE_MODELS_URL,
        crate::models::MODELS_DEV_API_URL,
    )
    .await
}
/// glm-zcode/index.ts:53-65 `MODELS`: the static fallback the host keeps when a refresh restores nothing.
fn static_models() -> Vec<maho_ext_api::ProviderModelConfig> {
    let mut model = crate::models::model_config("glm-5.3".into(), "GLM-5.3".into());
    model.base_url = Some(crate::models::resolve_base_url());
    vec![model]
}
/// glm-zcode/index.ts:68-81 `credentialApiKey`.
fn credential_api_key(context: &RefreshModelsContext) -> Option<&str> {
    context
        .credential
        .as_ref()
        .and_then(
            |credential| match credential.get("type").and_then(Value::as_str) {
                Some("oauth") => credential.get("access").and_then(Value::as_str),
                Some("api_key") => credential.get("key").and_then(Value::as_str),
                _ => None,
            },
        )
        .filter(|key| !key.is_empty())
}
/// glm-zcode/index.ts:133-151 `offPeakActiveFor`: window + entitlement + a usable JWT; the ticket warms up in the background.
async fn off_peak_active_for(
    context: &RefreshModelsContext,
    headers: &BTreeMap<String, String>,
    runtime: &Arc<Mutex<Runtime>>,
) -> bool {
    if std::env::var("ZCODE_OFFPEAK_ENABLE").ok().as_deref() != Some("1") {
        return false;
    }
    if !crate::offpeak::is_window(crate::oauth::now_ms())
        || !context.allow_network
        || context.signal.aborted()
    {
        return false;
    }
    let Some(credential) = context
        .credential
        .as_ref()
        .filter(|credential| credential.get("type").and_then(Value::as_str) == Some("oauth"))
    else {
        return false;
    };
    let (Some(jwt), Some(key)) = (
        credential
            .get("zcodeJwtToken")
            .and_then(Value::as_str)
            .filter(|jwt| !jwt.is_empty()),
        credential_api_key(context),
    ) else {
        return false;
    };
    if !crate::offpeak::TicketClient::new(headers.clone())
        .availability(jwt, key)
        .await
    {
        return false;
    }
    tokio::spawn(acquire_ticket(
        Arc::clone(runtime),
        headers.clone(),
        key.to_owned(),
        jwt.to_owned(),
    ));
    true
}
async fn refresh_from(
    context: RefreshModelsContext,
    headers: BTreeMap<String, String>,
    runtime: Arc<Mutex<Runtime>>,
    live_url: &str,
    catalog_url: &str,
) -> Result<Vec<maho_ext_api::ProviderModelConfig>, maho_ext_api::ExtensionFailure> {
    // glm-zcode/index.ts:89-92 `restoreStored` + :178: an empty restore is `undefined` (the host keeps the
    // static models); a restored snapshot is routed like any other result.
    let restored = crate::models::stored_to_config(context.stored.as_ref());
    let restore = |active: bool| {
        if restored.is_empty() {
            static_models()
        } else {
            crate::offpeak::route(restored.clone(), active)
        }
    };
    if !context.allow_network
        || context.signal.aborted()
        || (context.force != Some(true)
            && context
                .stored
                .as_ref()
                .and_then(|entry| entry.checked_at)
                .is_some_and(|checked| {
                    crate::oauth::now_ms() - checked.to_string().parse::<f64>().unwrap_or(0.0)
                        < 86_400_000.0
                }))
    {
        if restored.is_empty() {
            return Ok(static_models());
        }
        return Ok(restore(
            off_peak_active_for(&context, &headers, &runtime).await,
        ));
    }
    let key = credential_api_key(&context);
    let client = maho_ai::utils::http_client::client();
    let mut models = if let Some(key) = key {
        crate::live_catalog::fetch_live(&client, live_url, key, &headers, &context.signal)
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let from_live = !models.is_empty();
    if models.is_empty() {
        let fetched = async {
            let response = client
                .get(catalog_url)
                .timeout(std::time::Duration::from_secs(30))
                .send()
                .await
                .ok()?;
            if !response.status().is_success() {
                return None;
            }
            response
                .json::<Value>()
                .await
                .ok()
                .map(|payload| crate::models::parse_catalog(&payload))
        };
        models = tokio::select! { _ = context.signal.cancelled() => Vec::new(), models = fetched => models.unwrap_or_default() };
    }
    if models.is_empty() && restored.is_empty() {
        return Ok(static_models());
    }
    let active = off_peak_active_for(&context, &headers, &runtime).await;
    if models.is_empty() {
        return Ok(restore(active));
    }
    models = crate::offpeak::route(models, active);
    let checked_at = crate::oauth::now_ms().floor().to_string().parse().ok();
    if context
        .publish(ModelsPublication {
            persist: Some(Some(ModelsStoreEntry {
                models: crate::models::persisted(&models),
                checked_at,
                ..Default::default()
            })),
            update: None,
        })
        .await
        .is_err()
    {
        if !from_live {
            return Ok(restore(active));
        }
        let fetched = async {
            let response = client
                .get(catalog_url)
                .timeout(std::time::Duration::from_secs(30))
                .send()
                .await
                .ok()?;
            if !response.status().is_success() {
                return None;
            }
            response
                .json::<Value>()
                .await
                .ok()
                .map(|payload| crate::models::parse_catalog(&payload))
        };
        let fallback = tokio::select! { _ = context.signal.cancelled() => Vec::new(), models = fetched => models.unwrap_or_default() };
        if fallback.is_empty() {
            return Ok(restore(active));
        }
        if context
            .publish(ModelsPublication {
                persist: Some(Some(ModelsStoreEntry {
                    models: crate::models::persisted(&fallback),
                    checked_at,
                    ..Default::default()
                })),
                update: None,
            })
            .await
            .is_err()
        {
            return Ok(restore(active));
        }
        return Ok(crate::offpeak::route(fallback, active));
    }
    Ok(models)
}
pub struct ZcodeOAuth;
async fn prepare_request(
    mut model: maho_ai::types::Model,
    options: Option<maho_ai::types::SimpleStreamOptions>,
    runtime: Arc<Mutex<Runtime>>,
    signing: Arc<crate::signing::Signing>,
    ticket_client: crate::offpeak::TicketClient,
    state: impl Fn() -> (bool, f64),
    fallback: impl Fn() -> String,
) -> (maho_ai::types::Model, maho_ai::types::SimpleStreamOptions) {
    let mut options = options.unwrap_or_default();
    let key = options.stream.request.api_key.clone().unwrap_or_default();
    let (credential, ticket) = {
        let state = runtime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (
            state
                .credential
                .clone()
                .filter(|(cached, _)| cached == &key),
            state.ticket.clone(),
        )
    };
    let enabled = state().0;
    let ticket_id = if enabled
        && let Some((_, jwt)) = &credential
        && crate::offpeak::is_window(state().1)
    {
        if let Some(ticket) = ticket.filter(|ticket| ticket.fresh(state().1, &key, jwt)) {
            Some(ticket.id)
        } else {
            tokio::time::timeout(
                std::time::Duration::from_secs(60),
                acquire_ticket_from(runtime, ticket_client, key.clone(), jwt.clone()),
            )
            .await
            .ok()
            .flatten()
        }
    } else {
        None
    };
    let mut request_headers = options.stream.request.headers.take().unwrap_or_default();
    if let (Some(id), Some((_, jwt))) = (ticket_id, credential)
        && crate::offpeak::is_window(state().1)
        && state().0
    {
        for header in crate::offpeak::SIGNATURE_HEADERS {
            request_headers.remove(header);
        }
        for (key, value) in crate::offpeak::request_headers(&jwt, &key, &id) {
            request_headers.insert(key, Some(value));
        }
    } else {
        model.base_url = fallback();
        let mut signing_input = request_headers.clone();
        signing_input.insert("Authorization".into(), Some(format!("Bearer {key}")));
        for (key, value) in signing.resolve(&signing_input).await {
            request_headers.insert(key, Some(value));
        }
    }
    options.stream.request.headers = Some(request_headers);
    (model, options)
}
fn add_device_metadata(payload: &mut Value, provider: &str, device: Option<&str>) {
    if provider != "glm-zcode"
        || !payload.is_object()
        || payload.pointer("/metadata/user_id").is_some()
    {
        return;
    }
    if let Some(device) = device {
        if !payload.get("metadata").is_some_and(Value::is_object) {
            payload["metadata"] = json!({});
        }
        payload["metadata"]["user_id"] = json!(
            json!({"device_id":device,"account_uuid":"","session_id":crate::signing::session_id()})
                .to_string()
        );
    }
}
fn stream_after_setup(
    setup: impl std::future::Future<Output = maho_ai::types::AssistantMessageEventStream>
    + Send
    + 'static,
) -> maho_ai::types::AssistantMessageEventStream {
    let outer = maho_ai::utils::event_stream::create_assistant_message_event_stream();
    let stream = outer.clone();
    let controller = maho_ai::utils::abort::AbortController::new();
    let signal = controller.signal();
    let (source_tx, source_rx) = tokio::sync::oneshot::channel();
    outer.forward_cancellation_after(async move {
        controller.abort(None);
        source_rx.await.ok()
    });
    let relay = tokio::spawn(async move {
        let inner = tokio::select! {
            biased;
            () = signal.cancelled() => return,
            inner = setup => inner,
        };
        if source_tx.send(inner.clone()).is_err() {
            if let Err(error) = inner.cancel().await {
                stream.fail(error);
            }
            return;
        }
        loop {
            let event = tokio::select! {
                biased;
                () = signal.cancelled() => return,
                event = inner.next() => event,
            };
            match event {
                Ok(Some(event)) => stream.push(event),
                Ok(None) => break,
                Err(error) => {
                    stream.fail(error);
                    return;
                }
            }
        }
        match inner.result_if_ready() {
            Some(Ok(result)) => stream.end(Some(result)),
            Some(Err(error)) => stream.fail(error),
            None => stream.end(None),
        }
    });
    outer.set_cancellation_task(relay);
    outer
}
impl Extension for ZcodeOAuth {
    fn register(&self, api: &mut ExtensionApi) {
        static DEVICE: OnceLock<Option<String>> = OnceLock::new();
        let default_device = DEVICE
            .get_or_init(|| {
                std::env::var_os("HOME").and_then(|home| {
                    device_mid(&Path::new(&home).join(".zcode/v2/telemetry-state.json"))
                })
            })
            .clone();
        register_with_device(api, default_device);
    }
}
fn register_with_device(api: &mut ExtensionApi, default_device: Option<String>) {
    api.on(
        EventKind::BeforeProviderRequest,
        Arc::new(move |event, _| {
            if let ExtensionEvent::BeforeProviderRequest {
                payload,
                model: Some(model),
                ..
            } = event
            {
                let device = ascii_env("ZCODE_DEVICE_ID").or_else(|| default_device.clone());
                add_device_metadata(payload, &model.provider, device.as_deref());
            }
            Box::pin(async { Ok(EventResult::None) })
        }),
    );
    let signing = Arc::new(crate::signing::Signing::default());
    let hook_signing = Arc::clone(&signing);
    api.on(
        EventKind::BeforeProviderHeaders,
        Arc::new(move |event, _| {
            let signing = Arc::clone(&hook_signing);
            Box::pin(async move {
                if let ExtensionEvent::BeforeProviderHeaders { headers } = event {
                    for (key, value) in signing.resolve(headers).await {
                        headers.insert(key, Some(value));
                    }
                }
                Ok(EventResult::None)
            })
        }),
    );
    let runtime = Arc::new(Mutex::new(Runtime::default()));
    let headers = source_headers();
    let auth = Arc::new(maho_ext_host::oauth::ExtensionOAuthAdapter::new(Arc::new(
        Auth {
            client: Default::default(),
            runtime: Arc::clone(&runtime),
        },
    )));
    let refresh_runtime = Arc::clone(&runtime);
    let refresh_headers = headers.clone();
    let config = ProviderConfig {
        name: Some("GLM ZCode (unofficial)".into()),
        api: Some("anthropic-messages".into()),
        auth_header: Some(true),
        headers: Some(headers.clone()),
        models: Some(static_models()),
        oauth: Some(auth),
        refresh_models: Some(Arc::new(move |context| {
            Box::pin(refresh(
                context,
                refresh_headers.clone(),
                Arc::clone(&refresh_runtime),
            ))
        })),
        stream_simple: Some(Arc::new(move |model, context, options| {
            if !crate::offpeak::is_routed(Some(model.base_url.as_str())) {
                return maho_ai::providers::anthropic::stream_simple_anthropic(
                    model, context, options,
                );
            }
            let model = model.clone();
            let context = context.clone();
            let runtime = Arc::clone(&runtime);
            let headers = headers.clone();
            let signing = Arc::clone(&signing);
            stream_after_setup(async move {
                let (model, options) = prepare_request(
                    model,
                    options,
                    runtime,
                    signing,
                    crate::offpeak::TicketClient::new(headers),
                    || {
                        (
                            std::env::var("ZCODE_OFFPEAK_ENABLE").ok().as_deref() == Some("1"),
                            crate::oauth::now_ms(),
                        )
                    },
                    crate::models::resolve_base_url,
                )
                .await;
                maho_ai::providers::anthropic::stream_simple_anthropic(
                    &model,
                    &context,
                    Some(options),
                )
            })
        })),
        ..Default::default()
    };
    if let Err(error) = api.register_provider("glm-zcode", config) {
        maho_ext_api::diagnostic(&format!(
            "glm-zcode: registration failed ({})",
            crate::oauth::redact_secrets(&error.to_string())
        ));
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn cancellation_drops_pending_setup_before_acknowledgement() {
        struct Release(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for Release {
            fn drop(&mut self) {
                self.0
                    .take()
                    .expect("release sender")
                    .send(())
                    .expect("release subscriber");
            }
        }
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (released_tx, mut released_rx) = tokio::sync::oneshot::channel();
        let stream = stream_after_setup(async move {
            let _release = Release(Some(released_tx));
            entered_tx.send(()).expect("setup subscriber");
            std::future::pending().await
        });
        let bound = std::time::Duration::from_secs(5);
        tokio::time::timeout(bound, entered_rx)
            .await
            .expect("setup deadline")
            .expect("setup");
        tokio::time::timeout(bound, stream.cancel())
            .await
            .expect("cancel deadline")
            .expect("cancel");
        assert_eq!(released_rx.try_recv(), Ok(()));
    }

    #[tokio::test]
    async fn cancellation_awaits_terminal_upstream_resource_release() {
        let inner = maho_ai::utils::event_stream::create_assistant_message_event_stream();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        inner.set_cancellation_handler(Box::new(move || {
            Box::pin(async move {
                entered_tx.send(()).expect("cleanup subscriber");
                release_rx.await.expect("release");
                Ok(())
            })
        }));
        inner.end(None);
        let outer = stream_after_setup(async move { inner });
        let bound = std::time::Duration::from_secs(5);
        assert!(
            tokio::time::timeout(bound, outer.next())
                .await
                .expect("relay deadline")
                .expect("event")
                .is_none()
        );
        let cancellation = tokio::spawn(async move { outer.cancel().await });
        tokio::time::timeout(bound, entered_rx)
            .await
            .expect("cleanup deadline")
            .expect("cleanup");
        assert!(!cancellation.is_finished());
        release_tx.send(()).expect("release subscriber");
        tokio::time::timeout(bound, cancellation)
            .await
            .expect("cancel deadline")
            .expect("task")
            .expect("cancel");
    }

    #[tokio::test]
    async fn relay_retains_structured_error_cause_through_cancellation() {
        let message: maho_ai::types::AssistantMessage = serde_json::from_value(json!({
            "role": "assistant", "content": [], "api": "faux", "provider": "faux",
            "model": "fixture", "usage": {"input":0,"output":0,"cacheRead":0,"cacheWrite":0,
                "totalTokens":0,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},
            "stopReason": "error", "timestamp": 0,
            "errorCause": {"type":"usage_limit","scope":"account"}
        })).expect("assistant message");
        let expected = message.clone();
        let inner = maho_ai::utils::event_stream::create_assistant_message_event_stream();
        inner.end(Some(message));
        let outer = stream_after_setup(async move { inner });
        let bound = std::time::Duration::from_secs(5);
        let actual = tokio::time::timeout(bound, outer.result())
            .await
            .expect("result deadline")
            .expect("result");
        tokio::time::timeout(bound, outer.cancel())
            .await
            .expect("cancel deadline")
            .expect("cancel");
        assert_eq!(
            actual.error_cause,
            Some(maho_ai::types::AssistantErrorCause::UsageLimit {
                scope: maho_ai::types::UsageLimitScope::Account,
            })
        );
        assert_eq!(actual, expected);
        assert_eq!(outer.result_if_ready(), Some(Ok(expected)));
    }

    #[derive(Default)]
    pub(super) struct ProviderCapture(pub(super) Mutex<Option<ProviderConfig>>);
    impl maho_ext_api::ExtensionProviderActions for ProviderCapture {
        fn register_provider(
            &self,
            registration: maho_ext_api::ProviderRegistration,
            _: &str,
        ) -> Result<(), maho_ext_api::ExtensionFailure> {
            let maho_ext_api::ProviderRegistration::Config { name, config } = registration else {
                panic!("unexpected provider registration")
            };
            assert_eq!(name, "glm-zcode");
            *self.0.lock().unwrap() = Some(*config);
            Ok(())
        }
        fn unregister_provider(
            &self,
            _: &str,
            _: &str,
        ) -> Result<(), maho_ext_api::ExtensionFailure> {
            Ok(())
        }
    }
    #[test]
    fn native_registration_binds_provider_oauth_refresh_stream_and_hooks() {
        let runtime = maho_ext_api::ExtensionRuntime::default();
        let capture = Arc::new(ProviderCapture::default());
        runtime.bind_providers(capture.clone()).unwrap();
        let mut api = ExtensionApi::new(
            maho_ext_api::LoadedExtension::new(
                "fixture",
                std::env::current_dir().unwrap(),
                Default::default(),
            ),
            Default::default(),
            Default::default(),
            runtime,
        );
        ZcodeOAuth.register(&mut api);
        let capture = capture.0.lock().unwrap();
        let config = capture.as_ref().unwrap();
        assert_eq!(config.api.as_deref(), Some("anthropic-messages"));
        assert_eq!(config.auth_header, Some(true));
        assert!(config.oauth.is_some());
        assert!(config.refresh_models.is_some());
        assert!(config.stream_simple.is_some());
        assert_eq!(config.models.as_ref().unwrap()[0].id, "glm-5.3");
        assert!(
            api.registered
                .handlers
                .contains_key(&EventKind::BeforeProviderRequest)
        );
        assert!(
            api.registered
                .handlers
                .contains_key(&EventKind::BeforeProviderHeaders)
        );
    }
    #[test]
    fn credential_resolution_keeps_matching_ticket_and_clears_foreign_or_missing_jwt() {
        let runtime = Arc::new(Mutex::new(Runtime {
            ticket: Some(crate::offpeak::Ticket::new(
                "key",
                "jwt",
                "ticket".into(),
                0.0,
            )),
            ..Default::default()
        }));
        let auth = Auth {
            client: Default::default(),
            runtime: runtime.clone(),
        };
        let credential: OAuthCredentials = serde_json::from_value(
            json!({"access":"key","refresh":"refresh","expires":0,"zcodeJwtToken":"jwt"}),
        )
        .unwrap();
        assert_eq!(auth.get_api_key(&credential), "key");
        assert_eq!(
            runtime.lock().unwrap().ticket.as_ref().unwrap().id,
            "ticket"
        );
        let foreign: OAuthCredentials = serde_json::from_value(
            json!({"access":"other","refresh":"refresh","expires":0,"zcodeJwtToken":"jwt"}),
        )
        .unwrap();
        assert_eq!(auth.get_api_key(&foreign), "other");
        assert!(runtime.lock().unwrap().ticket.is_none());
        let missing: OAuthCredentials =
            serde_json::from_value(json!({"access":"other","refresh":"refresh","expires":0}))
                .unwrap();
        assert_eq!(auth.get_api_key(&missing), "other");
        assert!(runtime.lock().unwrap().credential.is_none());
    }
    #[tokio::test]
    async fn failed_catalogs_restore_existing_snapshot_without_persisting() {
        use maho_ai::models_store::ModelsStore;
        let store = Arc::new(maho_ai::models_store::InMemoryModelsStore::new());
        let stored = ModelsStoreEntry {
            models: crate::models::persisted(&[crate::models::model_config(
                "stored".into(),
                "Stored".into(),
            )]),
            checked_at: Some(0),
            ..Default::default()
        };
        store.write("glm-zcode", &stored, None).await.unwrap();
        let observed = Arc::new(Mutex::new(Vec::new()));
        let models = maho_ai::models::create_models(Some(maho_ai::models::CreateModelsOptions {
            models_store: Some(store.clone()),
            auth: Some(Arc::new(KeyAuth)),
        }));
        models.set_provider(Arc::new(RefreshProvider {
            urls: ("invalid-live-url".into(), "invalid-catalog-url".into()),
            observed: observed.clone(),
        }));
        let result = models
            .refresh(maho_ai::models::ModelsRefreshOptions {
                allow_network: Some(true),
                ..Default::default()
            })
            .await;
        assert!(result.errors.is_empty());
        assert_eq!(observed.lock().unwrap()[0].id, "stored");
        assert_eq!(store.read("glm-zcode", None).await.unwrap(), Some(stored));
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn the_os_version_is_what_uname_prints() {
        let output = std::process::Command::new("uname")
            .arg("-v")
            .output()
            .unwrap();
        assert_eq!(
            host_os_version(),
            String::from_utf8_lossy(&output.stdout).trim()
        );
    }
    #[test]
    fn recovered_source_headers_preserve_override_and_filter_control_channel() {
        fn env(key: &str) -> Option<String> {
            match key {
                "ZCODE_APP_VERSION" => Some("9.9.9".into()),
                "ZCODE_RELEASE_CHANNEL" => Some("\u{1}".into()),
                _ => None,
            }
        }
        let headers = source_headers_from(env);
        assert_eq!(headers["X-ZCode-App-Version"], "9.9.9");
        assert!(headers["User-Agent"].starts_with("ZCode/9.9.9 ai-sdk/provider-utils/4.0.27"));
        assert!(!headers.contains_key("X-Release-Channel"));
        assert!(!headers.contains_key("X-ZCode-Version"));
    }
    #[test]
    fn recovered_device_metadata_keeps_process_uuid() {
        let mut first = json!({});
        add_device_metadata(&mut first, "glm-zcode", Some("fixture-device"));
        let metadata: Value =
            serde_json::from_str(first["metadata"]["user_id"].as_str().unwrap()).unwrap();
        let session = metadata["session_id"].as_str().unwrap();
        assert_eq!(uuid::Uuid::parse_str(session).unwrap().get_version_num(), 4);
        assert!(!session.contains("omo-offpeak"));
        let mut second = json!({});
        add_device_metadata(&mut second, "glm-zcode", Some("fixture-device"));
        let second: Value =
            serde_json::from_str(second["metadata"]["user_id"].as_str().unwrap()).unwrap();
        assert_eq!(second["session_id"], metadata["session_id"]);
    }
    #[tokio::test]
    async fn deferred_ticket_rechecks_disabled_flag_and_closed_window() {
        use std::io::{BufRead, Write};
        for close_window in [false, true] {
            let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let (accepted, seen) = tokio::sync::oneshot::channel();
            let (release, ready) = std::sync::mpsc::channel();
            let peer = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(3)))
                    .unwrap();
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                loop {
                    line.clear();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                }
                accepted.send(()).unwrap();
                ready
                    .recv_timeout(std::time::Duration::from_secs(3))
                    .unwrap();
                let body = json!({"ticket_id":"late","state":"ready"}).to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            });
            let runtime = Arc::new(Mutex::new(Runtime {
                credential: Some(("key".into(), "jwt".into())),
                ..Default::default()
            }));
            let state = Arc::new(Mutex::new((true, 100.0)));
            let state_reader = state.clone();
            let model = crate::models::persisted(&[crate::models::model_config(
                "flash".into(),
                "Flash".into(),
            )])
            .remove(0);
            let mut options = maho_ai::types::SimpleStreamOptions::default();
            options.stream.request.api_key = Some("key".into());
            let request = tokio::spawn(async move {
                prepare_request(
                    model,
                    Some(options),
                    runtime,
                    Arc::new(crate::signing::Signing::default()),
                    crate::offpeak::TicketClient {
                        base,
                        ..crate::offpeak::TicketClient::new(BTreeMap::new())
                    },
                    || *state_reader.lock().unwrap(),
                    || "http://fixture/fallback".into(),
                )
                .await
            });
            tokio::time::timeout(std::time::Duration::from_secs(3), seen)
                .await
                .unwrap()
                .unwrap();
            *state.lock().unwrap() = if close_window {
                (true, 3_600_000.0)
            } else {
                (false, 100.0)
            };
            release.send(()).unwrap();
            let (model, options) = request.await.unwrap();
            assert_eq!(model.base_url, "http://fixture/fallback");
            assert_eq!(options.stream.request.api_key.as_deref(), Some("key"));
            assert!(
                !options
                    .stream
                    .request
                    .headers
                    .unwrap()
                    .contains_key("X-Off-Peak-Ticket-ID")
            );
            peer.join().unwrap();
        }
    }
    #[tokio::test]
    async fn prepared_offpeak_request_reaches_native_anthropic_wire_with_ticket_auth() {
        use std::io::{BufRead, Read, Write};
        maho_ai::api_registry::register_builtin_api_provider(
            "anthropic-messages",
            maho_ai::api::anthropic_messages_lazy::anthropic_messages_api(),
        );
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let peer = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(3)))
                .unwrap();
            let mut reader = std::io::BufReader::new(socket.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert!(line.starts_with("POST /v1/messages "), "{line}");
            let mut length = 0;
            let mut headers = String::new();
            loop {
                line.clear();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                } else if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                headers.push_str(&line.to_lowercase());
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&body).unwrap()["model"],
                "flash"
            );
            assert!(headers.contains("authorization: bearer jwt"));
            assert!(headers.contains("x-off-peak-ticket-id: ticket"));
            assert!(headers.contains("x-coding-plan-api-key: key"));
            assert!(!headers.contains("x-client-sig:"));
            let frames = [
                json!({"type":"message_start","message":{"id":"fixture","usage":{"input_tokens":1,"output_tokens":0}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"OK"}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}),
                json!({"type":"message_stop"}),
            ];
            let body = frames
                .iter()
                .map(|frame| {
                    format!(
                        "event: {}\ndata: {frame}\n\n",
                        frame["type"].as_str().unwrap()
                    )
                })
                .collect::<String>();
            write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
        });
        let runtime = Arc::new(Mutex::new(Runtime {
            credential: Some(("key".into(), "jwt".into())),
            ticket: Some(crate::offpeak::Ticket::new(
                "key",
                "jwt",
                "ticket".into(),
                0.0,
            )),
            ..Default::default()
        }));
        let model = crate::models::persisted(&[crate::models::model_config(
            "flash".into(),
            "Flash".into(),
        )])
        .remove(0);
        let mut options = maho_ai::types::SimpleStreamOptions::default();
        options.stream.request.api_key = Some("key".into());
        options.stream.request.max_retries = Some(0);
        let (mut model, options) = prepare_request(
            model,
            Some(options),
            runtime,
            Arc::new(crate::signing::Signing::default()),
            crate::offpeak::TicketClient::new(BTreeMap::new()),
            || (true, 100.0),
            || "invalid-fallback".into(),
        )
        .await;
        model.base_url = base;
        let stream = maho_ai::providers::anthropic::stream_simple_anthropic(
            &model,
            &maho_ai::types::Context::default(),
            Some(options),
        );
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), stream.result())
            .await
            .unwrap()
            .unwrap();
        let result = serde_json::to_value(result).unwrap();
        assert!(
            result["content"]
                .as_array()
                .unwrap()
                .iter()
                .any(|block| block["text"] == "OK"),
            "{result}"
        );
        peer.join().unwrap();
    }
    #[tokio::test]
    async fn warm_ticket_request_selects_jwt_and_strips_signature_headers() {
        let runtime = Arc::new(Mutex::new(Runtime {
            credential: Some(("key".into(), "jwt".into())),
            ticket: Some(crate::offpeak::Ticket::new(
                "key",
                "jwt",
                "ticket".into(),
                0.0,
            )),
            ..Default::default()
        }));
        let mut model = crate::models::persisted(&[crate::models::model_config(
            "flash".into(),
            "Flash".into(),
        )])
        .remove(0);
        model.base_url = crate::offpeak::OFFPEAK_BASE_URL.into();
        let mut options = maho_ai::types::SimpleStreamOptions::default();
        options.stream.request.api_key = Some("key".into());
        options.stream.request.headers = Some(BTreeMap::from([
            ("X-Client-Sig".into(), Some("stale".into())),
            ("keep".into(), Some("value".into())),
        ]));
        let (model, options) = prepare_request(
            model,
            Some(options),
            runtime,
            Arc::new(crate::signing::Signing::default()),
            crate::offpeak::TicketClient::new(BTreeMap::new()),
            || (true, 100.0),
            || "invalid-fallback".into(),
        )
        .await;
        assert_eq!(model.base_url, crate::offpeak::OFFPEAK_BASE_URL);
        assert_eq!(options.stream.request.api_key.as_deref(), Some("key"));
        let headers = options.stream.request.headers.unwrap();
        assert_eq!(headers["Authorization"].as_deref(), Some("Bearer jwt"));
        assert_eq!(headers["X-Off-Peak-Ticket-ID"].as_deref(), Some("ticket"));
        assert_eq!(headers["X-Coding-Plan-Api-Key"].as_deref(), Some("key"));
        assert!(!headers.contains_key("X-Client-Sig"));
        assert_eq!(headers["keep"].as_deref(), Some("value"));
    }
    #[tokio::test]
    async fn disabled_or_foreign_credential_uses_fallback_without_ticket_auth() {
        for (enabled, key) in [(false, "key"), (true, "other")] {
            let runtime = Arc::new(Mutex::new(Runtime {
                credential: Some(("key".into(), "jwt".into())),
                ticket: Some(crate::offpeak::Ticket::new(
                    "key",
                    "jwt",
                    "ticket".into(),
                    0.0,
                )),
                ..Default::default()
            }));
            let mut model = crate::models::persisted(&[crate::models::model_config(
                "flash".into(),
                "Flash".into(),
            )])
            .remove(0);
            model.base_url = crate::offpeak::OFFPEAK_BASE_URL.into();
            let mut options = maho_ai::types::SimpleStreamOptions::default();
            options.stream.request.api_key = Some(key.into());
            options.stream.request.headers = Some(BTreeMap::from([(
                "Authorization".into(),
                Some(format!("Bearer {key}")),
            )]));
            let (model, options) = prepare_request(
                model,
                Some(options),
                runtime,
                Arc::new(crate::signing::Signing::default()),
                crate::offpeak::TicketClient::new(BTreeMap::new()),
                || (enabled, 100.0),
                || "http://fixture/fallback".into(),
            )
            .await;
            assert_eq!(model.base_url, "http://fixture/fallback");
            assert_eq!(options.stream.request.api_key.as_deref(), Some(key));
            let headers = options.stream.request.headers.unwrap();
            assert!(!headers.contains_key("X-Off-Peak-Ticket-ID"));
            assert_eq!(headers["Authorization"], Some(format!("Bearer {key}")));
        }
    }
    #[tokio::test]
    async fn offline_and_fresh_snapshots_restore_without_network_or_persistence_changes() {
        use maho_ai::models_store::ModelsStore;
        for allow_network in [false, true] {
            let store = Arc::new(maho_ai::models_store::InMemoryModelsStore::new());
            let stored = ModelsStoreEntry {
                models: crate::models::persisted(&[crate::models::model_config(
                    "stored".into(),
                    "Stored".into(),
                )]),
                checked_at: Some(i64::MAX),
                ..Default::default()
            };
            store.write("glm-zcode", &stored, None).await.unwrap();
            let observed = Arc::new(Mutex::new(Vec::new()));
            let models =
                maho_ai::models::create_models(Some(maho_ai::models::CreateModelsOptions {
                    models_store: Some(store.clone()),
                    auth: Some(Arc::new(KeyAuth)),
                }));
            models.set_provider(Arc::new(RefreshProvider {
                urls: ("invalid-live-url".into(), "invalid-catalog-url".into()),
                observed: observed.clone(),
            }));
            let result = models
                .refresh(maho_ai::models::ModelsRefreshOptions {
                    allow_network: Some(allow_network),
                    ..Default::default()
                })
                .await;
            assert!(result.errors.is_empty());
            assert_eq!(observed.lock().unwrap()[0].id, "stored");
            assert_eq!(store.read("glm-zcode", None).await.unwrap(), Some(stored));
        }
    }
    #[tokio::test]
    async fn empty_restore_keeps_static_default_instead_of_clearing_the_catalog() {
        let observed = Arc::new(Mutex::new(Vec::new()));
        let models = maho_ai::models::create_models(Some(maho_ai::models::CreateModelsOptions {
            models_store: Some(Arc::new(maho_ai::models_store::InMemoryModelsStore::new())),
            auth: Some(Arc::new(KeyAuth)),
        }));
        models.set_provider(Arc::new(RefreshProvider {
            urls: ("invalid-live-url".into(), "invalid-catalog-url".into()),
            observed: observed.clone(),
        }));
        let result = models
            .refresh(maho_ai::models::ModelsRefreshOptions {
                allow_network: Some(false),
                ..Default::default()
            })
            .await;
        assert!(result.errors.is_empty());
        let observed = observed.lock().unwrap();
        assert_eq!(observed.len(), 1);
        assert_eq!(observed[0].id, "glm-5.3");
        assert_eq!(
            observed[0].base_url.as_deref(),
            Some(crate::models::resolve_base_url().as_str())
        );
    }
    #[tokio::test]
    async fn concurrent_ticket_waiters_share_one_acquisition_and_clear_pending() {
        use std::io::{BufRead, Write};
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let runtime = Arc::new(Mutex::new(Runtime {
            credential: Some(("key".into(), "jwt".into())),
            ..Default::default()
        }));
        let (accepted, seen) = tokio::sync::oneshot::channel();
        let (release, ready) = std::sync::mpsc::channel();
        let peer = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            loop {
                line.clear();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
            }
            accepted.send(()).unwrap();
            ready
                .recv_timeout(std::time::Duration::from_secs(3))
                .unwrap();
            let body = json!({"ticket_id":"shared","state":"ready"}).to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let first_runtime = runtime.clone();
        let first_base = base.clone();
        let first = tokio::spawn(async move {
            acquire_ticket_from(
                first_runtime,
                crate::offpeak::TicketClient {
                    base: first_base,
                    ..crate::offpeak::TicketClient::new(BTreeMap::new())
                },
                "key".into(),
                "jwt".into(),
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(3), seen)
            .await
            .unwrap()
            .unwrap();
        let mut second = Box::pin(acquire_ticket_from(
            runtime.clone(),
            crate::offpeak::TicketClient {
                base,
                ..crate::offpeak::TicketClient::new(BTreeMap::new())
            },
            "key".into(),
            "jwt".into(),
        ));
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(
                second.as_mut().poll(cx).is_pending()
            ))
            .await
        );
        release.send(()).unwrap();
        assert_eq!(first.await.unwrap().as_deref(), Some("shared"));
        assert_eq!(second.await.as_deref(), Some("shared"));
        assert!(runtime.lock().unwrap().pending.is_none());
        peer.join().unwrap();
    }
    #[tokio::test]
    async fn failed_ticket_is_retried_with_same_task_identity() {
        use std::io::{BufRead, Read, Write};
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let peer = std::thread::spawn(move || {
            let mut tasks = Vec::new();
            for status in [429, 200] {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(3)))
                    .unwrap();
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                let mut len = 0;
                reader.read_line(&mut line).unwrap();
                loop {
                    line.clear();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    } else if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                        len = n.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; len];
                reader.read_exact(&mut body).unwrap();
                tasks.push(serde_json::from_slice::<Value>(&body).unwrap()["task_id"].clone());
                let body = json!({"ticket_id":"retried","state":"ready"}).to_string();
                write!(
                    stream,
                    "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
            assert_eq!(tasks[0], tasks[1]);
            assert!(tasks[0].as_str().unwrap().starts_with("omo-offpeak-"));
        });
        let runtime = Arc::new(Mutex::new(Runtime::default()));
        for expected in [None, Some("retried")] {
            let result = acquire_ticket_from(
                runtime.clone(),
                crate::offpeak::TicketClient {
                    base: base.clone(),
                    ..crate::offpeak::TicketClient::new(BTreeMap::new())
                },
                "key".into(),
                "jwt".into(),
            )
            .await;
            assert_eq!(result.as_deref(), expected);
            assert!(runtime.lock().unwrap().pending.is_none());
        }
        peer.join().unwrap();
    }
    struct RefreshProvider {
        urls: (String, String),
        observed: Arc<Mutex<Vec<maho_ext_api::ProviderModelConfig>>>,
    }
    impl maho_ai::models::Provider for RefreshProvider {
        fn id(&self) -> &str {
            "glm-zcode"
        }
        fn name(&self) -> &str {
            "fixture"
        }
        fn get_models(&self) -> Vec<maho_ai::types::Model> {
            crate::models::persisted(&self.observed.lock().expect("observed models"))
        }
        fn supports_refresh(&self) -> bool {
            true
        }
        fn refresh_models<'a>(
            &'a self,
            context: RefreshModelsContext,
        ) -> maho_ai::types::BoxFuture<'a, Result<(), maho_ai::models::ModelsError>> {
            Box::pin(async move {
                let models = refresh_from(
                    context,
                    BTreeMap::new(),
                    Arc::new(Mutex::new(Runtime::default())),
                    &self.urls.0,
                    &self.urls.1,
                )
                .await
                .map_err(|error| {
                    maho_ai::models::ModelsError::new(
                        maho_ai::models::ModelsErrorCode::ModelSource,
                        error.to_string(),
                    )
                })?;
                *self.observed.lock().expect("capture models") = models;
                Ok(())
            })
        }
        fn stream(
            &self,
            _: &maho_ai::types::Model,
            _: &maho_ai::types::Context,
            _: Option<maho_ai::types::StreamOptions>,
        ) -> maho_ai::types::AssistantMessageEventStream {
            panic!("refresh fixture does not stream")
        }
        fn stream_simple(
            &self,
            _: &maho_ai::types::Model,
            _: &maho_ai::types::Context,
            _: Option<maho_ai::types::SimpleStreamOptions>,
        ) -> maho_ai::types::AssistantMessageEventStream {
            panic!("refresh fixture does not stream")
        }
    }
    struct KeyAuth;
    impl maho_ai::models::ModelsAuth for KeyAuth {
        fn resolve<'a>(
            &'a self,
            _: &'a dyn maho_ai::models::Provider,
            _: &'a maho_ai::models::AuthResolutionOverrides,
        ) -> maho_ai::types::BoxFuture<
            'a,
            Result<Option<maho_ai::models::AuthResolution>, maho_ai::models::ModelsError>,
        > {
            Box::pin(async { Ok(Some(Default::default())) })
        }
        fn refresh_credential<'a>(
            &'a self,
            _: &'a dyn maho_ai::models::Provider,
            _: Option<&'a Value>,
            _: &'a AbortSignal,
        ) -> maho_ai::types::BoxFuture<'a, Result<Option<Value>, maho_ai::models::ModelsError>>
        {
            Box::pin(async { Ok(Some(json!({"type":"api_key","key":"fixture-key"}))) })
        }
    }
    async fn refresh_fixture(
        live: Value,
        fallback: bool,
    ) -> (
        Vec<maho_ext_api::ProviderModelConfig>,
        Option<ModelsStoreEntry>,
    ) {
        refresh_fixture_with_snapshot(live, fallback, None, false).await
    }
    async fn refresh_fixture_with_snapshot(
        live: Value,
        fallback: bool,
        checked_at: Option<i64>,
        force: bool,
    ) -> (
        Vec<maho_ext_api::ProviderModelConfig>,
        Option<ModelsStoreEntry>,
    ) {
        use maho_ai::models_store::ModelsStore;
        use std::io::{BufRead, Write};
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let peer = std::thread::spawn(move || {
            let replies = if fallback {
                vec![
                    ("/live", live),
                    (
                        "/catalog",
                        json!({"zai-coding-plan":{"models":{"fallback":{"limit":{"context":123,"output":456}}}}}),
                    ),
                ]
            } else {
                vec![("/live", live)]
            };
            for (path, payload) in replies {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(3)))
                    .unwrap();
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert!(line.starts_with(&format!("GET {path} ")));
                let mut headers = String::new();
                loop {
                    line.clear();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    headers.push_str(&line.to_lowercase());
                }
                if path == "/live" {
                    assert!(headers.contains("authorization: bearer fixture-key"));
                }
                let body = payload.to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let observed = Arc::new(Mutex::new(Vec::new()));
        let store = Arc::new(maho_ai::models_store::InMemoryModelsStore::new());
        if let Some(checked_at) = checked_at {
            store
                .write(
                    "glm-zcode",
                    &ModelsStoreEntry {
                        models: crate::models::persisted(&[crate::models::model_config(
                            "old".into(),
                            "Old".into(),
                        )]),
                        checked_at: Some(checked_at),
                        ..Default::default()
                    },
                    None,
                )
                .await
                .unwrap();
        }
        let models = maho_ai::models::create_models(Some(maho_ai::models::CreateModelsOptions {
            models_store: Some(store.clone()),
            auth: Some(Arc::new(KeyAuth)),
        }));
        models.set_provider(Arc::new(RefreshProvider {
            urls: (format!("{base}/live"), format!("{base}/catalog")),
            observed: observed.clone(),
        }));
        let result = models
            .refresh(maho_ai::models::ModelsRefreshOptions {
                allow_network: Some(true),
                force: Some(force),
                ..Default::default()
            })
            .await;
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        peer.join().unwrap();
        let output = observed.lock().unwrap().clone();
        (output, store.read("glm-zcode", None).await.unwrap())
    }
    #[tokio::test]
    async fn hybrid_refresh_prefers_live_and_publishes_snapshot() {
        let (models, store) =
            refresh_fixture(json!({"data":[{"id":"live","display_name":"Live"}]}), false).await;
        assert_eq!(models[0].id, "live");
        assert_eq!(store.unwrap().models[0].id, "live");
    }
    #[tokio::test]
    async fn hybrid_refresh_empty_live_falls_back_to_models_dev() {
        let (models, store) = refresh_fixture(json!({"data":[]}), true).await;
        assert_eq!(models[0].id, "fallback");
        assert_eq!(models[0].context_window, 123);
        assert_eq!(store.unwrap().models[0].max_tokens, 456);
    }
    #[tokio::test]
    async fn expired_snapshot_is_replaced_by_live_models() {
        let (models, store) =
            refresh_fixture_with_snapshot(json!({"data":[{"id":"fresh"}]}), false, Some(0), false)
                .await;
        assert_eq!(models[0].id, "fresh");
        assert_eq!(store.unwrap().models[0].id, "fresh");
    }
    #[tokio::test]
    async fn force_bypasses_fresh_snapshot_ttl() {
        let (models, store) = refresh_fixture_with_snapshot(
            json!({"data":[{"id":"forced"}]}),
            false,
            Some(i64::MAX),
            true,
        )
        .await;
        assert_eq!(models[0].id, "forced");
        assert_eq!(store.unwrap().models[0].id, "forced");
    }
    #[test]
    fn request_metadata_preserves_existing_fields_and_uses_process_session() {
        let mut payload = json!({"metadata":{"custom":1}});
        add_device_metadata(&mut payload, "glm-zcode", Some("fixture-device"));
        let metadata: Value =
            serde_json::from_str(payload["metadata"]["user_id"].as_str().unwrap()).unwrap();
        assert_eq!(
            metadata,
            json!({"device_id":"fixture-device","account_uuid":"","session_id":crate::signing::session_id()})
        );
        assert_eq!(payload["metadata"]["custom"], 1);
    }
    #[test]
    fn request_metadata_leaves_foreign_and_existing_identity_untouched() {
        for (provider, payload) in [
            ("foreign", json!({})),
            ("glm-zcode", json!({"metadata":{"user_id":null}})),
            ("glm-zcode", json!({"metadata":{"user_id":"existing"}})),
        ] {
            let mut actual = payload.clone();
            add_device_metadata(&mut actual, provider, Some("fixture"));
            assert_eq!(actual, payload);
        }
    }
    #[test]
    fn source_header_names_match_wire_contract() {
        let headers = source_headers();
        let expected = [
            "HTTP-Referer",
            "User-Agent",
            "X-Client-Language",
            "X-Client-Timezone",
            "X-Os-Category",
            "X-Os-Version",
            "X-Platform",
            "X-Release-Channel",
            "X-Title",
            "X-ZCode-Agent",
            "X-ZCode-App-Version",
        ];
        for key in expected {
            assert!(headers.contains_key(key), "{key}");
        }
        assert_eq!(headers.len(), expected.len());
        assert!(!headers.contains_key("X-ZCode-Version"));
    }
    #[test]
    fn source_user_agent_matches_version_header() {
        let headers = source_headers();
        assert!(headers["User-Agent"].starts_with(&format!(
            "ZCode/{} ai-sdk/provider-utils/4.0.27 runtime/node.js/",
            headers["X-ZCode-App-Version"]
        )));
    }
    #[test]
    fn device_mid_is_created_once() {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("state.json");
        let first = device_mid(&path).unwrap();
        assert_eq!(device_mid(&path).unwrap(), first);
    }
    #[test]
    fn malformed_existing_device_state_is_not_overwritten() {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("state.json");
        std::fs::write(&path, "malformed").unwrap();
        assert!(device_mid(&path).is_none());
        assert_eq!(std::fs::read_to_string(path).unwrap(), "malformed");
    }
    #[test]
    fn source_headers_honor_the_version_override_and_omit_empty_values() {
        fn env(key: &str) -> Option<String> {
            match key {
                "ZCODE_APP_VERSION" => Some("9.9.9".to_string()),
                "ZCODE_RELEASE_CHANNEL" => Some("\u{1}".to_string()),
                _ => None,
            }
        }
        let headers = source_headers_from(env);
        assert_eq!(headers["X-ZCode-App-Version"], "9.9.9");
        assert!(headers["User-Agent"].starts_with("ZCode/9.9.9 ai-sdk/provider-utils/4.0.27"));
        assert!(!headers.contains_key("X-Release-Channel"));
        assert!(!headers.contains_key("X-ZCode-Version"));
        assert!(
            headers["User-Agent"]
                .starts_with(&format!("ZCode/{} ", headers["X-ZCode-App-Version"]))
        );
    }
    #[test]
    fn device_metadata_session_id_is_a_bare_stable_uuid() {
        let mut first = json!({});
        add_device_metadata(&mut first, "glm-zcode", Some("fixture-device"));
        let metadata: Value =
            serde_json::from_str(first["metadata"]["user_id"].as_str().unwrap()).unwrap();
        let session = metadata["session_id"].as_str().unwrap();
        assert_eq!(uuid::Uuid::parse_str(session).unwrap().get_version_num(), 4);
        assert!(!session.contains("omo-offpeak"));
        assert_eq!(metadata["device_id"], "fixture-device");
        assert_eq!(metadata["account_uuid"], "");
        let mut second = json!({});
        add_device_metadata(&mut second, "glm-zcode", Some("fixture-device"));
        let second: Value =
            serde_json::from_str(second["metadata"]["user_id"].as_str().unwrap()).unwrap();
        assert_eq!(second["session_id"], metadata["session_id"]);
    }
    #[test]
    fn index_route_helpers_keep_native_flash_endpoint_and_marker_free_fallback() {
        let mut model = crate::models::model_config("glm-5.3-flash".into(), "Flash".into());
        model.headers = Some(BTreeMap::from([
            ("X-ZCode-Route".into(), "off-peak".into()),
            ("X-Title".into(), "fixture".into()),
        ]));
        let routed =
            crate::offpeak::route_with(vec![model], true, None, "https://ultra.test".into());
        assert_eq!(
            routed[0].base_url.as_deref(),
            Some(crate::offpeak::OFFPEAK_BASE_URL)
        );
        assert_eq!(
            routed[0]
                .headers
                .as_ref()
                .and_then(|headers| headers.get("X-Title"))
                .map(String::as_str),
            Some("fixture")
        );
    }
    #[tokio::test]
    async fn live_publication_failure_falls_back_to_models_dev() {
        use maho_ai::models_store::ModelsStore;
        use std::io::{BufRead, Write};
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let peer = std::thread::spawn(move || {
            for (path, payload) in [
                ("/live", json!({"data":[{"id":"live"}]})),
                (
                    "/catalog",
                    json!({"zai-coding-plan":{"models":{"fallback":{"limit":{"context":123,"output":456}}}}}),
                ),
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(3)))
                    .unwrap();
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert!(line.starts_with(&format!("GET {path} ")));
                loop {
                    line.clear();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                }
                let body = payload.to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let inner = maho_ai::models_store::InMemoryModelsStore::new();
        let store = Arc::new(FailFirstWrite {
            inner,
            fail: std::sync::atomic::AtomicBool::new(true),
        });
        let observed = Arc::new(Mutex::new(Vec::new()));
        let models = maho_ai::models::create_models(Some(maho_ai::models::CreateModelsOptions {
            models_store: Some(store.clone()),
            auth: Some(Arc::new(KeyAuth)),
        }));
        models.set_provider(Arc::new(RefreshProvider {
            urls: (format!("{base}/live"), format!("{base}/catalog")),
            observed: observed.clone(),
        }));
        let result = models
            .refresh(maho_ai::models::ModelsRefreshOptions {
                allow_network: Some(true),
                force: Some(true),
                ..Default::default()
            })
            .await;
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        peer.join().unwrap();
        assert_eq!(observed.lock().unwrap()[0].id, "fallback");
        assert_eq!(
            store.read("glm-zcode", None).await.unwrap().unwrap().models[0].id,
            "fallback"
        );
    }
    struct FailFirstWrite {
        inner: maho_ai::models_store::InMemoryModelsStore,
        fail: std::sync::atomic::AtomicBool,
    }
    impl maho_ai::models_store::ModelsStore for FailFirstWrite {
        fn read<'a>(
            &'a self,
            id: &'a str,
            options: Option<&'a maho_ai::models_store::ModelsStoreOperationOptions>,
        ) -> maho_ai::types::BoxFuture<
            'a,
            Result<Option<ModelsStoreEntry>, maho_ai::utils::abort::AbortReason>,
        > {
            self.inner.read(id, options)
        }
        fn delete<'a>(
            &'a self,
            id: &'a str,
            options: Option<&'a maho_ai::models_store::ModelsStoreOperationOptions>,
        ) -> maho_ai::types::BoxFuture<'a, Result<(), maho_ai::utils::abort::AbortReason>> {
            self.inner.delete(id, options)
        }
        fn write<'a>(
            &'a self,
            id: &'a str,
            entry: &'a ModelsStoreEntry,
            options: Option<&'a maho_ai::models_store::ModelsStoreOperationOptions>,
        ) -> maho_ai::types::BoxFuture<'a, Result<(), maho_ai::utils::abort::AbortReason>> {
            Box::pin(async move {
                if self.fail.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    Err(maho_ai::utils::abort::AbortReason::new(
                        "Error",
                        "fixture publication failure",
                    ))
                } else {
                    self.inner.write(id, entry, options).await
                }
            })
        }
    }
    async fn captured_wire_body(
        model: maho_ai::types::Model,
        reasoning: Option<maho_ai::types::ThinkingLevel>,
    ) -> Value {
        maho_ai::api_registry::register_builtin_api_provider(
            "anthropic-messages",
            maho_ai::api::anthropic_messages_lazy::anthropic_messages_api(),
        );
        let unused = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let base = format!("http://{}", unused.local_addr().unwrap());
        drop(unused);
        let captured = Arc::new(Mutex::new(None::<Value>));
        let sink = Arc::clone(&captured);
        let mut model = model;
        model.base_url = base;
        let mut options = maho_ai::types::SimpleStreamOptions {
            reasoning,
            ..Default::default()
        };
        options.stream.request.api_key = Some("key".into());
        options.stream.request.max_retries = Some(0);
        options.stream.request.on_payload = Some(Arc::new(move |payload, _, _| {
            *sink.lock().unwrap() = Some(payload.clone());
            None
        }));
        let stream = maho_ai::providers::anthropic::stream_simple_anthropic(
            &model,
            &maho_ai::types::Context::default(),
            Some(options),
        );
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), stream.result())
            .await
            .unwrap();
        captured.lock().unwrap().take().expect("payload captured")
    }
    fn registered_wire_model(toggle: bool) -> maho_ai::types::Model {
        let mut config = crate::models::model_config("glm-5.3".into(), "GLM".into());
        let (map, compat) = crate::models::thinking_config(toggle);
        config.thinking_level_map = Some(map);
        config.compat = compat;
        crate::models::persisted(&[config]).remove(0)
    }
    #[tokio::test]
    async fn medium_wire_body_uses_adaptive_thinking_with_low_effort() {
        let body = captured_wire_body(
            registered_wire_model(false),
            Some(maho_ai::types::ThinkingLevel::Medium),
        )
        .await;
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["output_config"], json!({"effort":"low"}));
    }
    #[tokio::test]
    async fn off_wire_body_omits_thinking_and_keeps_low_adaptive_effort() {
        let body = captured_wire_body(registered_wire_model(false), None).await;
        assert!(body.get("thinking").is_none(), "{body}");
        assert_eq!(body["output_config"], json!({"effort":"low"}));
    }
    #[tokio::test]
    async fn toggle_model_off_disables_thinking_without_adaptive_effort() {
        let body = captured_wire_body(registered_wire_model(true), None).await;
        assert!(body.get("output_config").is_none(), "{body}");
        assert_eq!(body["thinking"], json!({"type":"disabled"}));
    }
}
