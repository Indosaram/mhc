//! Opens the connections that reqwest does not: Cursor's HTTP/2 stream and the OpenAI WebSockets. They
//! follow the proxy rules of every other request and trust the same certificates.

use std::error::Error;
use std::future::{Ready, ready};
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::task::{Context, Poll};

use base64::Engine;
use http::{HeaderValue, Uri};
use hyper_util::client::legacy::connect::proxy::{SocksV5, Tunnel};
use hyper_util::rt::TokioIo;
use percent_encoding::percent_decode_str;
use rustls_pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpStream, lookup_host};
use tokio_rustls::TlsConnector;
use tower_service::Service;
use url::Url;

use crate::types::ProviderEnv;
use crate::utils::http_client::tls_config;
use crate::utils::node_http_proxy::{ProxyUrlError, resolve_http_proxy_url_for_target};

const SOCKS_PORT: u16 = 1080;

pub trait ByteStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> ByteStream for T {}

/// A TCP or TLS connection, direct or inside a proxy tunnel.
pub type BoxedStream = Box<dyn ByteStream>;

#[derive(Debug, thiserror::Error)]
pub enum DialError {
    #[error("The URL names no host and port to connect to")]
    NoAddress,
    #[error("{0}")]
    ProxySetting(#[from] ProxyUrlError),
    #[error("Connection to {target} through the proxy {proxy} failed: {source}")]
    Proxy {
        /// Without the credentials of the setting.
        proxy: String,
        target: String,
        source: Box<dyn Error + Send + Sync>,
    },
    #[error("{0}")]
    Io(#[from] io::Error),
}

/// Connects to `target` through the proxy `env` or the process environment names for it. An `https`
/// or `wss` target also gets TLS, offering the protocols in `alpn`.
pub async fn connect(
    target: &Url,
    alpn: &[&[u8]],
    env: Option<&ProviderEnv>,
) -> Result<BoxedStream, DialError> {
    let address = address(target).ok_or(DialError::NoAddress)?;
    let stream = match proxy_for(target, env)? {
        Some(proxy) => tunnel(&proxy, &address)
            .await
            .map_err(|source| DialError::Proxy {
                proxy: format!(
                    "{}://{}",
                    proxy.scheme(),
                    self::address(&proxy).unwrap_or_default()
                ),
                target: address,
                source,
            })?,
        None => tcp(&address).await?,
    };
    if matches!(target.scheme(), "https" | "wss") {
        Ok(start_tls(stream, target, alpn).await?)
    } else {
        Ok(stream)
    }
}

/// `host:port`, with an IPv6 host in brackets.
fn address(url: &Url) -> Option<String> {
    let port = url
        .port_or_known_default()
        .or_else(|| is_socks(url).then_some(SOCKS_PORT))?;
    Some(format!("{}:{port}", url.host_str()?))
}

fn is_socks(proxy: &Url) -> bool {
    matches!(proxy.scheme(), "socks5" | "socks5h")
}

/// The proxy settings are named after the HTTP schemes, so a WebSocket follows its HTTP counterpart.
fn proxy_for(target: &Url, env: Option<&ProviderEnv>) -> Result<Option<Url>, ProxyUrlError> {
    let target = match target.as_str().strip_prefix("ws") {
        Some(rest) => format!("http{rest}"),
        None => target.to_string(),
    };
    resolve_http_proxy_url_for_target(&target, env)
}

async fn tcp(address: &str) -> io::Result<BoxedStream> {
    let stream = TcpStream::connect(address).await?;
    // Only a latency hint: a connection that already failed reports that at its first read.
    let _ = stream.set_nodelay(true);
    Ok(Box::new(stream))
}

async fn start_tls(stream: BoxedStream, url: &Url, alpn: &[&[u8]]) -> io::Result<BoxedStream> {
    let host = url
        .host_str()
        .unwrap_or_default()
        .trim_matches(['[', ']'])
        .to_owned();
    let name = ServerName::try_from(host)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))?;
    let stream = TlsConnector::from(Arc::new(tls_config(alpn)))
        .connect(name, stream)
        .await?;
    Ok(Box::new(stream))
}

