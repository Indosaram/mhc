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
    use std::sync::{Arc, LazyLock, Mutex};
    use std::time::Duration;

    use rustls::crypto::{CryptoProvider, aws_lc_rs};
    use rustls::{ClientConfig, RootCertStore};
    use rustls_native_certs::CertificateResult;
    use rustls_pki_types::CertificateDer;
    use tokio::runtime::{Handle, Id};

    /// Bound on remembered runtimes; past it the map is cleared (clients of dropped runtimes are
    /// only reclaimed then, and live ones are rebuilt on their next request).
    const MAX_RUNTIMES: usize = 64;

    /// The bundled roots plus every certificate in `certs` that parses: system stores often hold
    /// ancient entries rustls rejects.
    fn root_store(certs: Vec<CertificateDer<'static>>) -> RootCertStore {
        let mut roots = RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        roots.add_parsable_certificates(certs);
        roots
    }

    fn client_config(roots: RootCertStore) -> ClientConfig {
        // Release builds link two providers, so rustls cannot pick one unless the process installed it.
        let provider = CryptoProvider::get_default()
            .cloned()
            .unwrap_or_else(|| Arc::new(aws_lc_rs::default_provider()));
        let mut config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("the crypto provider supports the default TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        // reqwest sets no ALPN on a preconfigured config; without it every connection is HTTP/1.1.
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        config
    }

    /// Set when no system certificate could be read at all. A store with a few unreadable entries
    /// still works, so those are not worth a line on every start.
    fn system_store_warning(loaded: &CertificateResult) -> Option<String> {
        let error = loaded.errors.first()?;
        loaded.certs.is_empty().then(|| {
            format!("[tls] no system certificates loaded, using the bundled ones only: {error}")
        })
    }

    /// Trust for provider connections: the bundled roots and the operating system's store (or
    /// `SSL_CERT_FILE` / `SSL_CERT_DIR` in its place), read once per process.
    fn tls_config() -> ClientConfig {
        static CONFIG: LazyLock<ClientConfig> = LazyLock::new(|| {
            let loaded = rustls_native_certs::load_native_certs();
            if let Some(warning) = system_store_warning(&loaded) {
                eprintln!("{warning}");
            }
            client_config(root_store(loaded.certs))
        });
        CONFIG.clone()
    }

    fn builder(tls: ClientConfig) -> reqwest::ClientBuilder {
        reqwest::Client::builder()
            .use_preconfigured_tls(tls)
            .tcp_nodelay(true)
            .pool_idle_timeout(Duration::from_secs(90))
            .http2_keep_alive_interval(Duration::from_secs(30))
            .http2_keep_alive_timeout(Duration::from_secs(10))
            .http2_keep_alive_while_idle(true)
    }

    fn build() -> reqwest::Client {
        builder(tls_config())
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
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

        const SAFETY_BOUND: Duration = Duration::from_secs(30);

        /// The name must differ between CAs of one test: a client that trusts another CA of the same name
        /// reports a bad signature instead of an unknown issuer.
        fn private_ca(name: &str) -> rcgen::CertifiedIssuer<'static, rcgen::KeyPair> {
            let mut params =
                rcgen::CertificateParams::new(Vec::<String>::new()).expect("CA parameters");
            params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
            params
                .distinguished_name
                .push(rcgen::DnType::CommonName, name);
            let key = rcgen::KeyPair::generate().expect("CA key");
            rcgen::CertifiedIssuer::self_signed(params, key).expect("CA certificate")
        }

        /// Answers one HTTP/2 request on a connection whose certificate `ca` signed.
        async fn serve_one(
            listener: tokio::net::TcpListener,
            ca: rcgen::CertifiedIssuer<'static, rcgen::KeyPair>,
        ) -> std::io::Result<()> {
            let key = rcgen::KeyPair::generate().expect("server key");
            let cert = rcgen::CertificateParams::new(vec!["127.0.0.1".to_owned()])
                .expect("server parameters")
                .signed_by(&key, &ca)
                .expect("server certificate");
            let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .expect("TLS versions")
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                rustls_pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into()),
            )
            .expect("server TLS");
            config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
            let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));

            let (socket, _) = listener.accept().await?;
            let stream = acceptor.accept(socket).await?;
            let mut connection = h2::server::handshake(stream)
                .await
                .map_err(std::io::Error::other)?;
            while let Some(request) = connection.accept().await {
                let (_, mut respond) = request.map_err(std::io::Error::other)?;
                respond
                    .send_response(http::Response::new(()), true)
                    .map_err(std::io::Error::other)?;
            }
            Ok(())
        }

        /// One GET through the shared client's builder, trusting `trusted` besides the bundled roots.
        async fn get(
            address: std::net::SocketAddr,
            trusted: Vec<CertificateDer<'static>>,
        ) -> Result<reqwest::Response, reqwest::Error> {
            builder(client_config(root_store(trusted)))
                .no_proxy()
                .timeout(SAFETY_BOUND)
                .build()?
                .get(format!("https://{address}/"))
                .send()
                .await
        }

        #[test]
        fn system_certificates_are_added_to_the_bundled_roots() {
            let bundled = webpki_roots::TLS_SERVER_ROOTS.len();
            assert_eq!(root_store(Vec::new()).len(), bundled);
            let certs = vec![
                CertificateDer::from(b"not a certificate".to_vec()),
                private_ca("mhc server CA").der().clone(),
            ];
            assert_eq!(root_store(certs).len(), bundled + 1);
        }

        #[test]
        fn an_unreadable_system_store_is_reported() {
            let dir = tempfile::tempdir().expect("scratch directory");
            let missing = dir.path().join("missing.pem");
            let loaded = rustls_native_certs::load_certs_from_paths(Some(&missing), None);
            let warning = system_store_warning(&loaded).expect("a warning");
            assert!(warning.contains("missing.pem"), "{warning}");
            assert_eq!(system_store_warning(&CertificateResult::default()), None);
        }

        #[tokio::test]
        async fn a_private_ca_in_the_store_is_trusted_over_http2() {
            let ca = private_ca("mhc server CA");
            let trusted = vec![ca.der().clone()];
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("loopback listener");
            let address = listener.local_addr().expect("loopback address");
            let server = tokio::spawn(serve_one(listener, ca));
            let response = get(address, trusted).await.expect("trusted request");
            assert_eq!(response.status(), reqwest::StatusCode::OK);
            assert_eq!(response.version(), reqwest::Version::HTTP_2);
            server.abort();
        }

        #[tokio::test]
        async fn a_ca_outside_the_store_is_rejected() {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("loopback listener");
            let address = listener.local_addr().expect("loopback address");
            let server = tokio::spawn(serve_one(listener, private_ca("mhc server CA")));
            let error = get(address, vec![private_ca("mhc other CA").der().clone()])
                .await
                .expect_err("untrusted request");
            assert!(error.is_connect(), "{error:?}");
            let refused = tokio::time::timeout(SAFETY_BOUND, server)
                .await
                .expect("the server saw the refusal within the safety bound")
                .expect("server task")
                .expect_err("the client refused the certificate");
            assert!(
                matches!(
                    refused
                        .get_ref()
                        .and_then(|source| source.downcast_ref::<rustls::Error>()),
                    Some(rustls::Error::AlertReceived(
                        rustls::AlertDescription::UnknownCA
                    ))
                ),
                "{refused:?}"
            );
        }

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
