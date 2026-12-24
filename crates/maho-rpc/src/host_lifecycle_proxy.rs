//! The supervisor's PUBLIC socket proxy (senpi `host-lifecycle-proxy.ts`): every client reaches the host through it.
//! The proxy is sealed-hop aware (senpi#3795): the internal side is connected with the supervisor's memory-only key,
//! and a POSIX public connection is filtered by its `RpcPublicEndpoint` before admission. Draining peers can still
//! probe and receive typed open refusals without a child hop.
#[cfg(unix)]
use crate::host_admission::HostAdmission;
#[cfg(unix)]
use crate::host_client_occupancy::{ClientSeat, PublicClients};
#[cfg(unix)]
use crate::internal_channel::connect_internal_connection;
#[cfg(unix)]
use crate::rpc_public_key::RpcPublicEndpoint;
#[cfg(unix)]
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite};

/// Either side of a hop once admitted: a sealed record stream, a filtered public view, or a raw socket.
pub trait HopStream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> HopStream for T {}
pub type BoxedHop = Box<dyn HopStream>;

/// One sealed readiness probe: the internal handshake and the ready reply together, on one monotonic timer
/// (senpi#3816 review). A child that accepts the hop and stays silent that long is not a working host.
pub const INTERNAL_READINESS_PROBE_MS: u64 = 10_000;

const ACCEPT_RETRY_MIN: std::time::Duration = std::time::Duration::from_millis(50);
const ACCEPT_RETRY_MAX: std::time::Duration = std::time::Duration::from_secs(1);
/// Failures in a row that blame the listener itself, after which it is given up.
const BROKEN_LISTENER_FAILURES: u32 = 5;

/// What a listener does after a failed accept. A process out of descriptors or a client that gave up costs that one
/// connection, never the host, so the next try only waits a little longer each time. The wait survives a `select!` that
/// drops the accept.
#[derive(Default)]
pub(crate) struct AcceptRetry {
    wait: std::time::Duration,
    until: Option<tokio::time::Instant>,
    broken: u32,
}

impl AcceptRetry {
    /// Settles when the listener may accept again.
    pub(crate) async fn ready(&self) {
        if let Some(until) = self.until {
            tokio::time::sleep_until(until).await;
        }
    }

    /// The accepted connection, or `None` after a failure worth another try; an error ends the listener.
    pub(crate) fn settle<T>(&mut self, accepted: std::io::Result<T>) -> std::io::Result<Option<T>> {
        let error = match accepted {
            Ok(connection) => {
                *self = Self::default();
                return Ok(Some(connection));
            }
            Err(error) => error,
        };
        self.broken = if listener_is_broken(&error) {
            self.broken + 1
        } else {
            0
        };
        if self.broken >= BROKEN_LISTENER_FAILURES {
            return Err(error);
        }
        eprintln!("rpc listener: accept failed: {error}");
        self.wait = (self.wait * 2).clamp(ACCEPT_RETRY_MIN, ACCEPT_RETRY_MAX);
        self.until = Some(tokio::time::Instant::now() + self.wait);
        Ok(None)
    }
}

/// Whether an accept failed because its descriptor or handle is no listener (any more).
fn listener_is_broken(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    let codes = [libc::EBADF, libc::EINVAL, libc::ENOTSOCK];
    // ERROR_INVALID_HANDLE
    #[cfg(not(unix))]
    let codes = [6];
    error
        .raw_os_error()
        .is_some_and(|code| codes.contains(&code))
}

#[cfg(unix)]
#[derive(Clone)]
pub struct PublicProxyOptions {
    pub internal_socket: std::path::PathBuf,
    pub internal_key: Option<[u8; 32]>,
    pub public_endpoint: Option<Arc<RpcPublicEndpoint>>,
    pub require_token: bool,
    /// Shared authority for stopping, protocol replies and new-session admission.
    pub admission: Arc<HostAdmission>,
}