/// Asks `proxy` for a connection to `target`, a `host:port`.
async fn tunnel(proxy: &Url, target: &str) -> Result<BoxedStream, Box<dyn Error + Send + Sync>> {
    let mut stream = tcp(&address(proxy).ok_or(DialError::NoAddress)?).await?;
    if proxy.scheme() == "https" {
        stream = start_tls(stream, proxy, &[]).await?;
    }
    let connected = Connected(Some(TokioIo::new(stream)));
    let credentials = credentials(proxy);
    let stream = if is_socks(proxy) {
        // `socks5` resolves the name here, `socks5h` leaves it to the proxy.
        let target = if proxy.scheme() == "socks5" {
            lookup_host(target)
                .await?
                .min_by_key(SocketAddr::is_ipv6)
                .ok_or_else(|| io::Error::from(io::ErrorKind::HostUnreachable))?
                .to_string()
        } else {
            target.to_owned()
        };
        let mut socks = SocksV5::new(Uri::default(), connected);
        if let Some((user, password)) = credentials {
            socks = socks.with_auth(user, password);
        }
        socks.call(target.parse()?).await?
    } else {
        let mut connect = Tunnel::new(Uri::default(), connected);
        if let Some((user, password)) = credentials {
            let token =
                base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
            connect = connect.with_auth(HeaderValue::from_str(&format!("Basic {token}"))?);
        }
        connect.call(target.parse()?).await?
    };
    Ok(stream.into_inner())
}

fn credentials(proxy: &Url) -> Option<(String, String)> {
    if proxy.username().is_empty() && proxy.password().is_none() {
        return None;
    }
    let decode = |text: &str| percent_decode_str(text).decode_utf8_lossy().into_owned();
    Some((
        decode(proxy.username()),
        decode(proxy.password().unwrap_or_default()),
    ))
}

/// Hands hyper-util's proxy handshakes the connection to the proxy, which is already open.
struct Connected(Option<TokioIo<BoxedStream>>);

