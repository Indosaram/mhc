#[cfg(not(target_arch = "wasm32"))]
mod inner {
    //! Pooled `reqwest::Client` for provider HTTP send paths, one per tokio runtime.
    //!
    //! PERF-DIVERGENCE(senpi packages/ai/src/api/anthropic.ts): upstream builds a new SDK client per request but Bun fetch shares a keep-alive agent; this port reuses one pooled reqwest client. Requests are identical.
    //!
    //! The pool is per runtime because a pooled connection's I/O is driven by the runtime that
    //! opened it: mhc runs several runtimes in one process (in-process child agents, memory and
    //! task hosts), and a connection checked out after its runtime shut down fails the request.

    use std::collections::HashMap;
    use std::sync::{LazyLock, Mutex};
    use std::time::Duration;

    use tokio::runtime::{Handle, Id};

    /// Bound on remembered runtimes; past it the map is cleared (clients of dropped runtimes are
    /// only reclaimed then, and live ones are rebuilt on their next request).
    const MAX_RUNTIMES: usize = 64;

    fn build() -> reqwest::Client {
        super::client_builder()
            .tcp_nodelay(true)
            .pool_idle_timeout(Duration::from_secs(90))
            .http2_keep_alive_interval(Duration::from_secs(30))
            .http2_keep_alive_timeout(Duration::from_secs(10))
            .http2_keep_alive_while_idle(true)
            .build()
            .expect("the pool settings are valid")
    }

    static CLIENTS: LazyLock<Mutex<HashMap<Id, reqwest::Client>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    /// The keep-alive connection pool of the current tokio runtime (clones share the pool).
    /// Outside a runtime it returns a fresh client.
    pub fn shared_http_client() -> reqwest::Client {
        let Ok(handle) = Handle::try_current() else {
            return build();
        };
        let mut clients = CLIENTS.lock().unwrap_or_else(|error| error.into_inner());
        if clients.len() >= MAX_RUNTIMES && !clients.contains_key(&handle.id()) {
            clients.clear();
        }
        clients.entry(handle.id()).or_insert_with(build).clone()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn one_client_per_runtime() {
            let runtime = || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("runtime")
            };
            let (first, second) = (runtime(), runtime());
            let first_id = first.handle().id();
            let second_id = second.handle().id();
            first.block_on(async { shared_http_client() });
            second.block_on(async { shared_http_client() });
            let clients = CLIENTS.lock().expect("clients");
            assert!(clients.contains_key(&first_id));
            assert!(clients.contains_key(&second_id));
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use inner::shared_http_client;
#[cfg(not(target_arch = "wasm32"))]
pub use maho_support::http::{client, client_builder, tls_config};

/// The browser owns TLS on wasm.
#[cfg(target_arch = "wasm32")]
pub fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
}

#[cfg(target_arch = "wasm32")]
pub fn client() -> reqwest::Client {
    reqwest::Client::new()
}

#[cfg(target_arch = "wasm32")]
pub fn shared_http_client() -> reqwest::Client {
    reqwest::Client::new()
}

// ---------------------------------------------------------------------------
// Cross-target `Send`-safe HTTP response wrapper (`reqwest::Response` on native,
// channel-bridged `spawn_local` fetch stream on `wasm32-unknown-unknown`).
// ---------------------------------------------------------------------------

#[cfg(not(target_arch = "wasm32"))]
pub struct HttpResponse(reqwest::Response);

#[cfg(not(target_arch = "wasm32"))]
impl HttpResponse {
    pub fn from_reqwest(response: reqwest::Response) -> Self {
        Self(response)
    }

    pub fn status(&self) -> reqwest::StatusCode {
        self.0.status()
    }

    pub fn headers(&self) -> &reqwest::header::HeaderMap {
        self.0.headers()
    }

    pub async fn chunk(&mut self) -> Result<Option<bytes::Bytes>, reqwest::Error> {
        self.0.chunk().await
    }

    pub async fn text(self) -> Result<String, reqwest::Error> {
        self.0.text().await
    }

    pub async fn bytes(self) -> Result<bytes::Bytes, reqwest::Error> {
        self.0.bytes().await
    }

    pub async fn json<T: serde::de::DeserializeOwned>(self) -> Result<T, String> {
        self.0.json::<T>().await.map_err(|err| err.to_string())
    }

    pub fn bytes_stream(
        self,
    ) -> futures::stream::BoxStream<'static, Result<bytes::Bytes, reqwest::Error>> {
        futures::StreamExt::boxed(self.0.bytes_stream())
    }
}

/// The message of a request that got no response. reqwest names only the URL of the request; when the
/// connection failed and a proxy was to open it, the user has to look at the proxy.
#[cfg(not(target_arch = "wasm32"))]
pub fn describe_request_error(error: &reqwest::Error) -> String {
    describe_request_error_with(error, None)
}

/// [`describe_request_error`] for a client whose proxy comes from the environment of the request.
#[cfg(not(target_arch = "wasm32"))]
pub fn describe_request_error_with(
    error: &reqwest::Error,
    env: Option<&crate::types::ProviderEnv>,
) -> String {
    match failed_proxy(error, env) {
        Some(proxy) => format!("{error} through the proxy {proxy}"),
        None => error.to_string(),
    }
}

#[cfg(target_arch = "wasm32")]
pub fn describe_request_error(error: &reqwest::Error) -> String {
    error.to_string()
}

