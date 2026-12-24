//! The signals that ask the engine to end. They end it in an orderly way: the
//! running input stops and the desktop is put back before the process exits.

use std::future::pending;
use std::io;

use tokio::sync::watch;

/// Whether the engine was asked to end, for everything that serves requests.
#[derive(Clone)]
pub struct Termination(watch::Receiver<bool>);

impl Termination {
    /// Listens for `SIGHUP`, `SIGINT` and `SIGTERM`. A terminal that closes
    /// sends the first to the engine as well as to its host.
    ///
    /// # Errors
    /// A signal handler could not be installed.
    #[cfg(unix)]
    pub fn listen() -> io::Result<Self> {
        use tokio::signal::unix::{signal, SignalKind};

        let mut hangup = signal(SignalKind::hangup())?;
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        let (asked, listener) = watch::channel(false);
        tokio::spawn(async move {
            tokio::select! {
                _ = hangup.recv() => {}
                _ = interrupt.recv() => {}
                _ = terminate.recv() => {}
            }
            asked.send_replace(true);
        });
        Ok(Self(listener))
    }

    /// Without such signals the end of the input is what ends the engine.
    ///
    /// # Errors
    /// None on this platform.
    #[cfg(not(unix))]
    pub fn listen() -> io::Result<Self> {
        Ok(Self(watch::channel(false).1))
    }

    /// Resolves once the engine was asked to end.
    pub async fn requested(&mut self) {
        if self.0.wait_for(|asked| *asked).await.is_err() {
            pending::<()>().await;
        }
    }
}
