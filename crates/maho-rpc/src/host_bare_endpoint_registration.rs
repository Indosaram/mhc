//! The registry record of a socket host that binds its own public socket (`--listen`, `--headless`).
//!
//! Writes `endpoint.json` itself before serving, and binds inside the endpoint's ensure lock (the
//! lock `host gc` judges and removes under). A supervised host never comes here - its ensure wrote
//! the record and holds that lock while it starts the host.

use crate::host_daemon_paths::{create_daemon_directories, create_host_daemon_paths};
use crate::host_ensure_lock::acquire_host_ensure_lock;
use std::future::Future;
use std::path::PathBuf;

/// Longer than a gc's hold of one endpoint (its 2 s lock wait, the evidence probes, the removal).
const REGISTRATION_LOCK_WAIT_MS: u64 = 10_000;

/// The endpoint secret of a host that binds `socket` itself, with the endpoint's lock: a gc deletes the secret of an
/// endpoint nobody serves, so the caller keeps the lock until it listens with this secret.
#[cfg(any(windows, test))]
pub(crate) async fn claim_bare_socket_secret(
    socket: &str,
) -> std::io::Result<(Vec<u8>, crate::ownership_safe_lock::OwnershipSafeLock)> {
    use crate::ownership_safe_lock::LockError;
    let platform = crate::host_endpoint_names::platform();
    let file =
        crate::socket_transport::socket_secret_path(socket).map_err(std::io::Error::other)?;
    let lock = acquire_host_ensure_lock(socket, REGISTRATION_LOCK_WAIT_MS, platform)
        .await
        .map_err(|error| match error {
            LockError::Sqlite(_) => std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("another process is starting or removing the host of {socket}"),
            ),
            other => std::io::Error::other(other),
        })?;
    let secret = crate::socket_transport::ensure_socket_secret(std::path::Path::new(&file))?;
    Ok((secret.to_vec(), lock))
}

pub struct BareEndpointRegistration<L>
where
    L: FnMut(String),
{
    pub agent_dir: PathBuf,
    pub socket: String,
    pub log: L,
}

impl<L> BareEndpointRegistration<L>
where
    L: FnMut(String),
{
    /// Writes the registry record of the endpoint. The caller holds the endpoint's lock.
    pub(crate) fn record(mut self) {
        let paths = create_host_daemon_paths(&self.socket, &self.agent_dir);
        if let Err(cause) = create_daemon_directories(&paths) {
            (self.log)(format!("endpoint registry record not written: {cause}"));
        }
    }
}

pub async fn bind_registered_endpoint<T, F, L>(
    mut registration: BareEndpointRegistration<L>,
    bind: impl FnOnce() -> F,
) -> T
where
    F: Future<Output = T>,
    L: FnMut(String),
{
    // An abstract socket has no path, so it has no daemon directory either.
    if registration.socket.starts_with('\0') {
        return bind().await;
    }
    let platform = crate::host_endpoint_names::platform();
    let mut lock =
        match acquire_host_ensure_lock(&registration.socket, REGISTRATION_LOCK_WAIT_MS, platform)
            .await
        {
            Ok(lock) => Some(lock),
            Err(cause) => {
                (registration.log)(format!(
                    "endpoint ensure lock unavailable, registering without it: {cause}"
                ));
                None
            }
        };
    registration.record();
    let result = bind().await;
    if let Some(lock) = lock.as_mut() {
        let _ = lock.release();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_gc_leaves_the_secret_of_a_bare_host_that_is_not_listening_yet() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("bare.sock").to_string_lossy().into_owned();
        // An earlier host left its record; nobody serves the socket.
        let paths = create_host_daemon_paths(&socket, temp.path());
        create_daemon_directories(&paths).unwrap();
        let (secret, mut lock) = claim_bare_socket_secret(&socket).await.unwrap();
        assert!(matches!(
            crate::host_gc::gc_endpoint(&socket, &paths.dir, None)
                .await
                .unwrap(),
            crate::host_gc::Judged::Kept("locked")
        ));
        let file = crate::socket_transport::socket_secret_path(&socket).unwrap();
        assert_eq!(
            crate::socket_transport::read_socket_secret(std::path::Path::new(&file))
                .unwrap()
                .to_vec(),
            secret
        );
        assert!(paths.endpoint_file.exists());
        lock.release().unwrap();
    }

    #[tokio::test]
    async fn registers_endpoint_directory_around_bind_and_skips_abstract_socket() {
        let temp = tempfile::tempdir().expect("tempdir");
        let socket = temp
            .path()
            .join("rpc/bare.sock")
            .to_string_lossy()
            .into_owned();
        let mut logs = Vec::new();
        let out = bind_registered_endpoint(
            BareEndpointRegistration {
                agent_dir: temp.path().to_path_buf(),
                socket: socket.clone(),
                log: |msg| logs.push(msg),
            },
            || async { 42u32 },
        )
        .await;
        assert_eq!(out, 42);
        assert!(logs.is_empty());
        let paths = create_host_daemon_paths(&socket, temp.path());
        assert!(paths.endpoint_file.exists());

        let abstract_out = bind_registered_endpoint(
            BareEndpointRegistration {
                agent_dir: temp.path().to_path_buf(),
                socket: "\0abstract-bare".into(),
                log: |_| {},
            },
            || async { "ok" },
        )
        .await;
        assert_eq!(abstract_out, "ok");
    }
}
