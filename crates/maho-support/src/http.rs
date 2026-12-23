//! The one place that builds HTTPS clients for the reqwest 0.12 crates: every client trusts the bundled
//! roots and the operating system's certificates. The system store is slow to read (about 90 ms on
//! macOS), so it is read once per process, by the first TLS handshake; building a client reads nothing.

use std::sync::{Arc, LazyLock};

use reqwest::{Client, ClientBuilder};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, ring};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use rustls_native_certs::CertificateResult;

/// The bundled roots plus every certificate in `certs` that parses: system stores often hold
/// ancient entries rustls rejects.
fn root_store(certs: Vec<CertificateDer<'static>>) -> RootCertStore {
    let mut roots = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    roots.add_parsable_certificates(certs);
    roots
}

/// Set when no system certificate could be read at all. A store with a few unreadable entries
/// still works, so those are not worth a line on every start.
fn system_store_warning(loaded: &CertificateResult) -> Option<String> {
    let error = loaded.errors.first()?;
    loaded.certs.is_empty().then(|| {
        format!("[tls] no system certificates loaded, using the bundled ones only: {error}")
    })
}

/// The operating system's store, or `SSL_CERT_FILE` / `SSL_CERT_DIR` in its place.
fn system_certificates() -> Vec<CertificateDer<'static>> {
    let loaded = rustls_native_certs::load_native_certs();
    if let Some(warning) = system_store_warning(&loaded) {
        eprintln!("{warning}");
    }
    loaded.certs
}

type BuildVerifier = Box<dyn FnOnce() -> Arc<WebPkiServerVerifier> + Send>;

/// rustls' own server verification, with the roots read when the first server certificate arrives.
#[derive(Debug)]
struct LazyRootsVerifier {
    schemes: Vec<SignatureScheme>,
    webpki: LazyLock<Arc<WebPkiServerVerifier>, BuildVerifier>,
}

impl LazyRootsVerifier {
    fn new(
        provider: Arc<CryptoProvider>,
        read: impl FnOnce() -> Vec<CertificateDer<'static>> + Send + 'static,
    ) -> Self {
        Self {
            schemes: provider
                .signature_verification_algorithms
                .supported_schemes(),
            webpki: LazyLock::new(Box::new(move || {
                WebPkiServerVerifier::builder_with_provider(Arc::new(root_store(read())), provider)
                    .build()
                    .expect("the bundled roots are never empty")
            })),
        }
    }
}

impl ServerCertVerifier for LazyRootsVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        self.webpki
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.webpki.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.webpki.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.schemes.clone()
    }
}

fn config_reading(
    read: impl FnOnce() -> Vec<CertificateDer<'static>> + Send + 'static,
) -> ClientConfig {
    // Release builds link two providers, so rustls cannot pick one unless the process installed it.
    let provider = CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(ring::default_provider()));
    ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .expect("the crypto provider supports the default TLS versions")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(LazyRootsVerifier::new(provider, read)))
        .with_no_client_auth()
}

/// The process-wide TLS configuration, offering the protocols in `alpn`. For connections that
/// reqwest does not open, and for clients that must not offer HTTP/2.
pub fn tls_config(alpn: &[&[u8]]) -> ClientConfig {
    static CONFIG: LazyLock<ClientConfig> = LazyLock::new(|| config_reading(system_certificates));
    with_alpn(CONFIG.clone(), alpn)
}

fn with_alpn(mut config: ClientConfig, alpn: &[&[u8]]) -> ClientConfig {
    config.alpn_protocols = alpn.iter().map(|protocol| protocol.to_vec()).collect();
    config
}

/// `reqwest::Client::builder()` with [`tls_config`]. reqwest sets no ALPN on a configuration it is
/// given, so `http1_only()` also needs `use_preconfigured_tls(tls_config(&[b"http/1.1"]))`.
pub fn client_builder() -> ClientBuilder {
    Client::builder().use_preconfigured_tls(tls_config(&[b"h2", b"http/1.1"]))
}

/// `reqwest::Client::new()` with [`tls_config`].
pub fn client() -> Client {
    client_builder()
        .build()
        .expect("the default client settings are valid")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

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
            rustls::pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into()),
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

    /// A client whose system store holds `trusted`, and the number of times it read that store.
    fn client_trusting(trusted: Vec<CertificateDer<'static>>) -> (Client, Arc<AtomicUsize>) {
        let reads = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&reads);
        let config = config_reading(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            trusted
        });
        let client = Client::builder()
            .use_preconfigured_tls(with_alpn(config, &[b"h2", b"http/1.1"]))
            .no_proxy()
            .timeout(SAFETY_BOUND)
            .build()
            .expect("client");
        (client, reads)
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
        let (client, reads) = client_trusting(trusted);
        assert_eq!(reads.load(Ordering::SeqCst), 0, "building reads nothing");
        let response = client
            .get(format!("https://{address}/"))
            .send()
            .await
            .expect("trusted request");
        assert_eq!(reads.load(Ordering::SeqCst), 1);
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
        let (client, _) = client_trusting(vec![private_ca("mhc other CA").der().clone()]);
        let error = client
            .get(format!("https://{address}/"))
            .send()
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
}