impl Service<Uri> for Connected {
    type Response = TokioIo<BoxedStream>;
    type Error = io::Error;
    type Future = Ready<io::Result<TokioIo<BoxedStream>>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _: Uri) -> Self::Future {
        ready(
            self.0
                .take()
                .ok_or_else(|| io::ErrorKind::NotConnected.into()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::connect_proxy::connect_proxy;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn env(pairs: &[(&str, String)]) -> ProviderEnv {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), value.clone()))
            .collect()
    }

    fn url(text: &str) -> Url {
        Url::parse(text).expect("URL")
    }

    /// Answers `ping` with `pong` on one connection.
    async fn pong_server() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind origin");
        let address = listener.local_addr().expect("origin address");
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            answer_ping(&mut socket).await;
        });
        address
    }

    async fn answer_ping(socket: &mut TcpStream) {
        let mut ping = [0; 4];
        socket.read_exact(&mut ping).await.expect("read ping");
        assert_eq!(&ping, b"ping");
        socket.write_all(b"pong").await.expect("write pong");
    }

    async fn assert_pong(mut stream: BoxedStream) {
        stream.write_all(b"ping").await.expect("write ping");
        let mut pong = [0; 4];
        stream.read_exact(&mut pong).await.expect("read pong");
        assert_eq!(&pong, b"pong");
    }

    #[tokio::test]
    async fn a_proxy_gets_the_target_and_the_credentials() {
        let origin = pong_server().await;
        let (proxy, head) =
            connect_proxy("HTTP/1.1 200 Connection established", Some(origin)).await;
        let env = env(&[("HTTP_PROXY", format!("http://us%40er:pa%3Ass@{proxy}"))]);
        // The name does not resolve, so only the proxy can reach it.
        let stream = connect(&url("http://origin.invalid:8080/"), &[], Some(&env))
            .await
            .expect("tunnel");
        assert_pong(stream).await;
        let head = head.await.expect("request head");
        assert!(
            head.starts_with("CONNECT origin.invalid:8080 HTTP/1.1\r\n"),
            "{head}"
        );
        let token = base64::engine::general_purpose::STANDARD.encode("us@er:pa:ss");
        assert!(
            head.contains(&format!("Proxy-Authorization: Basic {token}\r\n")),
            "{head}"
        );
    }

    #[tokio::test]
    async fn a_proxy_without_a_scheme_gets_a_plain_connect() {
        let (proxy, head) = connect_proxy("HTTP/1.1 403 Forbidden", None).await;
        let env = env(&[("HTTPS_PROXY", proxy.to_string())]);
        let refused = connect(&url("https://origin.invalid/"), &[], Some(&env)).await;
        assert!(matches!(refused, Err(DialError::Proxy { .. })));
        let head = head.await.expect("request head");
        assert!(head.starts_with("CONNECT origin.invalid:443 "), "{head}");
    }

    #[tokio::test]
    async fn a_no_proxy_host_is_reached_directly() {
        let origin = pong_server().await;
        let env = env(&[
            ("HTTP_PROXY", "http://proxy.invalid:3128".to_owned()),
            ("NO_PROXY", "127.0.0.1".to_owned()),
        ]);
        let stream = connect(&url(&format!("http://{origin}/")), &[], Some(&env))
            .await
            .expect("direct connection");
        assert_pong(stream).await;
    }

    #[tokio::test]
    async fn a_refusing_proxy_is_named_without_its_password() {
        let (proxy, _head) = connect_proxy("HTTP/1.1 403 Forbidden", None).await;
        let env = env(&[("HTTPS_PROXY", format!("http://user:secret@{proxy}"))]);
        let error = connect(&url("https://origin.invalid/"), &[], Some(&env))
            .await
            .err()
            .expect("refused")
            .to_string();
        assert!(
            error.starts_with(&format!(
                "Connection to origin.invalid:443 through the proxy http://{proxy} failed: "
            )),
            "{error}"
        );
        assert!(!error.contains("secret"), "{error}");
    }

    #[test]
    fn a_websocket_uses_the_proxy_of_its_http_scheme() {
        let env = env(&[
            ("HTTPS_PROXY", "http://secure.example:1".to_owned()),
            ("HTTP_PROXY", "http://plain.example:2".to_owned()),
            ("NO_PROXY", "direct.example:443".to_owned()),
        ]);
        let host = |target: &str| {
            proxy_for(&url(target), Some(&env))
                .expect("proxy setting")
                .and_then(|proxy| proxy.host_str().map(str::to_owned))
        };
        assert_eq!(
            host("wss://origin.example/").as_deref(),
            Some("secure.example")
        );
        assert_eq!(
            host("ws://origin.example/").as_deref(),
            Some("plain.example")
        );
        assert_eq!(host("wss://direct.example/"), None);
    }

    #[tokio::test]
    async fn a_socks5h_proxy_gets_the_unresolved_name() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
        let proxy = listener.local_addr().expect("proxy address");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut greeting = [0; 3];
            socket.read_exact(&mut greeting).await.expect("greeting");
            assert_eq!(greeting, [5, 1, 0]);
            socket.write_all(&[5, 0]).await.expect("choose no login");
            let mut request = [0; 5];
            socket.read_exact(&mut request).await.expect("request");
            assert_eq!(request[..4], [5, 1, 0, 3]);
            let mut name = vec![0; usize::from(request[4])];
            socket.read_exact(&mut name).await.expect("host name");
            let port = socket.read_u16().await.expect("port");
            socket
                .write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])
                .await
                .expect("accept request");
            answer_ping(&mut socket).await;
            (String::from_utf8(name).expect("host name is text"), port)
        });
        let stream = tunnel(&url(&format!("socks5h://{proxy}")), "origin.invalid:443")
            .await
            .expect("tunnel");
        assert_pong(stream).await;
        assert_eq!(
            server.await.expect("proxy task"),
            ("origin.invalid".to_owned(), 443)
        );
    }
}
