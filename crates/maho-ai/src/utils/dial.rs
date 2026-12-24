//! Opens the connections that reqwest does not: Cursor's HTTP/2 stream and the OpenAI WebSockets. They
//! follow the proxy rules of every other request and trust the same certificates.

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use base64::Engine;
use percent_encoding::percent_decode_str;
use rustls_pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpStream, lookup_host};
use tokio_rustls::TlsConnector;
use url::Url;

use crate::types::ProviderEnv;
use crate::utils::http_client::tls_config;
use crate::utils::node_http_proxy::{
    PROXY_NOT_LISTENING, ProxyUrlError, proxy_name, resolve_http_proxy_url_for_target,
};

const SOCKS_PORT: u16 = 1080;
/// Far more than any proxy answers a CONNECT with.
const MAX_CONNECT_ANSWER: u64 = 16 * 1024;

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
        source: io::Error,
    },
    #[error("{0}")]
    Io(#[from] io::Error),
}

impl DialError {
    /// Whether another attempt a moment later may get through. A proxy that refuses, or that is not there,
    /// and a certificate that is not trusted stay as they are.
    pub fn may_pass(&self) -> bool {
        match self {
            Self::NoAddress | Self::ProxySetting(_) => false,
            Self::Proxy { source, .. } => matches!(
                source.kind(),
                io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::TimedOut
                    | io::ErrorKind::HostUnreachable
                    | io::ErrorKind::NetworkUnreachable
                    | io::ErrorKind::NetworkDown
            ),
            Self::Io(error) => !matches!(
                error.kind(),
                io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput
            ),
        }
    }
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
                proxy: proxy_name(&proxy),
                target: address,
                source,
            })?,
        None => tcp(&*address).await?,
    };
    if matches!(target.scheme(), "https" | "wss") {
        Ok(start_tls(stream, target, alpn).await?)
    } else {
        Ok(stream)
    }
}

/// The proxy [`connect`] would use for `target`, without its credentials.
pub fn proxy_in_use(target: &str, env: Option<&ProviderEnv>) -> Option<String> {
    let proxy = proxy_for(&Url::parse(target).ok()?, env).ok()??;
    Some(proxy_name(&proxy))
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

/// A name lookup fails with no error kind of its own. A name server may answer a moment later.
async fn lookup(address: &str) -> io::Result<impl Iterator<Item = SocketAddr>> {
    lookup_host(address)
        .await
        .map_err(|error| io::Error::new(io::ErrorKind::HostUnreachable, error.to_string()))
}

async fn tcp(address: impl tokio::net::ToSocketAddrs) -> io::Result<BoxedStream> {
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
async fn tunnel(proxy: &Url, target: &str) -> io::Result<BoxedStream> {
    let address = address(proxy).ok_or(io::ErrorKind::InvalidInput)?;
    let addresses: Vec<SocketAddr> = lookup(&address).await?.collect();
    let mut stream = tcp(&addresses[..]).await.map_err(|error| {
        if error.kind() == io::ErrorKind::ConnectionRefused {
            io::Error::new(error.kind(), PROXY_NOT_LISTENING)
        } else {
            error
        }
    })?;
    if proxy.scheme() == "https" {
        stream = start_tls(stream, proxy, &[]).await?;
    }
    let credentials = credentials(proxy);
    if is_socks(proxy) {
        // `socks5` resolves the name here, `socks5h` leaves it to the proxy.
        let destination = socks_destination(target, proxy.scheme() == "socks5").await?;
        socks_handshake(&mut stream, credentials, &destination).await?;
    } else {
        connect_handshake(&mut stream, credentials, target).await?;
    }
    Ok(stream)
}

/// RFC 9110, section 9.3.6. hyper-util's `Tunnel` does not say what the proxy answered.
async fn connect_handshake(
    stream: &mut BoxedStream,
    credentials: Option<(String, String)>,
    target: &str,
) -> io::Result<()> {
    let mut request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
    if let Some((user, password)) = credentials {
        let token = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
        request.push_str(&format!("Proxy-Authorization: Basic {token}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).await?;
    stream.flush().await?;
    // Byte by byte: what follows the empty line belongs to the target.
    let mut answer = Vec::new();
    let mut limited = stream.take(MAX_CONNECT_ANSWER);
    while !answer.ends_with(b"\r\n\r\n") {
        match limited.read_u8().await {
            Ok(byte) => answer.push(byte),
            Err(_) if limited.limit() == 0 => return Err(not_http()),
            Err(error) => return Err(error),
        }
    }
    let answer = String::from_utf8_lossy(&answer);
    let status = answer
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("HTTP/1."))
        .and_then(|line| line.split_once(' '))
        .map(|(_, status)| status.trim())
        .ok_or_else(not_http)?;
    let code: u16 = status
        .split(' ')
        .next()
        .and_then(|code| code.parse().ok())
        .ok_or_else(not_http)?;
    match code {
        200..=299 => Ok(()),
        // The proxy is busy, or tried and could not reach the target.
        408 | 429 | 500..=599 => Err(io::Error::new(
            io::ErrorKind::HostUnreachable,
            format!("the proxy answered {status}"),
        )),
        407 => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("the proxy wants a valid user name and password ({status})"),
        )),
        _ => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("the proxy refused the connection ({status})"),
        )),
    }
}

