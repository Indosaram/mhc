//! The real `mhc` against a loopback TLS server whose certificate a private CA signed. The CA reaches
//! the child process only through `SSL_CERT_FILE`, which stands in for the operating system's store.

use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use rustls::pki_types::PrivateKeyDer;
use serde_json::json;
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;

use crate::native_update_support::{
    Fixture, fixture, mhc, read_request_path, real_version, run, write_http,
};
use crate::print_entry::answer_completion;

const SAFETY_BOUND: Duration = Duration::from_secs(60);

type Ca = rcgen::CertifiedIssuer<'static, rcgen::KeyPair>;

/// The name must differ between CAs of one test: a client that trusts another CA of the same name
/// reports a bad signature instead of an unknown issuer.
fn private_ca(name: &str) -> Ca {
    let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).expect("CA parameters");
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, name);
    let key = rcgen::KeyPair::generate().expect("CA key");
    rcgen::CertifiedIssuer::self_signed(params, key).expect("CA certificate")
}

fn write_pem(fx: &Fixture, ca: &Ca) -> PathBuf {
    let path = fx.dir.path().join("ca.pem");
    let body = base64::engine::general_purpose::STANDARD.encode(ca.der());
    let mut pem = String::from("-----BEGIN CERTIFICATE-----\n");
    for line in body.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(line).expect("base64 is ASCII"));
        pem.push('\n');
    }
    pem.push_str("-----END CERTIFICATE-----\n");
    std::fs::write(&path, pem).expect("write CA file");
    path
}

struct TlsServer {
    listener: TcpListener,
    acceptor: TlsAcceptor,
    origin: String,
}

impl TlsServer {
    async fn bind(ca: &Ca) -> Self {
        let key = rcgen::KeyPair::generate().expect("server key");
        let cert = rcgen::CertificateParams::new(vec!["127.0.0.1".to_owned()])
            .expect("server parameters")
            .signed_by(&key, ca)
            .expect("server certificate");
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .expect("TLS versions")
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            PrivateKeyDer::Pkcs8(key.serialize_der().into()),
        )
        .expect("server TLS");
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind TLS server");
        let address = listener.local_addr().expect("TLS server address");
        Self {
            listener,
            acceptor: TlsAcceptor::from(Arc::new(config)),
            origin: format!("https://{address}"),
        }
    }

    async fn accept(&self) -> std::io::Result<TlsStream<TcpStream>> {
        let (socket, _) = self.listener.accept().await?;
        self.acceptor.accept(socket).await
    }
}

fn mhc_trusting(fx: &Fixture, ca_file: &Path) -> tokio::process::Command {
    let mut command = mhc(fx, Path::new(env!("CARGO_BIN_EXE_mhc")));
    command
        .env("SSL_CERT_FILE", ca_file)
        .env_remove("SSL_CERT_DIR");
    command
}

fn update_from(fx: &Fixture, ca_file: &Path, origin: &str) -> tokio::process::Command {
    let mut command = mhc_trusting(fx, ca_file);
    command
        .arg("update")
        .env("MHC_UPDATE_RELEASE_URL", format!("{origin}/latest"));
    command
}

/// Drives the child and the server side together, so neither can wait for the other unbounded.
async fn run_against<T>(
    command: tokio::process::Command,
    server: impl Future<Output = std::io::Result<T>>,
) -> (Output, std::io::Result<T>) {
    tokio::join!(run(command), async {
        tokio::time::timeout(SAFETY_BOUND, server)
            .await
            .unwrap_or_else(|elapsed| Err(elapsed.into()))
    })
}

#[tokio::test]
async fn update_lookup_accepts_a_ca_from_ssl_cert_file() {
    let fx = fixture();
    let ca = private_ca("mhc server CA");
    let server = TlsServer::bind(&ca).await;
    let target = maho_cli::native_update::release::target().expect("native update target");
    let asset = maho_cli::native_update::release::asset_name_for_target(target)
        .expect("release asset name");
    let origin = &server.origin;
    let release = json!({
        "tag_name": format!("v{}", real_version()),
        "draft": false,
        "prerelease": false,
        "assets": [
            {"name": asset, "browser_download_url": format!("{origin}/{asset}")},
            {"name": format!("{asset}.sha256"), "browser_download_url": format!("{origin}/{asset}.sha256")},
        ],
    })
    .to_string();
    let command = update_from(&fx, &write_pem(&fx, &ca), origin);
    let (output, served) = run_against(command, async {
        let mut stream = server.accept().await?;
        let path = read_request_path(&mut stream).await?;
        write_http(&mut stream, "200 OK", release.as_bytes()).await?;
        Ok::<_, std::io::Error>(path)
    })
    .await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        served.expect("the lookup was served"),
        "/latest",
        "{stderr}"
    );
    assert!(output.status.success(), "{stderr}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("is up to date"), "{stdout}{stderr}");
}

#[tokio::test]
async fn update_lookup_rejects_a_ca_that_is_not_trusted() {
    let fx = fixture();
    let server = TlsServer::bind(&private_ca("mhc server CA")).await;
    let command = update_from(
        &fx,
        &write_pem(&fx, &private_ca("mhc other CA")),
        &server.origin,
    );
    let (output, served) = run_against(command, server.accept()).await;
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("release lookup request failed"), "{stderr}");
    let refused = served.expect_err("the client refused the certificate");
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

