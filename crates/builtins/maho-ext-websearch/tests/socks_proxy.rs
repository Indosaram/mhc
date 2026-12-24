//! This crate has its own reqwest version, so its SOCKS support is switched on separately.

use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;

#[tokio::test]
async fn a_socks_proxy_is_greeted_in_its_own_protocol() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
    let proxy = listener.local_addr().expect("proxy address");
    let server = tokio::spawn(async move {
        let (mut client, _) = listener.accept().await.expect("accept");
        let mut greeting = [0; 3];
        client.read_exact(&mut greeting).await.expect("greeting");
        greeting
    });
    // The proxy hangs up after the greeting, so the request itself fails.
    reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(format!("socks5h://{proxy}")).expect("proxy URL"))
        .build()
        .expect("client")
        .get("http://origin.invalid/")
        .send()
        .await
        .expect_err("the proxy hung up");
    assert_eq!(server.await.expect("proxy task"), [5, 1, 0]);
}