fn not_http() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "the proxy did not answer as an HTTP proxy",
    )
}

/// `target`, a `host:port`, as RFC 1928 writes an address: its type, the address and the port.
async fn socks_destination(target: &str, resolve_here: bool) -> io::Result<Vec<u8>> {
    let address = match target.parse::<SocketAddr>() {
        Ok(address) => Some(address),
        Err(_) if resolve_here => Some(
            lookup(target)
                .await?
                .min_by_key(SocketAddr::is_ipv6)
                .ok_or_else(|| io::Error::from(io::ErrorKind::HostUnreachable))?,
        ),
        Err(_) => None,
    };
    let mut destination = Vec::new();
    let port = match address {
        Some(address) => {
            match address.ip() {
                IpAddr::V4(ip) => {
                    destination.push(1);
                    destination.extend(ip.octets());
                }
                IpAddr::V6(ip) => {
                    destination.push(4);
                    destination.extend(ip.octets());
                }
            }
            address.port()
        }
        None => {
            let (host, port) = target.rsplit_once(':').unwrap_or((target, ""));
            destination.push(3);
            push_with_length(&mut destination, host)?;
            port.parse::<u16>()
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?
        }
    };
    destination.extend(port.to_be_bytes());
    Ok(destination)
}

fn push_with_length(message: &mut Vec<u8>, text: &str) -> io::Result<()> {
    let length = u8::try_from(text.len()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "SOCKS5 takes at most 255 bytes for a host name, a user name or a password",
        )
    })?;
    message.push(length);
    message.extend(text.as_bytes());
    Ok(())
}

/// RFC 1928, with the login of RFC 1929. hyper-util's `SocksV5` cannot name an IPv6 address: it sends the
/// bracketed text as a host name.
async fn socks_handshake(
    stream: &mut BoxedStream,
    credentials: Option<(String, String)>,
    destination: &[u8],
) -> io::Result<()> {
    let greeting: &[u8] = if credentials.is_some() {
        &[5, 2, 0, 2]
    } else {
        &[5, 1, 0]
    };
    stream.write_all(greeting).await?;
    let mut choice = [0; 2];
    stream.read_exact(&mut choice).await?;
    match (choice, credentials) {
        ([5, 0], _) => {}
        ([5, 2], Some((user, password))) => {
            let mut login = vec![1];
            push_with_length(&mut login, &user)?;
            push_with_length(&mut login, &password)?;
            stream.write_all(&login).await?;
            let mut answer = [0; 2];
            stream.read_exact(&mut answer).await?;
            if answer[1] != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "the proxy refused the user name or password",
                ));
            }
        }
        ([5, _], _) => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the proxy asks for a login that the proxy URL does not provide",
            ));
        }
        _ => return Err(not_socks5()),
    }

    let mut request = vec![5, 1, 0];
    request.extend(destination);
    stream.write_all(&request).await?;
    let mut answer = [0; 4];
    stream.read_exact(&mut answer).await?;
    if answer[0] != 5 {
        return Err(not_socks5());
    }
    if answer[1] != 0 {
        let reason = match answer[1] {
            2 => "its rules do not allow the connection",
            3 => "network unreachable",
            4 => "host unreachable",
            5 => "connection refused",
            6 => "time to live expired",
            8 => "it does not support this type of address",
            _ => "general failure",
        };
        let kind = match answer[1] {
            2 => io::ErrorKind::PermissionDenied,
            8 => io::ErrorKind::Unsupported,
            _ => io::ErrorKind::HostUnreachable,
        };
        return Err(io::Error::new(
            kind,
            format!(
                "the proxy could not connect: {reason} (SOCKS5 reply {})",
                answer[1]
            ),
        ));
    }
    // The address the proxy connects from, of no use here, precedes the first byte of the target.
    let length = match answer[3] {
        1 => 4,
        3 => usize::from(stream.read_u8().await?),
        4 => 16,
        _ => return Err(not_socks5()),
    };
    stream.read_exact(&mut vec![0; length + 2]).await?;
    Ok(())
}

