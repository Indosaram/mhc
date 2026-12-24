//! `host gc`: reclaims the endpoint directories of hosts that are PROVABLY gone, and nothing else (senpi `host-gc.ts`).
//!
//! An endpoint is removed only on three-part evidence evaluated inside its ensure lock: no generation pidfile
//! names a live process, no session-path claim has a live owner, and the socket (and every `.next-*` successor
//! bind) refuses the connection or does not exist. Anything else is kept with the reason. On Windows the socket is a
//! named pipe whose name includes the endpoint's secret: without a readable secret nothing proves the pipe silent and
//! the endpoint is kept as `credential_unavailable`.
//!
//! An endpoint has one directory, but an earlier build named one after the spelling of the socket. Once the endpoint
//! is recorded in the other directory, a directory without a live generation or claim is `superseded`: it goes alone,
//! and the socket and its secret stay with the endpoint.
//!
//! `stale_engine` adds the one case where gc ends a RUNNING host (senpi #3268): an endpoint kept as
//! `live_generation` or `reachable` is judged by `host_stale_engine` inside the same lock, and a stale
//! older-engine host is stopped through `stop_host_with` and reported under `stopped`. Its directory is
//! collected by a later run, once the three-part evidence holds. Without the option nothing running is
//! ever judged, and a judged host that is not stale is kept with the `stale_*` reason that saved it.
use crate::host_endpoints::{EndpointKind, any_generation_live, list_host_endpoints};
use crate::host_stale_engine::{
    StaleEngineKeep, StaleEngineOptions, StaleEngineVerdict, judge_stale_engine,
};
use maho_core::engine_build_identity::{EngineBuildIdentity, engine_build_identity};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The budget a concurrent ensure's critical section gets before gc reports `locked`.
pub const GC_LOCK_WAIT_MS: u64 = 2_000;
/// A connect that neither succeeds nor fails within this budget counts as an answer.
pub const SOCKET_PROBE_TIMEOUT_MS: u64 = 2_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostGcEntry {
    pub socket: Option<String>,
    pub dir: PathBuf,
    pub reason: String,
    pub skipped: Vec<PathBuf>,
    pub error: Option<String>,
}
/// A running stale older-engine host this run stopped (`reason: "stale_old_engine"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostGcStopped {
    pub entry: HostGcEntry,
    pub pid: u32,
}
#[derive(Debug, Default, PartialEq, Eq)]
pub struct HostGcResult {
    pub removed: Vec<HostGcEntry>,
    /// Non-empty only when a run stopped a stale older-engine host (`stale_engine`).
    pub stopped: Vec<HostGcStopped>,
    pub kept: Vec<HostGcEntry>,
}
impl HostGcResult {
    /// The wire body: `{removed:[..],kept:[..]}` plus `stopped:[..]` only when a host was stopped; `skipped` only on
    /// a removal that left a directory, `error` only on `failed`.
    pub fn to_value(&self) -> serde_json::Value {
        let row = |entry: &HostGcEntry| {
            let mut value =
                serde_json::json!({"socket":entry.socket,"dir":entry.dir,"reason":entry.reason});
            if !entry.skipped.is_empty() {
                value["skipped"] = entry
                    .skipped
                    .iter()
                    .map(|path| serde_json::json!({"path":path,"type":"directory"}))
                    .collect();
            }
            if let Some(error) = &entry.error {
                value["error"] = error.clone().into();
            }
            value
        };
        let mut value = serde_json::json!({"removed":self.removed.iter().map(row).collect::<Vec<_>>(),"kept":self.kept.iter().map(row).collect::<Vec<_>>()});
        if !self.stopped.is_empty() {
            value["stopped"] = self
                .stopped
                .iter()
                .map(|stopped| {
                    let mut value = row(&stopped.entry);
                    value["pid"] = stopped.pid.into();
                    value
                })
                .collect();
        }
        value
    }
}
/// senpi `StaleEngineOptions`: whom a running host is judged against (this build when `client` is `None`), the
/// clock and the grace past the host's own idle window.
#[derive(Clone, Default)]
pub struct StaleEngineRequest {
    pub client: Option<EngineBuildIdentity>,
    pub now: Option<Arc<dyn Fn() -> f64 + Send + Sync>>,
    pub grace_ms: Option<f64>,
}
impl std::fmt::Debug for StaleEngineRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StaleEngineRequest")
            .field("client", &self.client)
            .field("now", &self.now.as_ref().map(|_| "<clock>"))
            .field("grace_ms", &self.grace_ms)
            .finish()
    }
}
impl StaleEngineRequest {
    /// `judgeStaleEngine(socket, agentDir, options.client ?? engineBuildIdentity(), options)`.
    pub async fn judge(&self, socket: &str, agent_dir: &Path) -> StaleEngineVerdict {
        let client = self
            .client
            .clone()
            .unwrap_or_else(|| engine_build_identity().clone());
        let now = self.now.clone().map(|now| {
            let boxed: Box<dyn Fn() -> f64 + Send + Sync> = Box::new(move || now());
            boxed
        });
        judge_stale_engine(
            socket,
            agent_dir,
            &client,
            StaleEngineOptions {
                now,
                grace_ms: self.grace_ms,
            },
        )
        .await
    }
}
/// The wire name of a keep reason (`stale_*`).
pub fn stale_keep_reason(keep: StaleEngineKeep) -> &'static str {
    match keep {
        StaleEngineKeep::StaleUnprovenOwner => "stale_unproven_owner",
        StaleEngineKeep::StaleUnreachable => "stale_unreachable",
        StaleEngineKeep::StaleNotOlder => "stale_not_older",
        StaleEngineKeep::StalePersistent => "stale_persistent",
        StaleEngineKeep::StaleSessions => "stale_sessions",
        StaleEngineKeep::StaleClaims => "stale_claims",
        StaleEngineKeep::StaleYoung => "stale_young",
        StaleEngineKeep::StaleClients => "stale_clients",
    }
}
#[derive(Debug, Default, Clone)]
pub struct HostGcOptions {
    /// Only endpoints of these kinds; every kind when `None`.
    pub kinds: Option<Vec<EndpointKind>>,
    /// Also stop running stale older-engine hosts; `Some(Default::default())` judges against this build.
    pub stale_engine: Option<StaleEngineRequest>,
}
/// One endpoint's verdict (senpi `gcEndpoint`'s outcome).
pub enum Judged {
    Removed {
        reason: &'static str,
        skipped: Vec<PathBuf>,
    },
    Kept(&'static str),
    Stopped {
        pid: u32,
    },
}
/// The stop's own reads, kept short so the endpoint's ensure lock is not held for their default budget each.
const STALE_STOP_TIMEOUT_MS: u64 = 2_000;

pub async fn gc_host_endpoints(agent_dir: &Path, options: &HostGcOptions) -> HostGcResult {
    // Dead launches' public key records go first (senpi `gcRpcPublicKeys`); a failure never blocks endpoint gc.
    #[cfg(unix)]
    {
        let dir = agent_dir.to_path_buf();
        let keys = tokio::task::spawn_blocking(move || {
            crate::rpc_public_key::gc_rpc_public_keys(&dir, Default::default())
        })
        .await;
        if let Ok(Err(error)) = keys {
            eprintln!("senpi rpc host gc: key records: {error}");
        }
    }
    let mut result = HostGcResult::default();
    let wanted = |kind: EndpointKind| {
        options
            .kinds
            .as_ref()
            .is_none_or(|kinds| kinds.contains(&kind))
    };
    if wanted(EndpointKind::RpcHost)
        && let Some(legacy) = legacy_flat_directory(agent_dir)
    {
        result.kept.push(HostGcEntry {
            socket: None,
            dir: legacy,
            reason: "legacy_layout".into(),
            skipped: Vec::new(),
            error: None,
        });
    }
    for endpoint in list_host_endpoints(agent_dir) {
        if !wanted(endpoint.endpoint_kind) {
            continue;
        }
        let entry = |reason: &str, skipped: Vec<PathBuf>, error: Option<String>| HostGcEntry {
            socket: endpoint.socket.clone(),
            dir: endpoint.dir.clone(),
            reason: reason.into(),
            skipped,
            error,
        };
        let Some(socket) = &endpoint.socket else {
            result
                .kept
                .push(entry("unknown_identity", Vec::new(), None));
            continue;
        };
        match gc_endpoint(socket, &endpoint.dir, options.stale_engine.as_ref()).await {
            Ok(Judged::Removed { reason, skipped }) => {
                result.removed.push(entry(reason, skipped, None))
            }
            Ok(Judged::Stopped { pid }) => result.stopped.push(HostGcStopped {
                entry: entry("stale_old_engine", Vec::new(), None),
                pid,
            }),
            Ok(Judged::Kept(reason)) => result.kept.push(entry(reason, Vec::new(), None)),
            Err(error) => result
                .kept
                .push(entry("failed", Vec::new(), Some(error.to_string()))),
        }
    }
    result
}
/// One endpoint, judged and removed exactly as a full run does.
pub async fn gc_endpoint(
    socket: &str,
    dir: &Path,
    stale_engine: Option<&StaleEngineRequest>,
) -> std::io::Result<Judged> {
    let paths = crate::host_daemon_paths::host_daemon_directory_paths(dir);
    let Ok(mut lock) =
        crate::host_ensure_lock::lock_host_directory(socket, &paths, GC_LOCK_WAIT_MS).await
    else {
        return Ok(Judged::Kept("locked"));
    };
    let judged = judge_and_remove(socket, dir, &paths, stale_engine).await;
    // `daemon.lock` lies in the directory, so there it is given back first; the shared lock is still held, so only an
    // earlier build can take the directory in between.
    #[cfg(windows)]
    if matches!(judged, Ok(Judged::Removed { .. })) {
        let _ = lock.release_daemon();
        if !remove_released_directory(&paths)? {
            return Ok(Judged::Kept("locked"));
        }
    }
    // A removal deletes the directory holding the lock file; a release failure matters only when the endpoint stays.
    let released = lock.release();
    match (&judged, released) {
        (Ok(Judged::Removed { .. }), _) => judged,
        (_, Err(error)) => Err(std::io::Error::other(error)),
        _ => judged,
    }
}
/// senpi `endpointInUse`: why an endpoint is still in use, or how its socket proved silent.
enum EndpointEvidence {
    InUse(&'static str),
    Silent(&'static str),
}
/// The part of the evidence that lies in the directory itself.
fn directory_in_use(paths: &crate::host_daemon_paths::HostDaemonPaths) -> Option<&'static str> {
    if any_generation_live(paths) {
        return Some("live_generation");
    }
    crate::host_reservations::read_session_path_claims(&paths.reservations_dir)
        .iter()
        .any(|claim| crate::host_reservations::claim_owner_is_live(&claim.owner))
        .then_some("live_claim")
}
/// Whether the endpoint is recorded in another directory now, so that this one is only a leftover of it.
fn is_superseded(socket: &str, paths: &crate::host_daemon_paths::HostDaemonPaths) -> bool {
    // `<agent dir>/rpc-host-daemon/<name>`.
    let Some(agent_dir) = paths.flat_dir.parent() else {
        return false;
    };
    let current = crate::host_daemon_paths::create_host_daemon_paths(socket, agent_dir);
    current.dir != paths.dir && current.endpoint_file.exists()
}
async fn endpoint_in_use(
    socket: &str,
    paths: &crate::host_daemon_paths::HostDaemonPaths,
) -> EndpointEvidence {
    if let Some(in_use) = directory_in_use(paths) {
        return EndpointEvidence::InUse(in_use);
    }
    let silence = match socket_silence(socket).await {
        Ok(silence) => silence,
        Err(in_use) => return EndpointEvidence::InUse(in_use),
    };
    for successor in socket_siblings(socket).into_iter().filter(|name| {
        name.starts_with(&format!("{}.next-", base_name(socket)))
            && !crate::socket_ownership::is_bind_scratch_name(name)
    }) {
        if let Err(in_use) = socket_silence(
            &Path::new(socket)
                .with_file_name(successor)
                .to_string_lossy(),
        )
        .await
        {
            return EndpointEvidence::InUse(in_use);
        }
    }
    EndpointEvidence::Silent(silence)
}
async fn judge_and_remove(
    socket: &str,
    dir: &Path,
    paths: &crate::host_daemon_paths::HostDaemonPaths,
    stale_engine: Option<&StaleEngineRequest>,
) -> std::io::Result<Judged> {
    if is_superseded(socket, paths) && directory_in_use(paths).is_none() {
        remove_endpoint_directory(dir)?;
        return Ok(Judged::Removed {
            reason: "superseded",
            skipped: Vec::new(),
        });
    }
    match endpoint_in_use(socket, paths).await {
        EndpointEvidence::InUse(in_use) => match stale_engine {
            Some(request) if in_use != "live_claim" && in_use != "credential_unavailable" => {
                stop_if_stale(socket, dir, in_use, request).await
            }
            _ => Ok(Judged::Kept(in_use)),
        },
        EndpointEvidence::Silent(silence) => {
            let skipped = remove_endpoint(socket, dir)?;
            Ok(Judged::Removed {
                reason: silence,
                skipped,
            })
        }
    }
}
/// senpi `stopIfStale`: a host that is no candidate at all (most run this very engine) keeps the evidence reason it
/// always had; a stale one is stopped through a stop that requires both reads to answer.
async fn stop_if_stale(
    socket: &str,
    dir: &Path,
    in_use: &'static str,
    request: &StaleEngineRequest,
) -> std::io::Result<Judged> {
    // `<agent dir>/rpc-host-daemon/<name>`.
    let agent_dir = dir.parent().and_then(Path::parent).unwrap_or(Path::new(""));
    match request.judge(socket, agent_dir).await {
        StaleEngineVerdict::Keep(
            StaleEngineKeep::StaleUnprovenOwner
            | StaleEngineKeep::StaleUnreachable
            | StaleEngineKeep::StaleNotOlder,
        ) => Ok(Judged::Kept(in_use)),
        StaleEngineVerdict::Keep(keep) => Ok(Judged::Kept(stale_keep_reason(keep))),
        StaleEngineVerdict::Stale { .. } => {
            let outcome = crate::host_stop::stop_host_with(crate::host_stop::StopHostOptions {
                socket: socket.into(),
                agent_dir: Some(agent_dir.into()),
                timeout_ms: Some(STALE_STOP_TIMEOUT_MS),
                require_answer: true,
                ..Default::default()
            })
            .await?;
            Ok(match outcome {
                crate::host_stop::StopHostOutcome::Stopped { pid } => Judged::Stopped { pid },
                crate::host_stop::StopHostOutcome::Refuse {
                    reason: "unknown_owner",
                } => Judged::Kept("stale_unproven_owner"),
                crate::host_stop::StopHostOutcome::Refuse { .. }
                | crate::host_stop::StopHostOutcome::Drain(_) => Judged::Kept("stale_sessions"),
            })
        }
    }
}
fn base_name(socket: &str) -> String {
    Path::new(socket)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}
/// Every entry beside `socket` that belongs to it: `<name>.next-*` successor binds, `<name>.shield-*`,
/// and `<name>.bind-*` scratch directories (`host-socket-bind.ts`).
pub fn socket_siblings(socket: &str) -> Vec<String> {
    let name = base_name(socket);
    let Some(parent) = Path::new(socket).parent() else {
        return Vec::new();
    };
    std::fs::read_dir(parent)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|entry| {
            entry.starts_with(&format!("{name}.next-"))
                || entry.starts_with(&format!("{name}.shield-"))
                || entry.starts_with(&format!(
                    "{name}{}",
                    crate::socket_ownership::BIND_SCRATCH_INFIX
                ))
        })
        .collect()
}
/// How the socket proved silent, or why it counts as in use: only a refused connect to a real socket entry and an
/// absent entry prove nobody listens; a connect that succeeds, times out or fails any other way is an answer.
#[cfg(unix)]
async fn socket_silence(socket: &str) -> Result<&'static str, &'static str> {
    use std::os::unix::fs::FileTypeExt;
    let attempt = tokio::time::timeout(
        std::time::Duration::from_millis(SOCKET_PROBE_TIMEOUT_MS),
        tokio::net::UnixStream::connect(socket),
    )
    .await;
    let silence = match attempt {
        Err(_) | Ok(Ok(_)) => None,
        Ok(Err(error)) => match error.kind() {
            std::io::ErrorKind::NotFound => Some("socket_absent"),
            std::io::ErrorKind::ConnectionRefused => match std::fs::symlink_metadata(socket) {
                Ok(metadata) if metadata.file_type().is_socket() => {
                    // macOS refuses a live listener's client too, when its backlog is full.
                    let state = crate::socket_ownership::socket_entry_listener_state(
                        socket,
                        std::env::consts::OS,
                        crate::socket_ownership::lsof_socket_holders,
                    )
                    .await;
                    (state.verdict != crate::socket_ownership::ListenerVerdict::Live)
                        .then_some("socket_refused")
                }
                Ok(_) => None,
                Err(error) => {
                    (error.kind() == std::io::ErrorKind::NotFound).then_some("socket_absent")
                }
            },
            _ => None,
        },
    };
    silence.ok_or("reachable")
}
/// The same evidence from the endpoint's named pipe. A live host may still serve a pipe whose secret file was lost, so
/// a name that cannot be derived proves nothing.
#[cfg(windows)]
async fn socket_silence(socket: &str) -> Result<&'static str, &'static str> {
    use crate::socket_transport::{
        read_socket_secret, resolve_socket_transport_address, socket_secret_path,
    };
    let address = socket_secret_path(socket)
        .ok()
        .and_then(|file| read_socket_secret(Path::new(&file)).ok())
        .and_then(|secret| resolve_socket_transport_address(socket, "win32", Some(&secret)).ok())
        .ok_or("credential_unavailable")?;
    let opened = tokio::net::windows::named_pipe::ClientOptions::new().open(address);
    pipe_silence(&opened.map(drop))
}
/// Only a pipe that does not exist proves nobody listens. A busy pipe has a server, and any other failure is unknown.
#[cfg(any(windows, test))]
fn pipe_silence(opened: &std::io::Result<()>) -> Result<&'static str, &'static str> {
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    match opened {
        Err(error) if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND) => Ok("socket_absent"),
        _ => Err("reachable"),
    }
}
/// A bind directory a crashed `listen` left: removed only while it holds nothing but that bind's socket.
fn reclaim_bind_dir(path: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(path) else {
        return false;
    };
    let mut names = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if name != crate::socket_ownership::BIND_SCRATCH_SOCKET {
            return false;
        }
        names.push(name);
    }
    if !names.is_empty() {
        let bound = path.join(crate::socket_ownership::BIND_SCRATCH_SOCKET);
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt;
            let Ok(meta) = std::fs::symlink_metadata(&bound) else {
                return false;
            };
            if !meta.file_type().is_socket() {
                return false;
            }
        }
        if std::fs::remove_file(&bound).is_err() {
            return false;
        }
    }
    std::fs::remove_dir(path).is_ok()
}

