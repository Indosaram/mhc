//! `--serve <endpoint>` SKELETON: the stdio protocol on a local socket (a
//! unix socket path, or `\\.\pipe\<name>` on Windows), one client at a time,
//! one session shared by successive clients, exit after `--idle-ms` without a
//! client. The daemon session rule, `--oneshot`, and `--resume` are todo 47.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use crate::connection::serve_connection;
use crate::engine::Engine;
use crate::termination::Termination;

/// # Errors
/// The endpoint cannot be created or accepting a client failed.
pub async fn run_serve(
    engine: Arc<Engine>,
    endpoint: &str,
    idle: Duration,
    mut termination: Termination,
) -> io::Result<()> {
    let served = listen(&engine, endpoint, idle, &mut termination).await;
    engine.shutdown().await;
    served
}

/// The readiness line a supervisor waits for before connecting.
fn listening(endpoint: &str) {
    eprintln!("senpi-desktop-engine: serving on {endpoint}");
}

fn client_failed(error: &io::Error) {
    eprintln!("senpi-desktop-engine: --serve client connection failed: {error}");
}

#[cfg(unix)]
async fn listen(
    engine: &Arc<Engine>,
    endpoint: &str,
    idle: Duration,
    termination: &mut Termination,
) -> io::Result<()> {
    let listener = tokio::net::UnixListener::bind(endpoint)?;
    listening(endpoint);
    let served = async {
        loop {
            let accepted = tokio::select! {
                accepted = tokio::time::timeout(idle, listener.accept()) => accepted,
                () = termination.requested() => return Ok(()),
            };
            let Ok(accepted) = accepted else {
                return Ok(());
            };
            let (reader, writer) = accepted?.0.into_split();
            let served =
                serve_connection(Arc::clone(engine), reader, writer, termination.clone()).await;
            if let Err(error) = served {
                client_failed(&error);
            }
        }
    }
    .await;
    let removed = std::fs::remove_file(endpoint);
    served.and(removed)
}

#[cfg(windows)]
async fn listen(
    engine: &Arc<Engine>,
    endpoint: &str,
    idle: Duration,
    termination: &mut Termination,
) -> io::Result<()> {
    use tokio::net::windows::named_pipe::ServerOptions;

    let mut server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(endpoint)?;
    listening(endpoint);
    loop {
        let connected = tokio::select! {
            connected = tokio::time::timeout(idle, server.connect()) => connected,
            () = termination.requested() => return Ok(()),
        };
        let Ok(connected) = connected else {
            return Ok(());
        };
        connected?;
        let client = std::mem::replace(&mut server, ServerOptions::new().create(endpoint)?);
        let (reader, writer) = tokio::io::split(client);
        let served =
            serve_connection(Arc::clone(engine), reader, writer, termination.clone()).await;
        if let Err(error) = served {
            client_failed(&error);
        }
    }
}

#[cfg(not(any(unix, windows)))]
async fn listen(
    _engine: &Arc<Engine>,
    endpoint: &str,
    _idle: Duration,
    _termination: &mut Termination,
) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!("--serve {endpoint}: local sockets are unsupported on this platform"),
    ))
}