#[tokio::test]
async fn model_call_accepts_a_ca_from_ssl_cert_file() {
    let fx = fixture();
    let ca = private_ca("mhc server CA");
    let server = TlsServer::bind(&ca).await;
    let mut command = print_with(&fx, &write_pem(&fx, &ca), &server.origin);
    command.args(["--no-tools", "--no-extensions"]);
    // The server goes away after one connection: a later one is refused instead of waiting for an answer.
    let (output, served) = run_against(command, async move {
        answer_completion(&mut server.accept().await?).await
    })
    .await;
    assert_answered(&output, served);
}

#[tokio::test]
async fn model_web_socket_accepts_a_ca_from_ssl_cert_file() {
    let fx = fixture();
    let ca = private_ca("mhc server CA");
    let server = TlsServer::bind(&ca).await;
    let mut command = print_model(
        &fx,
        &write_pem(&fx, &ca),
        &server.origin,
        &json!({"api": "openai-responses", "compat": {"supportsWebSocket": true}}),
        &json!({"retry": {"enabled": false}, "transport": "websocket"}),
    );
    command.args(["--no-tools", "--no-extensions"]);
    // Only the upgrade is a GET: a model call over HTTP is a POST, which the reader refuses.
    let (output, served) = run_against(command, async move {
        read_request_path(&mut server.accept().await?).await
    })
    .await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        served.expect("the upgrade was requested"),
        "/v1/responses",
        "{stderr}"
    );
    assert!(!output.status.success(), "the server hung up: {stderr}");
}

/// `mhc -p` with the only model at `origin`.
fn print_with(fx: &Fixture, ca_file: &Path, origin: &str) -> tokio::process::Command {
    // mhc retries a refused certificate for about 35 s.
    let settings = json!({"retry": {"enabled": false}});
    let transport = json!({"api": "openai-completions"});
    print_model(fx, ca_file, origin, &transport, &settings)
}

/// `mhc -p` with `settings` and the only model at `origin`, reached as `transport` says.
fn print_model(
    fx: &Fixture,
    ca_file: &Path,
    origin: &str,
    transport: &serde_json::Value,
    settings: &serde_json::Value,
) -> tokio::process::Command {
    let mut provider = json!({
        "baseUrl": format!("{origin}/v1"),
        "apiKey": "offline-fixture",
        "models": [{"id": "offline", "reasoning": false, "input": ["text"], "contextWindow": 128000, "maxTokens": 4096}],
    });
    for (key, value) in transport.as_object().expect("provider settings") {
        provider[key] = value.clone();
    }
    let models = json!({"providers": {"offline": provider}});
    std::fs::write(fx.agent.join("models.json"), models.to_string()).expect("models.json");
    std::fs::write(fx.agent.join("settings.json"), settings.to_string()).expect("settings.json");
    let mut command = mhc_trusting(fx, ca_file);
    command.args([
        "-p",
        "--offline",
        "--no-session",
        "--model",
        "offline/offline",
        "hello",
    ]);
    command
}

fn assert_answered(output: &Output, served: std::io::Result<()>) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    served.unwrap_or_else(|error| panic!("the model call was not served: {error}\n{stderr}"));
    assert!(output.status.success(), "{stderr}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "offline acceptance\n",
        "{stderr}"
    );
}

/// Counts how often a file is opened, which is once per read of the certificate store.
#[cfg(target_os = "linux")]
struct OpenCounter(nix::sys::inotify::Inotify);

#[cfg(target_os = "linux")]
impl OpenCounter {
    fn watch(file: &Path) -> Self {
        use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify};
        let inotify = Inotify::init(InitFlags::IN_NONBLOCK).expect("inotify");
        // The kernel merges equal events in a row; a close between two opens keeps them apart.
        let events = AddWatchFlags::IN_OPEN | AddWatchFlags::IN_CLOSE_NOWRITE;
        inotify.add_watch(file, events).expect("watch the CA file");
        Self(inotify)
    }

    /// Call it after the child exited: every event is queued by then.
    fn opens(&self) -> usize {
        use nix::sys::inotify::AddWatchFlags;
        let mut opens = 0;
        loop {
            match self.0.read_events() {
                Ok(events) => {
                    opens += events
                        .iter()
                        .filter(|event| event.mask.contains(AddWatchFlags::IN_OPEN))
                        .count();
                }
                Err(nix::errno::Errno::EAGAIN) => return opens,
                Err(error) => panic!("inotify: {error}"),
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_start_without_https_never_reads_the_certificate_store() {
    let fx = fixture();
    let ca_file = write_pem(&fx, &private_ca("mhc server CA"));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind server");
    let origin = format!("http://{}", listener.local_addr().expect("server address"));
    let command = print_with(&fx, &ca_file, &origin);
    let counter = OpenCounter::watch(&ca_file);
    let (output, served) = run_against(command, async move {
        answer_completion(&mut listener.accept().await?.0).await
    })
    .await;
    assert_answered(&output, served);
    assert_eq!(counter.opens(), 0);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_start_with_https_reads_the_certificate_store_once() {
    let fx = fixture();
    let ca = private_ca("mhc server CA");
    let server = TlsServer::bind(&ca).await;
    let ca_file = write_pem(&fx, &ca);
    let command = print_with(&fx, &ca_file, &server.origin);
    let counter = OpenCounter::watch(&ca_file);
    let (output, served) = run_against(command, async move {
        answer_completion(&mut server.accept().await?).await
    })
    .await;
    assert_answered(&output, served);
    assert_eq!(counter.opens(), 1);
}
