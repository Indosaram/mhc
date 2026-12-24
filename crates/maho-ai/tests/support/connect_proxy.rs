//! A CONNECT proxy for the connections mhc opens without reqwest. The unit tests in src/ include this
//! file as well.

use std::net::SocketAddr;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

/// Serves one connection: answers it with `reply` and, when `upstream` is given, joins it to that
/// address whatever host the client named. The receiver yields the request head.
pub async fn connect_proxy(
    reply: &'static str,
    upstream: Option<SocketAddr>,
) -> (SocketAddr, oneshot::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
    let address = listener.local_addr().expect("proxy address");
    let (head_tx, head) = oneshot::channel();
    tokio::spawn(async move {
        let (mut client, _) = listener.accept().await.expect("accept client");
        let mut received = Vec::new();
        while !received.ends_with(b"\r\n\r\n") {
            received.push(client.read_u8().await.expect("read request head"));
        }
        head_tx
            .send(String::from_utf8(received).expect("request head is text"))
            .expect("the test waits for the request head");
        client
            .write_all(format!("{reply}\r\n\r\n").as_bytes())
            .await
            .expect("answer client");
        if let Some(upstream) = upstream {
            let mut server = TcpStream::connect(upstream)
                .await
                .expect("connect upstream");
            // Ends when either side goes away, cleanly or not.
            let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
        }
    });
    (address, head)
}