/// The proxy a failed connection was to go through, without its credentials, and the reason.
#[cfg(not(target_arch = "wasm32"))]
fn failed_proxy(error: &reqwest::Error, env: Option<&crate::types::ProviderEnv>) -> Option<String> {
    use super::node_http_proxy::{
        PROXY_NOT_LISTENING, proxy_name, resolve_http_proxy_url_for_target,
    };
    let url = error.url().filter(|_| error.is_connect())?;
    let proxy = resolve_http_proxy_url_for_target(url.as_str(), env).ok()??;
    let mut cause: &(dyn std::error::Error + 'static) = error;
    while let Some(source) = cause.source() {
        cause = source;
    }
    let refused = cause
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::ConnectionRefused);
    let reason = match cause.to_string() {
        _ if refused => PROXY_NOT_LISTENING.to_owned(),
        // All hyper-util says for any answer other than 200 and 407.
        reason if reason == "tunnel error: unsuccessful" => {
            "the proxy did not open the connection to the server".to_owned()
        }
        reason => reason,
    };
    Some(format!("{}: {reason}", proxy_name(&proxy)))
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod request_error_tests {
    #[tokio::test]
    async fn the_proxy_of_the_request_environment_is_named() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let proxy = listener.local_addr().expect("address");
        drop(listener);
        let env = crate::types::ProviderEnv::from([(
            "HTTPS_PROXY".to_owned(),
            format!("http://user:secret@{proxy}"),
        )]);
        let error = super::client_builder()
            .proxy(reqwest::Proxy::all(format!("http://{proxy}")).expect("proxy URL"))
            .build()
            .expect("client")
            .get("https://model.invalid/")
            .send()
            .await
            .expect_err("nothing listens");
        assert!(
            super::describe_request_error_with(&error, Some(&env)).ends_with(&format!(
                "through the proxy http://{proxy}: {}",
                super::super::node_http_proxy::PROXY_NOT_LISTENING
            ))
        );
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub async fn send_http_request(
    builder: reqwest::RequestBuilder,
) -> Result<HttpResponse, reqwest::Error> {
    builder.send().await.map(HttpResponse)
}

#[cfg(target_arch = "wasm32")]
pub struct HttpResponse {
    status: reqwest::StatusCode,
    headers: reqwest::header::HeaderMap,
    chunks: tokio::sync::mpsc::Receiver<Result<bytes::Bytes, reqwest::Error>>,
    abort: crate::wasm_rt::TaskAbortHandle,
}

#[cfg(target_arch = "wasm32")]
impl Drop for HttpResponse {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

#[cfg(target_arch = "wasm32")]
impl HttpResponse {
    pub fn status(&self) -> reqwest::StatusCode {
        self.status
    }

    pub fn headers(&self) -> &reqwest::header::HeaderMap {
        &self.headers
    }

    pub async fn chunk(&mut self) -> Result<Option<bytes::Bytes>, reqwest::Error> {
        match self.chunks.recv().await {
            Some(Ok(bytes)) => Ok(Some(bytes)),
            Some(Err(err)) => Err(err),
            None => Ok(None),
        }
    }

    pub async fn bytes(mut self) -> Result<bytes::Bytes, reqwest::Error> {
        let mut out = Vec::new();
        while let Some(chunk) = self.chunk().await? {
            out.extend_from_slice(&chunk);
        }
        Ok(bytes::Bytes::from(out))
    }

    pub async fn text(self) -> Result<String, reqwest::Error> {
        let bytes = self.bytes().await?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    pub async fn json<T: serde::de::DeserializeOwned>(self) -> Result<T, String> {
        let bytes = self.bytes().await.map_err(|err| err.to_string())?;
        serde_json::from_slice(&bytes).map_err(|err| err.to_string())
    }

    pub fn bytes_stream(
        self,
    ) -> futures::stream::BoxStream<'static, Result<bytes::Bytes, reqwest::Error>> {
        futures::StreamExt::boxed(futures::stream::unfold(self, |mut resp| async move {
            match resp.chunk().await {
                Ok(Some(chunk)) => Some((Ok(chunk), resp)),
                Ok(None) => None,
                Err(err) => Some((Err(err), resp)),
            }
        }))
    }
}

#[cfg(target_arch = "wasm32")]
pub async fn send_http_request(
    builder: reqwest::RequestBuilder,
) -> Result<HttpResponse, reqwest::Error> {
    use futures::StreamExt;

    let (meta_tx, meta_rx) = tokio::sync::oneshot::channel();
    let (chunk_tx, chunk_rx) = tokio::sync::mpsc::channel(32);

    let handle = crate::wasm_rt::spawn(async move {
        match builder.send().await {
            Ok(response) => {
                let status = response.status();
                let headers = response.headers().clone();
                if meta_tx.send(Ok((status, headers))).is_err() {
                    return;
                }
                let mut stream = response.bytes_stream();
                while let Some(item) = stream.next().await {
                    if chunk_tx.send(item).await.is_err() {
                        break;
                    }
                }
            }
            Err(err) => {
                let _ = meta_tx.send(Err(err));
            }
        }
    });
    let abort = handle.abort_handle();
    let (status, headers) = match meta_rx.await {
        Ok(Ok(meta)) => meta,
        Ok(Err(err)) => return Err(err),
        Err(_) => {
            reqwest::Client::new().get("://cancelled").build()?;
            return Ok(HttpResponse {
                status: reqwest::StatusCode::INTERNAL_SERVER_ERROR,
                headers: reqwest::header::HeaderMap::new(),
                chunks: chunk_rx,
                abort,
            });
        }
    };
    Ok(HttpResponse {
        status,
        headers,
        chunks: chunk_rx,
        abort,
    })
}