fn not_socks5() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "the proxy did not answer as a SOCKS5 proxy",
    )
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::connect_proxy::connect_proxy;
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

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
        for (answer, reason, may_pass) in [
            (
                "HTTP/1.1 403 Forbidden",
                "the proxy refused the connection (403 Forbidden)",
                false,
            ),
            (
                "HTTP/1.1 407 Proxy Authentication Required",
                "the proxy wants a valid user name and password (407 Proxy Authentication Required)",
                false,
            ),
            (
                "HTTP/1.1 502 Bad Gateway",
                "the proxy answered 502 Bad Gateway",
                true,
            ),
            (
                "HTTP/1.1 429 Too Many Requests",
                "the proxy answered 429 Too Many Requests",
                true,
            ),
            (
                "SSH-2.0-server",
                "the proxy did not answer as an HTTP proxy",
                false,
            ),
        ] {
            let (proxy, _head) = connect_proxy(answer, None).await;
            let env = env(&[("HTTPS_PROXY", format!("http://user:secret@{proxy}"))]);
            let error = connect(&url("https://origin.invalid/"), &[], Some(&env))
                .await
                .err()
                .expect("refused");
            assert_eq!(
                error.to_string(),
                format!(
                    "Connection to origin.invalid:443 through the proxy http://{proxy} failed: {reason}"
                )
            );
            assert_eq!(error.may_pass(), may_pass, "{answer}");
        }
    }

    #[tokio::test]
    async fn a_proxy_name_that_does_not_resolve_may_do_so_later() {
        let env = env(&[("HTTPS_PROXY", "http://proxy.invalid:3128".to_owned())]);
        let error = connect(&url("https://origin.invalid/"), &[], Some(&env))
            .await
            .err()
            .expect("no such name");
        assert!(error.to_string().contains("proxy.invalid:3128"), "{error}");
        assert!(error.may_pass(), "{error}");
    }

    #[tokio::test]
    async fn a_proxy_that_is_not_running_is_named() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let proxy = listener.local_addr().expect("address");
        drop(listener);
        let env = env(&[("HTTPS_PROXY", format!("http://user:secret@{proxy}"))]);
        let error = connect(&url("https://origin.invalid/"), &[], Some(&env))
            .await
            .err()
            .expect("nothing listens");
        assert_eq!(
            error.to_string(),
            format!(
                "Connection to origin.invalid:443 through the proxy http://{proxy} failed: nothing accepts \
                 connections at this address"
            )
        );
        assert!(!error.may_pass());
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

    /// What a client asked a SOCKS5 proxy for.
    #[derive(Debug, PartialEq, Eq)]
    enum Asked {
        Address(SocketAddr),
        Name(String, u16),
    }

    async fn read_text(socket: &mut TcpStream) -> String {
        let length = socket.read_u8().await.expect("length");
        let mut text = vec![0; usize::from(length)];
        socket.read_exact(&mut text).await.expect("text");
        String::from_utf8(text).expect("UTF-8")
    }

    /// Serves one connection: answers the request with the code `reply` and, for 0, joins the client to
    /// `origin` whatever it asked for. Lets in without a login unless `login` names one.
    async fn socks_proxy(
        login: Option<(&'static str, &'static str)>,
        reply: u8,
        origin: SocketAddr,
    ) -> (SocketAddr, oneshot::Receiver<Asked>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
        let address = listener.local_addr().expect("proxy address");
        let (asked_tx, asked) = oneshot::channel();
        tokio::spawn(async move {
            let (mut client, _) = listener.accept().await.expect("accept");
            assert_eq!(client.read_u8().await.expect("version"), 5);
            let count = client.read_u8().await.expect("method count");
            let mut methods = vec![0; usize::from(count)];
            client.read_exact(&mut methods).await.expect("methods");
            if let Some((user, password)) = login {
                assert!(methods.contains(&2), "{methods:?}");
                client.write_all(&[5, 2]).await.expect("ask for a login");
                assert_eq!(client.read_u8().await.expect("login version"), 1);
                let given = (read_text(&mut client).await, read_text(&mut client).await);
                assert_eq!(given, (user.to_owned(), password.to_owned()));
                client.write_all(&[1, 0]).await.expect("accept login");
            } else {
                assert!(methods.contains(&0), "{methods:?}");
                client.write_all(&[5, 0]).await.expect("choose no login");
            }
            let mut request = [0; 4];
            client.read_exact(&mut request).await.expect("request");
            assert_eq!(request[..3], [5, 1, 0]);
            let asked = match request[3] {
                1 => {
                    let ip = client.read_u32().await.expect("IPv4 address");
                    let port = client.read_u16().await.expect("port");
                    Asked::Address((std::net::Ipv4Addr::from(ip), port).into())
                }
                4 => {
                    let ip = client.read_u128().await.expect("IPv6 address");
                    let port = client.read_u16().await.expect("port");
                    Asked::Address((std::net::Ipv6Addr::from(ip), port).into())
                }
                3 => {
                    let name = read_text(&mut client).await;
                    Asked::Name(name, client.read_u16().await.expect("port"))
                }
                other => panic!("address type {other}"),
            };
            asked_tx
                .send(asked)
                .expect("the test waits for the request");
            // The bound address is a name here, the only form whose length varies.
            client
                .write_all(&[5, reply, 0, 3, 2, b'm', b'e', 0, 0])
                .await
                .expect("answer request");
            if reply == 0 {
                let mut server = TcpStream::connect(origin).await.expect("reach origin");
                // Ends when either side goes away, cleanly or not.
                let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
            }
        });
        (address, asked)
    }

    #[tokio::test]
    async fn a_socks5h_proxy_gets_the_unresolved_name() {
        let (proxy, asked) = socks_proxy(None, 0, pong_server().await).await;
        let env = env(&[("ALL_PROXY", format!("socks5h://{proxy}"))]);
        let stream = connect(&url("http://origin.invalid:8080/"), &[], Some(&env))
            .await
            .expect("tunnel");
        assert_pong(stream).await;
        assert_eq!(
            asked.await.expect("request"),
            Asked::Name("origin.invalid".to_owned(), 8080)
        );
    }

    #[tokio::test]
    async fn a_socks5_proxy_gets_an_ipv6_target_as_an_address() {
        for scheme in ["socks5", "socks5h"] {
            let (proxy, asked) = socks_proxy(None, 0, pong_server().await).await;
            let env = env(&[("ALL_PROXY", format!("{scheme}://{proxy}"))]);
            let stream = connect(&url("http://[2001:db8::1]:8080/"), &[], Some(&env))
                .await
                .expect("tunnel");
            assert_pong(stream).await;
            assert_eq!(
                asked.await.expect("request"),
                Asked::Address("[2001:db8::1]:8080".parse().expect("address")),
                "{scheme}"
            );
        }
    }

    #[tokio::test]
    async fn a_socks5_proxy_gets_the_login_and_the_resolved_address() {
        let login = Some(("us@er", "pa:ss"));
        let (proxy, asked) = socks_proxy(login, 0, pong_server().await).await;
        let proxy = url(&format!("socks5://us%40er:pa%3Ass@{proxy}"));
        let stream = tunnel(&proxy, "localhost:8080").await.expect("tunnel");
        assert_pong(stream).await;
        let Asked::Address(address) = asked.await.expect("request") else {
            panic!("the name was not resolved");
        };
        assert!(address.ip().is_loopback(), "{address}");
        assert_eq!(address.port(), 8080);
    }

    #[tokio::test]
    async fn a_socks_refusal_is_explained() {
        let (proxy, _asked) = socks_proxy(None, 2, pong_server().await).await;
        let env = env(&[("ALL_PROXY", format!("socks5h://{proxy}"))]);
        let error = connect(&url("http://origin.invalid/"), &[], Some(&env))
            .await
            .err()
            .expect("refused")
            .to_string();
        assert_eq!(
            error,
            format!(
                "Connection to origin.invalid:80 through the proxy socks5h://{proxy} failed: the proxy could \
                 not connect: its rules do not allow the connection (SOCKS5 reply 2)"
            )
        );
    }

    /// The clients that reqwest connects have SOCKS too.
    #[tokio::test]
    async fn reqwest_goes_through_a_socks_proxy() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind origin");
        let origin = listener.local_addr().expect("origin address");
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(socket.read_u8().await.expect("request head"));
            }
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\npong")
                .await
                .expect("answer");
        });
        let (proxy, asked) = socks_proxy(None, 0, origin).await;
        let body = crate::utils::http_client::client_builder()
            .proxy(reqwest::Proxy::all(format!("socks5h://{proxy}")).expect("proxy URL"))
            .build()
            .expect("client")
            .get("http://origin.invalid/")
            .send()
            .await
            .expect("response")
            .text()
            .await
            .expect("body");
        assert_eq!(body, "pong");
        assert_eq!(
            asked.await.expect("request"),
            Asked::Name("origin.invalid".to_owned(), 80)
        );
    }
}