/// Opens the internal side of one public client: `None` while stopping, the sealed stream when a key is set.
#[cfg(unix)]
async fn open_internal(options: &PublicProxyOptions) -> std::io::Result<Option<BoxedHop>> {
    if options.admission.stopping() {
        return Ok(None);
    }
    let internal = tokio::net::UnixStream::connect(&options.internal_socket).await?;
    Ok(Some(match options.internal_key {
        // The proxy forwarding a public connection passes no deadline: a host whose loop stalls still serves the
        // connections made meanwhile.
        Some(key) => Box::new(
            connect_internal_connection(internal, &key, None)
                .await
                .map_err(|error| std::io::Error::other(error.0))?,
        ) as BoxedHop,
        None => Box::new(internal) as BoxedHop,
    }))
}

/// One accepted public client (senpi `createPublicProxy`'s connection handler).
#[cfg(unix)]
pub async fn proxy_public_client(
    client: tokio::net::UnixStream,
    seat: ClientSeat,
    options: PublicProxyOptions,
) -> std::io::Result<()> {
    let hop = open_internal(&options).await?;
    let client: BoxedHop = match &options.public_endpoint {
        Some(endpoint) => Box::new(crate::rpc_public_auth::public_rpc_stream(
            client,
            endpoint.clone(),
            options.require_token,
        )),
        None => Box::new(client),
    };
    // Classified by the released frames, never by bytes the public filter refused.
    let client = seat.observe(client);
    crate::host_admission_proxy::proxy_with_admission(client, hop, options.admission.clone()).await;
    Ok(())
}

/// senpi `createPublicProxy` + its listener: accepts until draining, then waits for the clients it holds.
#[cfg(unix)]
pub async fn run_public_proxy(
    listener: tokio::net::UnixListener,
    options: PublicProxyOptions,
    mut draining: tokio::sync::watch::Receiver<bool>,
    public_clients: Arc<PublicClients>,
) -> std::io::Result<()> {
    let mut clients = tokio::task::JoinSet::new();
    let mut retry = AcceptRetry::default();
    loop {
        if *draining.borrow() {
            break;
        }
        tokio::select! {
            biased;
            changed = draining.changed() => { if changed.is_err() || *draining.borrow() { break; } },
            result = clients.join_next(), if !clients.is_empty() => { let _ = result; },
            accepted = async { retry.ready().await; listener.accept().await } => {
                let Some((client, _)) = retry.settle(accepted)? else { continue };
                if *draining.borrow() { break; }
                clients.spawn(proxy_public_client(client, public_clients.admit(), options.clone()));
            }
        }
    }
    drop(listener);
    while clients.join_next().await.is_some() {}
    Ok(())
}

/// A live server answers on `socket_path`, so no second one starts there: `evidence` says how that was seen.
#[cfg(any(unix, windows))]
pub(crate) fn address_in_use(socket_path: &str, evidence: &str) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::AddrInUse,
        format!(
            "{socket_path}: address already in use by a live server ({evidence}). Listen on another address, or end that server first; a shared host ends with `{} host stop --socket \"{socket_path}\"`.",
            maho_core::config::app_command()
        ),
    )
}

/// One entry's identity including its change time: a rebind at the same inode still moves ctime.
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EntryStamp {
    dev: u64,
    ino: u64,
    ctime_ns: i128,
    socket: bool,
}