/// Siblings first (a directory is not a socket's leftover and stays, reported — except `.bind-*` holding only its own socket), then the socket, the endpoint directory LAST.
fn remove_endpoint(socket: &str, dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut skipped = Vec::new();
    let parent = Path::new(socket).parent().unwrap_or(Path::new(""));
    for sibling in socket_siblings(socket) {
        let path = parent.join(&sibling);
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() => {
                if !crate::socket_ownership::is_bind_scratch_name(&sibling)
                    || !reclaim_bind_dir(&path)
                {
                    skipped.push(path);
                }
            }
            Ok(_) => std::fs::remove_file(&path)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    remove_if_present(Path::new(socket))?;
    remove_endpoint_directory(dir)?;
    // The secret goes last: a directory that still names the socket without its secret would be kept as
    // `credential_unavailable` forever, while a secret left behind is reused by the next host.
    #[cfg(windows)]
    {
        let secret =
            crate::socket_transport::socket_secret_path(socket).map_err(std::io::Error::other)?;
        remove_if_present(Path::new(&secret))?;
    }
    Ok(skipped)
}
#[cfg(unix)]
fn remove_endpoint_directory(dir: &Path) -> std::io::Result<()> {
    std::fs::remove_dir_all(dir)
}
fn remove_if_present(file: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(file) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}
/// Windows does not delete the lock file while this run holds it open, so the lock file and the directory go after the
/// release ([`remove_released_directory`]). The first lock ever taken on the file also keeps SQLite's rollback journal
/// open beside it, which the release deletes. The state goes first: until the record naming the socket is gone, a removal
/// that failed part-way is finished by a later run.
#[cfg(windows)]
fn remove_endpoint_directory(dir: &Path) -> std::io::Result<()> {
    let paths = crate::host_daemon_paths::host_daemon_directory_paths(dir);
    let journal = paths.lock_file.with_extension("lock-journal");
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path == paths.lock_file || path == journal || path == paths.endpoint_file {
            continue;
        }
        if entry.file_type()?.is_dir() {
            std::fs::remove_dir_all(path)?;
        } else {
            std::fs::remove_file(path)?;
        }
    }
    remove_if_present(&paths.endpoint_file)
}
/// Removes the lock file and the directory [`remove_endpoint_directory`] emptied. `false` when another process took the
/// endpoint since the release: it has the lock file open, or already wrote its own state. Nothing of it is removed.
#[cfg(windows)]
fn remove_released_directory(
    paths: &crate::host_daemon_paths::HostDaemonPaths,
) -> std::io::Result<bool> {
    const ERROR_SHARING_VIOLATION: i32 = 32;
    match remove_if_present(&paths.lock_file) {
        Err(error) if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => return Ok(false),
        result => result?,
    }
    match std::fs::remove_dir(&paths.dir) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::DirectoryNotEmpty => Ok(false),
        Err(error) => Err(error),
    }
}
/// The flat daemon directory when it holds state but no layout-2 marker: a legacy host's, never touched.
fn legacy_flat_directory(agent_dir: &Path) -> Option<PathBuf> {
    let flat = agent_dir.join("rpc-host-daemon");
    let marker = crate::host_daemon_state::parse_json(
        crate::host_daemon_state::read_file_or_undefined(&flat.join("layout.json"))
            .ok()
            .flatten()
            .as_deref(),
    );
    if marker.and_then(|marker| marker.get("layout").and_then(serde_json::Value::as_u64))
        == Some(u64::from(crate::host_daemon_paths::HOST_DAEMON_LAYOUT))
    {
        return None;
    }
    flat.join("host.pid").exists().then_some(flat)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn endpoint(temp: &Path, socket: &str) -> crate::host_daemon_paths::HostDaemonPaths {
        let paths = crate::host_daemon_paths::create_host_daemon_paths(socket, temp);
        crate::host_daemon_paths::create_daemon_directories(&paths).expect("daemon directories");
        std::fs::write(
            &paths.endpoint_file,
            serde_json::json!({"socket":socket}).to_string(),
        )
        .expect("endpoint file");
        paths
    }
    #[test]
    fn only_a_missing_pipe_is_silent() {
        // ERROR_PIPE_BUSY, ERROR_ACCESS_DENIED, ERROR_PATH_NOT_FOUND, ERROR_SEM_TIMEOUT.
        for code in [231, 5, 3, 121] {
            let failed = Err(std::io::Error::from_raw_os_error(code));
            assert_eq!(pipe_silence(&failed), Err("reachable"), "{code}");
        }
        assert_eq!(pipe_silence(&Ok(())), Err("reachable"));
        // ERROR_FILE_NOT_FOUND.
        assert_eq!(
            pipe_silence(&Err(std::io::Error::from_raw_os_error(2))),
            Ok("socket_absent")
        );
    }
    /// The socket's secret file and its pipe name.
    #[cfg(windows)]
    fn pipe_of(socket: &str) -> (PathBuf, String) {
        use crate::socket_transport::{
            ensure_socket_secret, resolve_socket_transport_address, socket_secret_path,
        };
        let file = PathBuf::from(socket_secret_path(socket).expect("secret path"));
        let secret = ensure_socket_secret(&file).expect("secret");
        let address =
            resolve_socket_transport_address(socket, "win32", Some(&secret)).expect("pipe name");
        (file, address)
    }
    #[cfg(windows)]
    #[tokio::test]
    async fn a_served_pipe_keeps_its_endpoint_and_a_missing_one_removes_it_with_its_secret() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("h.sock").to_string_lossy().into_owned();
        let paths = endpoint(temp.path(), &socket);
        std::fs::write(paths.generations_dir.join("leftover"), "").unwrap();
        let (secret, address) = pipe_of(&socket);
        let listener = crate::host_lifecycle::win32_pipe::create_first_instance(&address).unwrap();
        // The first run opens the only instance, the second finds it busy.
        for _ in 0..2 {
            let result = gc_host_endpoints(temp.path(), &HostGcOptions::default()).await;
            assert!(result.removed.is_empty());
            assert_eq!(result.kept[0].reason, "reachable");
            assert!(paths.endpoint_file.exists() && secret.exists());
        }
        drop(listener);
        let result = gc_host_endpoints(temp.path(), &HostGcOptions::default()).await;
        assert_eq!(result.kept, vec![]);
        assert_eq!(result.removed[0].reason, "socket_absent");
        assert!(!paths.dir.exists() && !secret.exists());
    }
    #[cfg(windows)]
    #[tokio::test]
    async fn an_endpoint_without_its_secret_is_kept() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("h.sock").to_string_lossy().into_owned();
        let paths = endpoint(temp.path(), &socket);
        let result = gc_host_endpoints(temp.path(), &HostGcOptions::default()).await;
        assert!(result.removed.is_empty());
        assert_eq!(result.kept[0].reason, "credential_unavailable");
        assert!(paths.endpoint_file.exists());
    }
    /// A removal that stops at the secret has already taken every record of the endpoint, so nothing is left that a
    /// later run would keep as `credential_unavailable`; the socket's next host starts over.
    #[cfg(windows)]
    #[test]
    fn the_record_goes_before_the_secret() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("h.sock").to_string_lossy().into_owned();
        let paths = endpoint(temp.path(), &socket);
        std::fs::write(&paths.settings_file, "{}").unwrap();
        let secret = crate::socket_transport::socket_secret_path(&socket).unwrap();
        // A directory in the secret's place cannot be removed as a file.
        std::fs::create_dir(&secret).unwrap();
        assert!(remove_endpoint(&socket, &paths.dir).is_err());
        assert!(!paths.endpoint_file.exists() && !paths.settings_file.exists());
        assert_eq!(list_host_endpoints(temp.path())[0].socket, None);
    }
    #[cfg(windows)]
    #[tokio::test]
    async fn a_directory_taken_after_the_release_is_left_to_its_new_owner() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("h.sock").to_string_lossy().into_owned();
        let paths = endpoint(temp.path(), &socket);
        remove_endpoint_directory(&paths.dir).unwrap();
        let mut lock = crate::ownership_safe_lock::acquire_ownership_safe_lock(
            &paths.lock_file,
            Default::default(),
        )
        .await
        .unwrap();
        assert!(!remove_released_directory(&paths).unwrap());
        assert!(paths.lock_file.exists());
        std::fs::write(&paths.endpoint_file, "{}").unwrap();
        lock.release().unwrap();
        assert!(!remove_released_directory(&paths).unwrap());
        assert!(paths.endpoint_file.exists());
        std::fs::remove_file(&paths.endpoint_file).unwrap();
        assert!(remove_released_directory(&paths).unwrap());
        assert!(!paths.dir.exists());
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn a_silent_endpoint_with_no_live_generation_is_removed_directory_last() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("gone.sock").to_string_lossy().into_owned();
        let paths = endpoint(temp.path(), &socket);
        let result = gc_host_endpoints(temp.path(), &HostGcOptions::default()).await;
        assert_eq!(result.kept, vec![]);
        assert_eq!(result.removed.len(), 1);
        assert_eq!(result.removed[0].reason, "socket_absent");
        assert!(!paths.dir.exists());
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn a_listening_socket_keeps_its_endpoint_as_reachable() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("live.sock");
        let _listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let paths = endpoint(temp.path(), &socket.to_string_lossy());
        let result = gc_host_endpoints(temp.path(), &HostGcOptions::default()).await;
        assert!(result.removed.is_empty());
        assert_eq!(result.kept[0].reason, "reachable");
        assert!(paths.dir.exists());
    }
    /// macOS refuses a connect to a full backlog as if nobody listened; `listen_owned` keeps the name lsof reports.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_listener_with_a_full_backlog_keeps_its_endpoint() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("full.sock");
        let _listener = crate::host_socket_bind::listen_owned(socket.to_str().unwrap()).unwrap();
        let mut clients = Vec::new();
        let full = loop {
            assert!(clients.len() < 1024, "the backlog never filled");
            match tokio::net::UnixStream::connect(&socket).await {
                Ok(client) => clients.push(client),
                Err(error) => break error,
            }
        };
        assert_eq!(full.kind(), std::io::ErrorKind::ConnectionRefused);
        let paths = endpoint(temp.path(), &socket.to_string_lossy());
        let result = gc_host_endpoints(temp.path(), &HostGcOptions::default()).await;
        assert!(result.removed.is_empty());
        assert_eq!(result.kept[0].reason, "reachable");
        assert!(socket.exists() && paths.dir.exists());
    }
    #[tokio::test]
    async fn a_live_generation_is_kept_and_an_unnamed_directory_is_unknown_identity() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("busy.sock").to_string_lossy().into_owned();
        let paths = endpoint(temp.path(), &socket);
        let generation = crate::host_daemon_paths::generation_paths(&paths, "g");
        crate::host_daemon_paths::create_generation_directory(&generation).unwrap();
        std::fs::write(
            &generation.pid_file,
            serde_json::json!({"pid":std::process::id(),"processStartTime":null}).to_string(),
        )
        .unwrap();
        let unnamed = temp.path().join("rpc-host-daemon").join("0123456789abcdef");
        std::fs::create_dir_all(&unnamed).unwrap();
        let result = gc_host_endpoints(temp.path(), &HostGcOptions::default()).await;
        let reasons = result
            .kept
            .iter()
            .map(|entry| entry.reason.as_str())
            .collect::<Vec<_>>();
        assert!(
            reasons.contains(&"live_generation") && reasons.contains(&"unknown_identity"),
            "{reasons:?}"
        );
        assert!(unnamed.exists() && paths.dir.exists());
    }
    /// The directory an earlier build named by the spelling goes alone; the live host of the same socket keeps its
    /// directory and its socket.
    #[tokio::test]
    async fn a_superseded_directory_is_removed_without_touching_the_live_endpoint() {
        let temp = tempfile::tempdir().unwrap();
        let spelled = format!("{}/./h.sock", temp.path().display());
        let paths = endpoint(temp.path(), &spelled);
        let generation = crate::host_daemon_paths::generation_paths(&paths, "g");
        crate::host_daemon_paths::create_generation_directory(&generation).unwrap();
        std::fs::write(
            &generation.pid_file,
            serde_json::json!({"pid":std::process::id(),"processStartTime":null}).to_string(),
        )
        .unwrap();
        let socket = temp.path().join("h.sock");
        std::fs::write(&socket, "stands for the live socket").unwrap();
        let earlier = paths
            .flat_dir
            .join(crate::host_endpoint_names::directory_name_of(&spelled));
        std::fs::create_dir_all(earlier.join("generations")).unwrap();
        std::fs::write(
            earlier.join("endpoint.json"),
            serde_json::json!({"socket":spelled}).to_string(),
        )
        .unwrap();
        let result = gc_host_endpoints(temp.path(), &HostGcOptions::default()).await;
        assert_eq!(result.removed.len(), 1, "{result:?}");
        assert_eq!(result.removed[0].dir, earlier);
        assert_eq!(result.removed[0].reason, "superseded");
        assert_eq!(result.kept.len(), 1);
        assert_eq!(result.kept[0].reason, "live_generation");
        assert!(!earlier.exists());
        assert!(paths.endpoint_file.exists() && socket.exists());
    }
    #[tokio::test]
    async fn kinds_narrow_a_run_and_other_endpoints_are_not_judged() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("gone.sock").to_string_lossy().into_owned();
        let paths = endpoint(temp.path(), &socket);
        let result = gc_host_endpoints(
            temp.path(),
            &HostGcOptions {
                kinds: Some(vec![EndpointKind::Tui]),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(result, HostGcResult::default());
        assert!(paths.dir.exists());
    }

    /// A fake older-engine host: the listener is inherited by a `sleep` child that owns the registration, so
    /// the public-client count reads the child's descriptors (the listener alone) and a stop signals the child,
    /// never this test process. This process serves the socket.
    #[cfg(target_os = "linux")]
    struct FakeHost {
        child: std::process::Child,
        socket: String,
        paths: crate::host_daemon_paths::HostDaemonPaths,
    }
    #[cfg(target_os = "linux")]
    impl Drop for FakeHost {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
    #[cfg(target_os = "linux")]
    async fn fake_host(temp: &Path) -> FakeHost {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let socket = temp.join("h.sock").to_string_lossy().into_owned();
        let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind");
        rustix::io::fcntl_setfd(&listener, rustix::io::FdFlags::empty()).expect("inheritable");
        let child = std::process::Command::new("sleep")
            .arg("1000")
            .spawn()
            .expect("sleep");
        rustix::io::fcntl_setfd(&listener, rustix::io::FdFlags::CLOEXEC).expect("cloexec");
        listener.set_nonblocking(true).expect("nonblocking");
        let listener = tokio::net::UnixListener::from_std(listener).expect("tokio listener");
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut lines = tokio::io::BufReader::new(read).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let request: serde_json::Value = serde_json::from_str(&line).expect("json");
                        let data = match request["type"].as_str() {
                            Some("get_protocol_info") => {
                                serde_json::json!({"serverVersion":"old","capabilities":[],"instanceId":"g1","engineVersion":"2000.1.1","engineOrdinal":[2000,1,1,0,0]})
                            }
                            _ => serde_json::json!({"sessions":[]}),
                        };
                        let reply = serde_json::json!({"id":request["id"],"type":"response","success":true,"data":data});
                        if write
                            .write_all(format!("{reply}\n").as_bytes())
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                });
            }
        });
        let paths = endpoint(temp, &socket);
        crate::host_daemon_registration::write_host_registration(
            &paths,
            &crate::host_daemon_registration::HostRegistration {
                pid: child.id(),
                process_start_time: crate::host_reservations::read_process_start_time(child.id()),
                socket: socket.clone(),
                instance_id: "g1".into(),
                generation: 1.0,
                launch_profile_id: "profile".into(),
                build: None,
            },
        )
        .expect("registration");
        FakeHost {
            child,
            socket,
            paths,
        }
    }
    #[cfg(target_os = "linux")]
    fn judged_against(version: &str, grace_ms: f64) -> StaleEngineRequest {
        StaleEngineRequest {
            client: Some(
                maho_core::engine_build_identity::engine_build_identity_from(
                    &maho_core::engine_build_identity::EngineBuildInput {
                        version: version.into(),
                        ..Default::default()
                    },
                ),
            ),
            now: Some(Arc::new(|| 1.0e15)),
            grace_ms: Some(grace_ms),
        }
    }
    /// senpi #3268: an older-engine host with no session, reservation or client past its idle window is reported
    /// `stale_old_engine` by `status --all` and stopped by `gc`.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_stale_older_engine_host_is_reported_and_stopped() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut host = fake_host(temp.path()).await;
        let request = judged_against("2999.1.1", 0.0);
        let rows = crate::host_status_all::read_all_host_status_with(
            temp.path(),
            true,
            Some(2_000),
            &request,
        )
        .await
        .expect("status");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["alive"], true, "{}", rows[0]);
        assert_eq!(rows[0]["stale_old_engine"], true);
        let result = gc_host_endpoints(
            temp.path(),
            &HostGcOptions {
                stale_engine: Some(request),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(result.kept, vec![], "{:?}", result.kept);
        assert_eq!(result.stopped.len(), 1);
        assert_eq!(result.stopped[0].pid, host.child.id());
        assert_eq!(result.stopped[0].entry.reason, "stale_old_engine");
        assert_eq!(result.to_value()["stopped"][0]["pid"], host.child.id());
        let status = host.child.wait().expect("wait");
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(status.signal(), Some(libc::SIGTERM));
        assert!(
            host.paths.dir.exists(),
            "a stop never removes the directory"
        );
    }
    /// The same engine is no candidate (kept with its evidence reason); a host inside its idle window plus the
    /// grace is kept as `stale_young`; without the option nothing running is judged.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn hosts_that_are_not_stale_keep_their_reason() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut host = fake_host(temp.path()).await;
        for (request, reason) in [
            (judged_against("2000.1.1", 0.0), "live_generation"),
            (judged_against("2999.1.1", 1.0e16), "stale_young"),
        ] {
            let rows = crate::host_status_all::read_all_host_status_with(
                temp.path(),
                true,
                Some(2_000),
                &request,
            )
            .await
            .expect("status");
            assert_eq!(rows[0]["stale_old_engine"], false);
            let result = gc_host_endpoints(
                temp.path(),
                &HostGcOptions {
                    stale_engine: Some(request),
                    ..Default::default()
                },
            )
            .await;
            assert!(result.stopped.is_empty());
            assert_eq!(result.kept.len(), 1);
            assert_eq!(result.kept[0].reason, reason);
            assert!(result.to_value().get("stopped").is_none());
        }
        let plain = gc_host_endpoints(temp.path(), &HostGcOptions::default()).await;
        assert_eq!(plain.kept[0].reason, "live_generation");
        assert!(
            host.child.try_wait().expect("try_wait").is_none(),
            "the host still runs"
        );
        assert_eq!(host.socket, plain.kept[0].socket.clone().expect("socket"));
    }
}