#[cfg(unix)]
fn stamp_of(socket_path: &str) -> std::io::Result<Option<EntryStamp>> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    match std::fs::symlink_metadata(socket_path) {
        Ok(entry) => Ok(Some(EntryStamp {
            dev: entry.dev(),
            ino: entry.ino(),
            ctime_ns: i128::from(entry.ctime()) * 1_000_000_000 + i128::from(entry.ctime_nsec()),
            socket: entry.file_type().is_socket(),
        })),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// senpi `prepareSocketPath`: makes `socket_path` bindable without ever removing a live listener's entry. A path the
/// kernel would truncate is refused; a dead socket entry is unlinked only while it is still the entry probed dead.
#[cfg(unix)]
pub async fn prepare_socket_path(socket_path: &str) -> std::io::Result<()> {
    prepare_socket_path_with(
        socket_path,
        async |socket: String| {
            crate::socket_ownership::socket_entry_listener_state(
                &socket,
                std::env::consts::OS,
                crate::socket_ownership::lsof_socket_holders,
            )
            .await
        },
        async || {},
    )
    .await
}

/// [`prepare_socket_path`] with its test seams (senpi `PrepareSocketPathHooks`): `listener_state` replaces the
/// listener probe; `after_stale_probe` runs after the entry was probed dead and before it is unlinked.
#[cfg(unix)]
pub async fn prepare_socket_path_with<F>(
    socket_path: &str,
    mut listener_state: impl FnMut(String) -> F,
    after_stale_probe: impl AsyncFnOnce(),
) -> std::io::Result<()>
where
    F: Future<Output = crate::socket_ownership::ListenerState>,
{
    use crate::socket_ownership::{ListenerVerdict, MAX_SOCKET_PATH_BYTES};
    if let Some(name) = socket_path.strip_prefix('\0') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            format!(
                "unix://@{name}: an abstract socket has no permissions, so every user could connect; name a path instead."
            ),
        ));
    }
    // A path the kernel would truncate binds a DIFFERENT endpoint than the one every client was told about.
    if socket_path.len() > MAX_SOCKET_PATH_BYTES {
        return Err(std::io::Error::other(format!(
            "{socket_path}: socket path is {} bytes, over the {MAX_SOCKET_PATH_BYTES}-byte limit.",
            socket_path.len()
        )));
    }
    if let Some(parent) = std::path::Path::new(socket_path).parent() {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    let Some(probed) = stamp_of(socket_path)? else {
        return Ok(());
    };
    // Linux refuses a connect to a regular file too; never remove what is not a socket.
    if !probed.socket {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AddrInUse,
            format!(
                "{socket_path}: address already in use, occupied by a non-socket entry (a symlink or other file; nothing listens there)."
            ),
        ));
    }
    let state = listener_state(socket_path.to_owned()).await;
    match state.verdict {
        ListenerVerdict::Gone => return Ok(()),
        ListenerVerdict::Live => return Err(address_in_use(socket_path, &state.evidence)),
        ListenerVerdict::Dead => {}
    }
    after_stale_probe().await;
    let unchanged = || -> std::io::Result<bool> {
        let Some(current) = stamp_of(socket_path)? else {
            return Ok(false);
        };
        if (probed.dev, probed.ino, probed.ctime_ns) != (current.dev, current.ino, current.ctime_ns)
        {
            return Err(address_in_use(
                socket_path,
                "the entry changed after it was probed",
            ));
        }
        Ok(true)
    };
    if !unchanged()? {
        return Ok(());
    }
    let again = listener_state(socket_path.to_owned()).await;
    match again.verdict {
        ListenerVerdict::Gone => return Ok(()),
        ListenerVerdict::Live => return Err(address_in_use(socket_path, &again.evidence)),
        ListenerVerdict::Dead => {}
    }
    if !unchanged()? {
        return Ok(());
    }
    match std::fs::remove_file(socket_path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// What one readiness probe found (senpi `canConnect`).
#[derive(Debug, Clone, PartialEq)]
pub enum ReadinessProbe {
    /// The ready reply's `data`.
    Ready(serde_json::Value),
    /// Not listening yet: retried until the overall deadline.
    Refused,
    /// Accepted the hop and answered nothing within the probe bound.
    Silent,
    /// Answered but could not prove the key (`host_identity_unproven` / `auth_failed`): it will not start proving it.
    Unproven(&'static str),
}

/// One sealed readiness probe over the internal hop.
#[cfg(unix)]
pub async fn probe_internal_listener(
    socket_path: &std::path::Path,
    internal_key: &[u8; 32],
    probe_ms: u64,
) -> ReadinessProbe {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let Ok(socket) = tokio::net::UnixStream::connect(socket_path).await else {
        return ReadinessProbe::Refused;
    };
    let exchange = async {
        let mut stream = match connect_internal_connection(socket, internal_key, None).await {
            Ok(stream) => stream,
            Err(error) if matches!(error.0, "host_identity_unproven" | "auth_failed") => {
                return ReadinessProbe::Unproven(error.0);
            }
            Err(_) => return ReadinessProbe::Refused,
        };
        if stream
            .write_all(
                b"{\"id\":\"internal-ready\",\"type\":\"get_protocol_info\",\"observe\":true}\n",
            )
            .await
            .and(stream.flush().await)
            .is_err()
        {
            return ReadinessProbe::Refused;
        }
        let mut lines = tokio::io::BufReader::new(stream).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(response) = serde_json::from_str::<serde_json::Value>(&line) else {
                return ReadinessProbe::Refused;
            };
            if response["id"] == "internal-ready" {
                return if response["success"] == true {
                    ReadinessProbe::Ready(response["data"].clone())
                } else {
                    ReadinessProbe::Refused
                };
            }
        }
        ReadinessProbe::Refused
    };
    // The connection was accepted: expiring now means the child is silent.
    tokio::time::timeout(std::time::Duration::from_millis(probe_ms), exchange)
        .await
        .unwrap_or(ReadinessProbe::Silent)
}

/// senpi `waitForListener`: probes the internal listener until ready, failing early on `Unproven`
/// or (unless `retry_silent` is set, `#4602`) on `Silent`.
#[cfg(unix)]
pub async fn wait_for_internal_listener(
    socket_path: &std::path::Path,
    internal_key: &[u8; 32],
    timeout_ms: u64,
    retry_silent: bool,
) -> std::io::Result<serde_json::Value> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    loop {
        let remaining_ms = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .as_millis()
            .max(1) as u64;
        let probe_ms = INTERNAL_READINESS_PROBE_MS.min(remaining_ms);
        match probe_internal_listener(socket_path, internal_key, probe_ms).await {
            ReadinessProbe::Ready(data) => return Ok(data),
            ReadinessProbe::Silent if !retry_silent => {
                return Err(std::io::Error::other(format!(
                    "{}: host accepted the internal hop but did not answer within {probe_ms}ms",
                    socket_path.display()
                )));
            }
            ReadinessProbe::Unproven(reason) => {
                return Err(std::io::Error::other(format!(
                    "{}: {reason}",
                    socket_path.display()
                )));
            }
            ReadinessProbe::Refused | ReadinessProbe::Silent => {}
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "{}: host did not start listening within {timeout_ms}ms",
                    socket_path.display()
                ),
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

#[cfg(test)]
mod accept_retry_tests {
    use super::*;
    use std::time::Duration;

    fn failure(code: i32) -> std::io::Result<&'static str> {
        Err(std::io::Error::from_raw_os_error(code))
    }

    /// EMFILE on every system the listener runs on.
    const TOO_MANY_OPEN: i32 = 24;
    #[cfg(unix)]
    const NOT_A_LISTENER: i32 = libc::EBADF;
    #[cfg(not(unix))]
    const NOT_A_LISTENER: i32 = 6;

    #[tokio::test(start_paused = true)]
    async fn a_failed_accept_waits_longer_each_time_and_a_connection_resets_the_wait() {
        let mut retry = AcceptRetry::default();
        let mut waits = Vec::new();
        for _ in 0..7 {
            assert_eq!(retry.settle(failure(TOO_MANY_OPEN)).expect("goes on"), None);
            let start = tokio::time::Instant::now();
            retry.ready().await;
            waits.push(start.elapsed());
        }
        assert_eq!(
            waits,
            [50, 100, 200, 400, 800, 1000, 1000].map(Duration::from_millis)
        );
        assert_eq!(
            retry.settle(Ok("stream")).expect("connection"),
            Some("stream")
        );
        let start = tokio::time::Instant::now();
        retry.ready().await;
        assert_eq!(start.elapsed(), Duration::ZERO);
        assert_eq!(retry.settle(failure(TOO_MANY_OPEN)).expect("goes on"), None);
        retry.ready().await;
        assert_eq!(start.elapsed(), Duration::from_millis(50));
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_listener_that_stays_broken_is_given_up() {
        let mut retry = AcceptRetry::default();
        for _ in 1..BROKEN_LISTENER_FAILURES {
            assert_eq!(
                retry.settle(failure(NOT_A_LISTENER)).expect("goes on"),
                None
            );
        }
        // Another failure in between: the listener is not proven broken.
        assert_eq!(retry.settle(failure(TOO_MANY_OPEN)).expect("goes on"), None);
        for _ in 1..BROKEN_LISTENER_FAILURES {
            assert_eq!(
                retry.settle(failure(NOT_A_LISTENER)).expect("goes on"),
                None
            );
        }
        let error = retry.settle(failure(NOT_A_LISTENER)).expect_err("broken");
        assert_eq!(error.raw_os_error(), Some(NOT_A_LISTENER));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::{Map, json};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    const KEY: [u8; 32] = [7; 32];

    /// A listener that bound the path and went away: the entry stays, and connecting to it is refused.
    fn stale_entry(path: &std::path::Path) {
        drop(std::os::unix::net::UnixListener::bind(path).expect("bind"));
    }

    fn pinned(
        verdict: crate::socket_ownership::ListenerVerdict,
    ) -> crate::socket_ownership::ListenerState {
        crate::socket_ownership::ListenerState {
            verdict,
            evidence: format!("pinned {verdict:?}"),
        }
    }

    async fn prepare(path: &std::path::Path) -> std::io::Result<()> {
        prepare_socket_path(path.to_str().expect("utf8")).await
    }

    #[tokio::test]
    async fn removes_an_entry_nobody_listens_behind() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("rpc.sock");
        stale_entry(&path);
        prepare(&path).await.expect("prepared");
        assert!(!path.exists());
        // A missing entry (and its missing parent) is prepared, not refused.
        prepare(&dir.path().join("new").join("rpc.sock"))
            .await
            .expect("absent");
        assert!(dir.path().join("new").is_dir());
        // A bare name lies in the current directory; nothing has to be created for it.
        prepare_socket_path(&format!("{}.sock", uuid::Uuid::new_v4()))
            .await
            .expect("relative");
    }

    #[tokio::test]
    async fn acts_on_each_listener_verdict_live_keeps_dead_removes_gone_leaves() {
        use crate::socket_ownership::ListenerVerdict;
        let dir = tempfile::tempdir().expect("dir");
        let live = dir.path().join("live.sock");
        stale_entry(&live);
        let error = prepare_socket_path_with(
            live.to_str().expect("utf8"),
            async |_: String| pinned(ListenerVerdict::Live),
            async || {},
        )
        .await
        .expect_err("live");
        assert!(error.to_string().contains("pinned Live"));
        assert!(live.exists());
        let dead = dir.path().join("dead.sock");
        stale_entry(&dead);
        prepare_socket_path_with(
            dead.to_str().expect("utf8"),
            async |_: String| pinned(ListenerVerdict::Dead),
            async || {},
        )
        .await
        .expect("dead");
        assert!(!dead.exists());
        let gone = dir.path().join("gone.sock");
        stale_entry(&gone);
        prepare_socket_path_with(
            gone.to_str().expect("utf8"),
            async |_: String| pinned(ListenerVerdict::Gone),
            async || {},
        )
        .await
        .expect("gone");
        assert!(gone.exists());
    }

    #[tokio::test]
    async fn refuses_a_path_a_live_listener_holds_and_keeps_it() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("rpc.sock");
        let _listener = tokio::net::UnixListener::bind(&path).expect("bind");
        let error = prepare(&path).await.expect_err("live");
        assert!(error.to_string().contains("accepting connections"));
        assert!(tokio::net::UnixStream::connect(&path).await.is_ok());
    }

    // `libc::listen` re-arms the bound listener with a backlog of one; nothing else in the test is unsafe.
    #[allow(unsafe_code)]
    #[tokio::test]
    async fn keeps_a_live_listener_whose_backlog_is_full() {
        use std::os::fd::AsRawFd;
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("rpc.sock");
        // A live listener with a backlog of one that never accepts (re-listening lowers the backlog in place).
        let stuck = std::os::unix::net::UnixListener::bind(&path).expect("bind");
        // SAFETY: `stuck` owns this listening descriptor for the whole call.
        assert_eq!(unsafe { libc::listen(stuck.as_raw_fd(), 1) }, 0);
        // Connect until the backlog is full: Linux answers EAGAIN, macOS and the BSDs refuse.
        let mut clients = Vec::new();
        let full = loop {
            assert!(clients.len() < 64, "the backlog never filled");
            match tokio::net::UnixStream::connect(&path).await {
                Ok(client) => clients.push(client),
                Err(error) => break error,
            }
        };
        assert_ne!(full.kind(), std::io::ErrorKind::NotFound);
        let error = prepare(&path).await.expect_err("live");
        assert!(
            error
                .to_string()
                .contains("address already in use by a live server")
        );
        assert!(path.symlink_metadata().is_ok());
        drop(clients);
        drop(stuck);
    }

    #[tokio::test]
    async fn keeps_an_entry_it_may_not_connect_to() {
        use std::os::unix::fs::PermissionsExt;
        if rustix::process::getuid().is_root() {
            return;
        }
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("rpc.sock");
        let _listener = tokio::net::UnixListener::bind(&path).expect("bind");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        let error = prepare(&path).await.expect_err("eacces");
        assert!(
            error
                .to_string()
                .contains("address already in use by a live server")
        );
        assert!(path.symlink_metadata().is_ok());
    }

    #[tokio::test]
    async fn never_removes_an_entry_that_is_not_a_socket() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("rpc.sock");
        std::fs::write(&path, "not a socket").expect("write");
        let error = prepare(&path).await.expect_err("regular file");
        assert!(error.to_string().contains("non-socket"));
        assert!(path.exists());
    }

    #[tokio::test]
    async fn never_removes_a_listener_that_bound_the_path_after_the_stale_probe() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("rpc.sock");
        stale_entry(&path);
        let rebound = std::sync::Mutex::new(None);
        let error = prepare_socket_path_with(
            path.to_str().expect("utf8"),
            async |socket: String| {
                crate::socket_ownership::socket_entry_listener_state(
                    &socket,
                    "linux",
                    crate::socket_ownership::lsof_socket_holders,
                )
                .await
            },
            async || {
                std::fs::remove_file(&path).expect("unlink");
                *rebound.lock().expect("lock") =
                    Some(std::os::unix::net::UnixListener::bind(&path).expect("rebind"));
            },
        )
        .await
        .expect_err("changed");
        assert!(
            error
                .to_string()
                .contains("the entry changed after it was probed")
        );
        assert!(tokio::net::UnixStream::connect(&path).await.is_ok());
    }

    #[tokio::test]
    async fn never_removes_a_different_dead_entry_that_replaced_the_probed_one() {
        use crate::socket_ownership::ListenerVerdict;
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("rpc.sock");
        stale_entry(&path);
        let error = prepare_socket_path_with(
            path.to_str().expect("utf8"),
            async |_: String| pinned(ListenerVerdict::Dead),
            async || {
                std::fs::remove_file(&path).expect("unlink");
                stale_entry(&path);
            },
        )
        .await
        .expect_err("changed");
        assert!(
            error
                .to_string()
                .contains("the entry changed after it was probed")
        );
        assert!(path.symlink_metadata().is_ok());
    }

    #[tokio::test]
    async fn treats_an_entry_another_process_removed_after_the_probe_as_done() {
        use crate::socket_ownership::ListenerVerdict;
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("rpc.sock");
        stale_entry(&path);
        prepare_socket_path_with(
            path.to_str().expect("utf8"),
            async |_: String| pinned(ListenerVerdict::Dead),
            async || std::fs::remove_file(&path).expect("unlink"),
        )
        .await
        .expect("vanished");
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn refuses_a_path_the_kernel_would_truncate_and_listens_privately() {
        use std::os::unix::fs::PermissionsExt;
        let long = format!("/tmp/{}", "x".repeat(120));
        let error = prepare_socket_path(&long).await.expect_err("too long");
        assert!(error.to_string().contains("-byte limit"));
        let error = prepare_socket_path("\0name").await.expect_err("abstract");
        assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("rpc.sock");
        let _listener =
            crate::host_socket_bind::listen_owned(path.to_str().expect("utf8")).expect("listen");
        assert_eq!(
            std::fs::metadata(&path).expect("stat").permissions().mode() & 0o777,
            0o600
        );
    }

    #[tokio::test]
    async fn a_sealed_host_is_ready_and_a_wrong_key_is_unproven() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("host.sock");
        let listener = tokio::net::UnixListener::bind(&path).expect("bind");
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let Ok(stream) = crate::internal_channel::accept_internal_connection(
                        socket,
                        &KEY,
                        Map::new(),
                    )
                    .await
                    else {
                        return;
                    };
                    let (read, mut write) = tokio::io::split(stream);
                    let mut lines = tokio::io::BufReader::new(read).lines();
                    if let Ok(Some(_)) = lines.next_line().await {
                        let _ = write
                            .write_all(b"{\"id\":\"internal-ready\",\"type\":\"response\",\"success\":true,\"data\":{\"instanceId\":\"i\"}}\n")
                            .await;
                        let _ = write.flush().await;
                    }
                });
            }
        });
        assert_eq!(
            probe_internal_listener(&path, &KEY, 5000).await,
            ReadinessProbe::Ready(json!({"instanceId":"i"}))
        );
        assert_eq!(
            probe_internal_listener(&path, &[8; 32], 5000).await,
            ReadinessProbe::Unproven("host_identity_unproven")
        );
        assert_eq!(
            probe_internal_listener(&dir.path().join("absent"), &KEY, 5000).await,
            ReadinessProbe::Refused
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_child_that_accepts_and_never_answers_is_silent() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("host.sock");
        let listener = tokio::net::UnixListener::bind(&path).expect("bind");
        let held = tokio::spawn(async move { listener.accept().await.map(|(socket, _)| socket) });
        assert_eq!(
            probe_internal_listener(&path, &KEY, 1000).await,
            ReadinessProbe::Silent
        );
        drop(held);
    }

    #[tokio::test]
    async fn a_relay_cannot_inject_commands_after_authentication() {
        // senpi: a substituted socket relay cannot inject list_sessions after authentication; the hop is lost.
        let (client, host) = tokio::net::UnixStream::pair().expect("pair");
        let server = tokio::spawn(async move {
            crate::internal_channel::accept_internal_connection(host, &KEY, Map::new()).await
        });
        let client = connect_internal_connection(client, &KEY, Some(5000))
            .await
            .expect("client");
        let stream = server.await.expect("join").expect("server");
        let mut raw = client.into_inner_for_test();
        raw.write_all(b"{\"id\":\"forged\",\"type\":\"list_sessions\"}\n")
            .await
            .expect("inject");
        let mut lines = tokio::io::BufReader::new(stream).lines();
        assert!(lines.next_line().await.is_err());
    }
}
