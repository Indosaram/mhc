//! coding-agent/src/core/extensions/builtin/schedule/runner-lease.ts.
use super::{Result, ScheduleError, store::*};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, Weak},
    time::UNIX_EPOCH,
};

pub const RUNNER_HEARTBEAT_STALE_MS: u64 = 120_000;
pub const RUNNER_HEARTBEAT_INTERVAL_MS: u64 = 30_000;
pub const DEFAULT_MAX_DELIVERY_MS: u64 = 900_000;
const MOVE_LOCK_STALE_MS: u64 = 30_000;

#[async_trait::async_trait]
pub trait ProcessProbes: Sync {
    fn own_identity(&self) -> RunnerIdentity;
    fn boot_at_ms(&self) -> u64;
    fn now(&self) -> u64;
    fn pid_alive(&self, pid: u32) -> Result<bool>;
    fn delivery_group_alive(&self, pid: u32) -> Result<bool>;
    async fn process_start_ms(&self, pid: u32) -> Result<Option<u64>>;
    /// Names the running boot where the system has such a name (Linux `boot_id`).
    fn boot_id(&self) -> Option<String> {
        None
    }
}
pub(crate) const PROCESS_START_TOLERANCE_MS: u64 = 3_000;
pub(crate) const BOOT_INSTANT_TOLERANCE_MS: u64 = 120_000;

pub fn same_process_start(left: u64, right: u64) -> bool {
    left.abs_diff(right) <= PROCESS_START_TOLERANCE_MS
}

/// The boot a record was written in, or the one running now. The instant moves when the wall clock is
/// set; the id does not, but older records do not hold it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Boot<'a> {
    pub(crate) at_ms: u64,
    pub(crate) id: Option<&'a str>,
}
impl Boot<'_> {
    pub(crate) fn is_same(&self, other: &Boot<'_>) -> bool {
        match (self.id, other.id) {
            (Some(left), Some(right)) => left == right,
            _ => self.at_ms.abs_diff(other.at_ms) <= BOOT_INSTANT_TOLERANCE_MS,
        }
    }
}

/// Whether a recorded process start and the start read now belong to one process. The caller has
/// already found the pid alive. On Linux a start is the boot instant plus the time since boot, so both
/// move together when the clock is set; when the boot id proves that it is one boot, an equal distance
/// from boot to start is the same process too.
pub(crate) fn same_process(
    recorded: (Boot<'_>, u64),
    observed: (Boot<'_>, u64),
    start_tolerance_ms: u64,
) -> bool {
    let ((recorded_boot, recorded_start), (observed_boot, observed_start)) = (recorded, observed);
    if !recorded_boot.is_same(&observed_boot) {
        return false;
    }
    if recorded_start.abs_diff(observed_start) <= start_tolerance_ms {
        return true;
    }
    if recorded_boot.id.is_none() || observed_boot.id.is_none() {
        return false;
    }
    match (
        recorded_start.checked_sub(recorded_boot.at_ms),
        observed_start.checked_sub(observed_boot.at_ms),
    ) {
        (Some(recorded), Some(observed)) => same_process_start(recorded, observed),
        _ => false,
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveRunner {
    pub pid: u32,
    pub process_started_at_ms: u64,
    pub beat_at: u64,
    #[serde(default)]
    pub watch: bool,
    pub exec: Option<String>,
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Holder {
    pub(crate) pid: u32,
    pub(crate) boot_at_ms: u64,
    pub(crate) process_started_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) boot_id: Option<String>,
}
impl Holder {
    fn boot(&self) -> Boot<'_> {
        Boot {
            at_ms: self.boot_at_ms,
            id: self.boot_id.as_deref(),
        }
    }
}

pub(crate) fn native_identity() -> std::result::Result<(u64, u64), String> {
    static IDENTITY: OnceLock<std::result::Result<(u64, u64), String>> = OnceLock::new();
    IDENTITY
        .get_or_init(|| {
            #[cfg(target_os = "linux")]
            {
                let stat = fs::read_to_string("/proc/stat").map_err(|error| error.to_string())?;
                let boot = stat
                    .lines()
                    .find_map(|line| {
                        line.strip_prefix("btime ")
                            .and_then(|value| value.parse::<u64>().ok())
                    })
                    .and_then(|seconds| seconds.checked_mul(1000))
                    .ok_or("cannot read boot instant")?;
                let stat =
                    fs::read_to_string("/proc/self/stat").map_err(|error| error.to_string())?;
                let ticks = stat
                    .rsplit_once(") ")
                    .and_then(|(_, fields)| fields.split_whitespace().nth(19))
                    .and_then(|ticks| ticks.parse::<u64>().ok())
                    .ok_or("cannot read process start")?;
                let hz = nix::unistd::sysconf(nix::unistd::SysconfVar::CLK_TCK)
                    .map_err(|error| error.to_string())?
                    .and_then(|hz| u64::try_from(hz).ok())
                    .filter(|hz| *hz > 0)
                    .ok_or("cannot read clock ticks")?;
                let start = ticks
                    .checked_mul(1000)
                    .and_then(|ticks| boot.checked_add(ticks / hz))
                    .ok_or("process start overflow")?;
                Ok((boot, start / 1000 * 1000))
            }
            #[cfg(target_os = "macos")]
            {
                // Both instants are read in process: spawning /bin/ps (or /usr/sbin/sysctl) fails
                // with EPERM inside the macOS sandbox, and a cached failure here makes every session
                // write lose its hold. Second precision, matching the `ps -o lstart=` values older
                // binaries wrote.
                let boot = darwin_boot_at_ms()?;
                let pid = i32::try_from(std::process::id()).map_err(|error| error.to_string())?;
                let info = libproc::proc_pid::pidinfo::<libproc::bsd_info::BSDInfo>(pid, 0)?;
                let start = info
                    .pbi_start_tvsec
                    .checked_mul(1000)
                    .ok_or("cannot read process start")?;
                Ok((boot, start))
            }
            #[cfg(windows)]
            {
                // In process, never a `powershell`/WMI probe: that fork ran on every session open before the
                // first write and took up to a minute on a loaded machine. Boot is wall clock minus uptime
                // (`Boot::is_same` tolerates the jitter); start is this process's creation FILETIME.
                const FILETIME_UNIX_EPOCH_TICKS: u64 = 116_444_736_000_000_000;
                let now = u64::try_from(
                    std::time::SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_err(|error| error.to_string())?
                        .as_millis(),
                )
                .map_err(|error| error.to_string())?;
                let boot = now
                    .checked_sub(winsafe::GetTickCount64())
                    .ok_or("cannot read boot instant")?;
                let (created, _, _, _) = winsafe::HPROCESS::GetCurrentProcess()
                    .GetProcessTimes()
                    .map_err(|error| format!("process identity: {error}"))?;
                let ticks =
                    (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
                let start = ticks
                    .checked_sub(FILETIME_UNIX_EPOCH_TICKS)
                    .ok_or("invalid process start")?
                    / 10_000;
                Ok((boot, start / 1000 * 1000))
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
            {
                Err("session holder identity is unsupported on this platform".into())
            }
        })
        .clone()
}

/// darwin boot instant (ms, second precision) from `kern.boottime`, read in process without a
/// `sysctl` spawn so it also works inside the macOS sandbox.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn darwin_boot_at_ms() -> std::result::Result<u64, String> {
    let mut boot = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut size = std::mem::size_of::<libc::timeval>();
    // SAFETY: the name is a NUL-terminated literal, and `boot`/`size` are live locals describing
    // a buffer of exactly `size` bytes; no new value is written (null/0).
    let status = unsafe {
        libc::sysctlbyname(
            c"kern.boottime".as_ptr(),
            std::ptr::from_mut(&mut boot).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 {
        return Err(format!(
            "kern.boottime: {}",
            std::io::Error::last_os_error()
        ));
    }
    u64::try_from(boot.tv_sec)
        .ok()
        .filter(|seconds| *seconds > 0)
        .and_then(|seconds| seconds.checked_mul(1000))
        .ok_or_else(|| "cannot read boot instant".into())
}

#[derive(Debug)]
struct HolderRecord {
    path: PathBuf,
    mine: String,
}
fn holder_records() -> &'static Mutex<HashMap<PathBuf, Weak<HolderRecord>>> {
    static RECORDS: OnceLock<Mutex<HashMap<PathBuf, Weak<HolderRecord>>>> = OnceLock::new();
    RECORDS.get_or_init(|| Mutex::new(HashMap::new()))
}
impl Drop for HolderRecord {
    fn drop(&mut self) {
        let _records = holder_records()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let result = (|| -> Result<()> {
            if read_lease_text(&self.path)?.as_deref() == Some(self.mine.as_str()) {
                unlink_if_present(&self.path)?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            eprintln!(
                "cannot release session holder {}: {error}",
                self.path.display()
            );
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SessionHold {
    _record: Arc<HolderRecord>,
}

/// The host endpoint a holder record names (senpi `SessionHolderEndpoint`), so a foreign process can
/// tell which host generation holds the session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionHolderEndpoint {
    pub host_instance: Option<String>,
    pub host_socket: Option<String>,
    pub host_daemon_dir: Option<String>,
}

pub(crate) fn hold_session_file(
    session_file: &Path,
    session_id: &str,
    cwd: &str,
    expect_existing: bool,
) -> Result<SessionHold> {
    hold_session_file_with_endpoint(session_file, session_id, cwd, expect_existing, None)
}

pub(crate) fn hold_session_file_with_endpoint(
    session_file: &Path,
    session_id: &str,
    cwd: &str,
    expect_existing: bool,
    endpoint: Option<&SessionHolderEndpoint>,
) -> Result<SessionHold> {
    let (boot, start) = native_identity().map_err(ScheduleError::Invalid)?;
    let now = u64::try_from(
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| ScheduleError::Invalid(error.to_string()))?
            .as_millis(),
    )
    .map_err(|error| ScheduleError::Invalid(error.to_string()))?;
    hold_session_file_with_identity(
        session_file,
        session_id,
        cwd,
        expect_existing,
        Holder {
            pid: std::process::id(),
            boot_at_ms: boot,
            process_started_at_ms: start,
            boot_id: crate::kernel_process_identity::linux_boot_id(),
        },
        now,
        endpoint,
    )
}

fn hold_session_file_with_identity(
    session_file: &Path,
    session_id: &str,
    cwd: &str,
    expect_existing: bool,
    identity: Holder,
    now: u64,
    endpoint: Option<&SessionHolderEndpoint>,
) -> Result<SessionHold> {
    let directory = session_holders_dir(session_file, session_id)?;
    ensure_dir(&directory)?;
    let admission = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(directory.join("move-admission"))?;
    admit_holder(admission_lock(admission.try_lock_shared()))?;
    let path = directory.join(format!("{}.json", identity.pid));
    let mut records = holder_records()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    records.retain(|_, record| record.strong_count() > 0);
    let record = match records.get(&path).and_then(Weak::upgrade) {
        Some(record) => record,
        None => {
            ensure_dir(&directory)?;
            let mut record_json = serde_json::json!({"pid":identity.pid,"bootAtMs":identity.boot_at_ms,"processStartedAtMs":identity.process_started_at_ms,"cwd":cwd,"token":uuid::Uuid::new_v4().to_string()});
            if let Some(boot_id) = &identity.boot_id {
                record_json["bootId"] = boot_id.as_str().into();
            }
            if let (Some(endpoint), Some(object)) = (endpoint, record_json.as_object_mut()) {
                for (key, value) in [
                    ("host_instance", &endpoint.host_instance),
                    ("host_socket", &endpoint.host_socket),
                    ("host_daemon_dir", &endpoint.host_daemon_dir),
                ] {
                    if let Some(value) = value {
                        object.insert(key.to_owned(), serde_json::Value::String(value.clone()));
                    }
                }
            }
            let mine = serde_json::to_string(&record_json)?;
            if let Err(err) = write_atomic(&path, &mine) {
                match err {
                    crate::schedule::ScheduleError::Io(io_err)
                        if io_err.kind() == std::io::ErrorKind::NotFound =>
                    {
                        // Concurrent move removed the emptied holder dir right before publish (senpi#5618).
                        ensure_dir(&directory)?;
                        write_atomic(&path, &mine)?;
                    }
                    other => return Err(other),
                }
            }
            let record = Arc::new(HolderRecord {
                path: path.clone(),
                mine,
            });
            records.insert(path, Arc::downgrade(&record));
            record
        }
    };
    drop(records);
    let hold = SessionHold { _record: record };
    if let Some(raw) = read_lease_text(&directory.join("move.lock"))? {
        let age = lock_age(&directory.join("move.lock"), now)?;
        if age <= MOVE_LOCK_STALE_MS {
            let pid = serde_json::from_str::<serde_json::Value>(&raw)
                .ok()
                .and_then(|value| value["pid"].as_u64())
                .and_then(|pid| u32::try_from(pid).ok());
            if pid.is_none_or(native_pid_alive) {
                return Err(ScheduleError::Invalid("session is being moved".into()));
            }
        }
    }
    if expect_existing && !session_file.try_exists()? {
        return Err(ScheduleError::Invalid(format!(
            "session file was moved: {}",
            session_file.display()
        )));
    }
    Ok(hold)
}

/// Whether `pid` may still own what it recorded: only a proven exit says no.
pub fn native_pid_alive(pid: u32) -> bool {
    may_be_alive(&maho_support::process_probe::probe(pid))
}
pub fn may_be_alive(probed: &maho_support::process_probe::ProcessProbe) -> bool {
    *probed != maho_support::process_probe::ProcessProbe::Dead
}

/// The answer to a non-blocking request for a session's move-admission lock.
pub(crate) enum AdmissionLock {
    Taken,
    /// Another process holds the lock in the other mode.
    Busy,
    /// The file system cannot lock at all, for example NFS without a lock daemon.
    Unsupported(std::io::Error),
}
pub(crate) fn admission_lock(result: std::result::Result<(), fs::TryLockError>) -> AdmissionLock {
    match result {
        Ok(()) => AdmissionLock::Taken,
        Err(fs::TryLockError::WouldBlock) => AdmissionLock::Busy,
        Err(fs::TryLockError::Error(error)) => AdmissionLock::Unsupported(error),
    }
}
/// A session on a drive that cannot lock still opens: a mover refuses such a drive, and the caller
/// checks the move marker next.
fn admit_holder(lock: AdmissionLock) -> Result<()> {
    static LOGGED: std::sync::Once = std::sync::Once::new();
    match lock {
        AdmissionLock::Taken => Ok(()),
        AdmissionLock::Busy => Err(ScheduleError::Invalid("session is being moved".into())),
        AdmissionLock::Unsupported(error) => {
            LOGGED.call_once(|| {
                crate::hidden_stdout_log::append_debug_note(&format!(
                    "session move lock is not available on this drive: {error}"
                ));
            });
            Ok(())
        }
    }
}

pub(crate) fn session_holders_dir(session_file: &Path, session_id: &str) -> Result<PathBuf> {
    let resolved = super::moved_paths::resolve(&session_file.to_string_lossy());
    let parent = Path::new(&resolved)
        .parent()
        .ok_or_else(|| ScheduleError::Invalid("session file has no parent".into()))?;
    Ok(parent
        .join("session-holders")
        .join(encode_session_id(session_id)))
}
pub(crate) enum LockState {
    Free,
    /// `unproven`: the holder pid is alive but its start time could not be read, so a caller with
    /// positive evidence that the holder's host generation ended may still reclaim it.
    Held(Option<Holder>, bool),
    Stale(String),
}
pub fn read_lease_text(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}
fn temp_path(path: &Path, extension: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(
        ".{}.{}.{}",
        std::process::id(),
        uuid::Uuid::new_v4(),
        extension
    ));
    PathBuf::from(name)
}
fn publish_exclusive(path: &Path, text: &str) -> Result<()> {
    let temp = temp_path(path, "tmp");
    let result = (|| -> Result<()> {
        private_file(&temp)?.write_all(text.as_bytes())?;
        match fs::hard_link(&temp, path) {
            Ok(()) => Ok(()),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                private_file(path)?.write_all(text.as_bytes())?;
                Ok(())
            }
            Err(error) => Err(error.into()),
        }
    })();
    unlink_if_present(&temp)?;
    result
}
fn lock_age(path: &Path, now: u64) -> Result<u64> {
    match fs::metadata(path) {
        Ok(info) => {
            let modified = info
                .modified()?
                .duration_since(UNIX_EPOCH)
                .map_err(|error| ScheduleError::Invalid(error.to_string()))?;
            let ms = u64::try_from(modified.as_millis())
                .map_err(|error| ScheduleError::Invalid(error.to_string()))?;
            Ok(now.saturating_sub(ms))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error.into()),
    }
}
pub(crate) async fn reclaim_lock_state(
    path: &Path,
    probes: &dyn ProcessProbes,
) -> Result<LockState> {
    let Some(raw) = read_lease_text(path)? else {
        return Ok(LockState::Free);
    };
    let holder: Holder = match serde_json::from_str(&raw) {
        Ok(holder) => holder,
        Err(_) => {
            return Ok(if lock_age(path, probes.now())? > 30_000 {
                LockState::Stale(raw)
            } else {
                LockState::Held(None, false)
            });
        }
    };
    let boot_id = probes.boot_id();
    let boot = Boot {
        at_ms: probes.boot_at_ms(),
        id: boot_id.as_deref(),
    };
    if !holder.boot().is_same(&boot) {
        return Ok(LockState::Stale(raw));
    }
    let is_holder = |start: u64| {
        same_process(
            (holder.boot(), holder.process_started_at_ms),
            (boot, start),
            PROCESS_START_TOLERANCE_MS,
        )
    };
    let own = probes.own_identity();
    if holder.pid == own.pid {
        return Ok(if is_holder(own.process_started_at_ms) {
            LockState::Held(Some(holder), false)
        } else {
            LockState::Stale(raw)
        });
    }
    if !probes.pid_alive(holder.pid)? {
        return Ok(LockState::Stale(raw));
    }
    match probes.process_start_ms(holder.pid).await? {
        Some(observed) if !is_holder(observed) => Ok(LockState::Stale(raw)),
        None => Ok(LockState::Held(Some(holder), true)),
        Some(_) => Ok(LockState::Held(Some(holder), false)),
    }
}
pub(crate) fn break_stale_lock(path: &Path, inspected: &str) -> Result<()> {
    let aside = temp_path(path, "broken");
    match fs::rename(path, &aside) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    let moved = fs::read_to_string(&aside)?;
    if moved != inspected {
        match publish_exclusive(path, &moved) {
            Ok(()) => {}
            Err(ScheduleError::Io(error)) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    unlink_if_present(&aside)
}
pub fn write_runner_lease(
    dir: &Path,
    probes: &dyn ProcessProbes,
    started_at: u64,
    watch: bool,
    exec: Option<&str>,
) -> Result<()> {
    ensure_dir(&runners_dir(dir))?;
    let owner = probes.own_identity();
    let mut value = serde_json::json!({"pid":owner.pid,"processStartedAtMs":owner.process_started_at_ms,
        "bootAtMs":probes.boot_at_ms(),"beatAt":probes.now(),"startedAt":started_at,"watch":watch,"exec":exec});
    if let Some(boot_id) = probes.boot_id() {
        value["bootId"] = boot_id.into();
    }
    write_atomic(
        &runners_dir(dir).join(format!("{}.json", owner.pid)),
        &serde_json::to_string(&value)?,
    )
}
pub fn remove_runner_lease(dir: &Path, owner: &RunnerIdentity) -> Result<()> {
    unlink_if_present(&runners_dir(dir).join(format!("{}.json", owner.pid)))
}
pub async fn live_runners(dir: &Path, probes: &dyn ProcessProbes) -> Result<Vec<LiveRunner>> {
    let mut runners = Vec::new();
    for name in names(&runners_dir(dir))? {
        if !name
            .strip_suffix(".json")
            .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()))
        {
            continue;
        }
        let path = runners_dir(dir).join(name);
        match reclaim_lock_state(&path, probes).await? {
            LockState::Stale(raw) => break_stale_lock(&path, &raw)?,
            LockState::Held(Some(holder), _) => {
                if let Some(raw) = read_lease_text(&path)?
                    && let Ok(mut runner) = serde_json::from_str::<LiveRunner>(&raw)
                {
                    runner.pid = holder.pid;
                    runner.process_started_at_ms = holder.process_started_at_ms;
                    runners.push(runner);
                }
            }
            LockState::Free | LockState::Held(None, _) => {}
        }
    }
    Ok(runners)
}
pub async fn is_watch_runner_available(dir: &Path, probes: &dyn ProcessProbes) -> Result<bool> {
    Ok(live_runners(dir, probes).await?.iter().any(|runner| {
        runner.watch && probes.now().saturating_sub(runner.beat_at) <= RUNNER_HEARTBEAT_STALE_MS
    }))
}
pub fn is_owner_among(owner: &RunnerIdentity, runners: &[LiveRunner]) -> bool {
    runners.iter().any(|runner| {
        runner.pid == owner.pid
            && same_process_start(runner.process_started_at_ms, owner.process_started_at_ms)
    })
}
pub fn encode_session_id(id: &str) -> String {
    let mut encoded = String::new();
    for byte in id.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}
pub enum SessionDeliveryLock {
    Acquired(DeliveryLock),
    Held { held_by_pid: Option<u32> },
}
pub struct DeliveryLock {
    path: PathBuf,
    mine: String,
    identity: serde_json::Value,
}
impl DeliveryLock {
    pub fn attach_delivery(&mut self, pid: u32, now: u64) -> Result<()> {
        if read_lease_text(&self.path)?.as_deref() != Some(&self.mine) {
            return Err(ScheduleError::Invalid(
                "session delivery lock was lost".into(),
            ));
        }
        let mut next = self.identity.clone();
        next["deliveryPid"] = pid.into();
        next["deliveryStartedAtMs"] = (now / 1000 * 1000).into();
        let next = serde_json::to_string(&next)?;
        write_atomic(&self.path, &next)?;
        self.mine = next;
        Ok(())
    }
    pub fn release(self) -> Result<()> {
        if read_lease_text(&self.path)?.as_deref() == Some(&self.mine) {
            unlink_if_present(&self.path)?;
        }
        Ok(())
    }
}
async fn orphaned_delivery(raw: &str, age: u64, probes: &dyn ProcessProbes) -> Result<Option<u32>> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Ok(None);
    };
    let Some(boot_at_ms) = value["bootAtMs"].as_u64() else {
        return Ok(None);
    };
    let recorded_boot = Boot {
        at_ms: boot_at_ms,
        id: value["bootId"].as_str(),
    };
    let boot_id = probes.boot_id();
    let boot = Boot {
        at_ms: probes.boot_at_ms(),
        id: boot_id.as_deref(),
    };
    if !recorded_boot.is_same(&boot) {
        return Ok(None);
    }
    let pid = value["deliveryPid"]
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok());
    let start = value["deliveryStartedAtMs"].as_u64();
    let (Some(pid), Some(start)) = (pid, start) else {
        return Ok(
            if value["gated"] == false
                && value["maxDeliveryMs"]
                    .as_u64()
                    .is_some_and(|max| age <= max)
            {
                value["pid"]
                    .as_u64()
                    .and_then(|pid| u32::try_from(pid).ok())
            } else {
                None
            },
        );
    };
    if !probes.delivery_group_alive(pid)? {
        return Ok(None);
    }
    if !probes.pid_alive(pid)? {
        return Ok(Some(pid));
    }
    Ok(probes
        .process_start_ms(pid)
        .await?
        .filter(|observed| {
            same_process(
                (recorded_boot, start),
                (boot, *observed),
                PROCESS_START_TOLERANCE_MS,
            )
        })
        .map(|_| pid))
}
pub async fn acquire_session_delivery_lock(
    dir: &Path,
    session_id: &str,
    probes: &dyn ProcessProbes,
    gated: bool,
    max_delivery_ms: u64,
) -> Result<SessionDeliveryLock> {
    let path = dir
        .join("sessions")
        .join(format!("{}.lock", encode_session_id(session_id)));
    let owner = probes.own_identity();
    let mut identity = serde_json::json!({"pid":owner.pid,"bootAtMs":probes.boot_at_ms(),
        "processStartedAtMs":owner.process_started_at_ms,"gated":gated,"maxDeliveryMs":max_delivery_ms});
    if let Some(boot_id) = probes.boot_id() {
        identity["bootId"] = boot_id.into();
    }
    let mine = serde_json::to_string(&identity)?;
    for _ in 0..3 {
        match publish_exclusive(&path, &mine) {
            Ok(()) => {
                return Ok(SessionDeliveryLock::Acquired(DeliveryLock {
                    path,
                    mine,
                    identity,
                }));
            }
            Err(ScheduleError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                ensure_dir(&dir.join("sessions"))?;
                continue;
            }
            Err(ScheduleError::Io(error)) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        match reclaim_lock_state(&path, probes).await? {
            LockState::Held(holder, _) => {
                return Ok(SessionDeliveryLock::Held {
                    held_by_pid: holder.map(|holder| holder.pid),
                });
            }
            LockState::Stale(raw) => {
                if let Some(pid) =
                    orphaned_delivery(&raw, lock_age(&path, probes.now())?, probes).await?
                {
                    return Ok(SessionDeliveryLock::Held {
                        held_by_pid: Some(pid),
                    });
                }
                break_stale_lock(&path, &raw)?;
            }
            LockState::Free => {}
        }
    }
    Ok(SessionDeliveryLock::Held { held_by_pid: None })
}

pub async fn live_session_holder_pids(
    session_file: &Path,
    session_id: &str,
    probes: &dyn crate::session_holder_records::SessionHolderProbes,
) -> Result<Vec<u32>> {
    let holders =
        crate::session_holder_records::live_session_holders(session_file, session_id, probes)
            .await?;
    Ok(holders.into_iter().map(|holder| holder.pid).collect())
}

#[cfg(test)]
mod holder_tests {
    use super::*;

    struct Probes;
    #[async_trait::async_trait]
    impl ProcessProbes for Probes {
        fn own_identity(&self) -> RunnerIdentity {
            RunnerIdentity {
                pid: 101,
                process_started_at_ms: 1_000_000,
            }
        }
        fn boot_at_ms(&self) -> u64 {
            100_000
        }
        fn now(&self) -> u64 {
            2_000_000
        }
        fn pid_alive(&self, pid: u32) -> Result<bool> {
            Ok(pid == 101)
        }
        fn delivery_group_alive(&self, _: u32) -> Result<bool> {
            Ok(false)
        }
        async fn process_start_ms(&self, pid: u32) -> Result<Option<u64>> {
            Ok((pid == 101).then_some(1_000_000))
        }
    }
    impl crate::session_holder_records::SessionHolderProbes for Probes {}
    fn identity() -> Holder {
        Holder {
            pid: 101,
            boot_at_ms: 100_000,
            process_started_at_ms: 1_000_000,
            boot_id: None,
        }
    }

    const MINUTES_10: u64 = 600_000;

    fn boot(at_ms: u64, id: Option<&str>) -> Boot<'_> {
        Boot { at_ms, id }
    }
    fn same(recorded: (Boot<'_>, u64), observed: (Boot<'_>, u64)) -> bool {
        same_process(recorded, observed, PROCESS_START_TOLERANCE_MS)
    }

    #[test]
    fn a_clock_step_keeps_the_process_and_a_reused_pid_or_a_reboot_does_not() {
        let recorded = (boot(100_000, Some("a")), 1_000_000);
        let stepped = |id| boot(100_000 + MINUTES_10, id);
        // The clock was set: boot and start moved together.
        assert!(same(recorded, (stepped(Some("a")), 1_000_000 + MINUTES_10)));
        assert!(same(
            (stepped(Some("a")), 1_000_000 + MINUTES_10),
            (boot(100_000, Some("a")), 1_000_000 + 999)
        ));
        // Another process now has the pid, before and after a clock step.
        assert!(!same(recorded, (boot(100_000, Some("a")), 1_010_000)));
        assert!(!same(
            recorded,
            (stepped(Some("a")), 1_010_000 + MINUTES_10)
        ));
        // Another boot, even with the same instants or the same distance between them.
        assert!(!same(recorded, (boot(100_000, Some("b")), 1_000_000)));
        assert!(!same(
            recorded,
            (stepped(Some("b")), 1_000_000 + MINUTES_10)
        ));
        // A record without the id keeps the old rule.
        let old = (boot(100_000, None), 1_000_000);
        assert!(same(old, (boot(100_500, Some("a")), 1_000_500)));
        assert!(!same(old, (stepped(Some("a")), 1_000_000 + MINUTES_10)));
        // A start before the boot has no distance to compare.
        assert!(!same(
            (boot(100_000, Some("a")), 50_000),
            (stepped(Some("a")), 50_000 + MINUTES_10)
        ));
    }

    /// Another process that reads the holder record of pid 101 after the clock was set.
    struct SteppedProbes {
        alive: bool,
        start: Option<u64>,
        boot_id: &'static str,
    }
    #[async_trait::async_trait]
    impl ProcessProbes for SteppedProbes {
        fn own_identity(&self) -> RunnerIdentity {
            RunnerIdentity {
                pid: 202,
                process_started_at_ms: 5_000_000,
            }
        }
        fn boot_at_ms(&self) -> u64 {
            100_000 + MINUTES_10
        }
        fn now(&self) -> u64 {
            2_000_000
        }
        fn pid_alive(&self, _: u32) -> Result<bool> {
            Ok(self.alive)
        }
        fn delivery_group_alive(&self, _: u32) -> Result<bool> {
            Ok(false)
        }
        async fn process_start_ms(&self, _: u32) -> Result<Option<u64>> {
            Ok(self.start)
        }
        fn boot_id(&self) -> Option<String> {
            Some(self.boot_id.to_owned())
        }
    }
    impl crate::session_holder_records::SessionHolderProbes for SteppedProbes {}

    #[tokio::test]
    async fn a_holder_survives_a_clock_step_until_its_process_ends() -> Result<()> {
        let moved = Some(1_000_000 + MINUTES_10);
        for (alive, start, boot_id, expected) in [
            (true, moved, "a", vec![101]),
            // Unknown holder state keeps the lock.
            (true, None, "a", vec![101]),
            (true, Some(1_010_000 + MINUTES_10), "a", vec![]),
            (true, moved, "b", vec![]),
            (false, moved, "a", vec![]),
        ] {
            let dir = tempfile::tempdir()?;
            let file = dir.path().join("session.jsonl");
            let identity = Holder {
                boot_id: Some("a".to_owned()),
                ..identity()
            };
            let _hold =
                hold_session_file_with_identity(&file, "s", "/work", false, identity, 0, None)?;
            let probes = SteppedProbes {
                alive,
                start,
                boot_id,
            };
            assert_eq!(
                live_session_holder_pids(&file, "s", &probes).await?,
                expected,
                "alive {alive}, start {start:?}, boot {boot_id}"
            );
        }
        Ok(())
    }

    #[test]
    fn only_a_proven_exit_ends_a_lease() {
        use maho_support::process_probe::ProcessProbe;
        assert!(may_be_alive(&ProcessProbe::Unknown));
        assert!(may_be_alive(&ProcessProbe::Alive {
            start: None,
            started_ms: None,
        }));
        assert!(!may_be_alive(&ProcessProbe::Dead));
    }

    #[test]
    fn a_drive_without_locks_admits_a_holder_and_contention_does_not() {
        // ENOLCK and ENOTSUP on Linux, and ENOTSUP on macOS.
        for code in [37, 95, 45] {
            let error = std::io::Error::from_raw_os_error(code);
            let lock = admission_lock(Err(fs::TryLockError::Error(error)));
            assert!(
                matches!(&lock, AdmissionLock::Unsupported(error) if error.raw_os_error() == Some(code))
            );
            assert!(admit_holder(lock).is_ok());
        }
        assert!(admit_holder(admission_lock(Ok(()))).is_ok());
        let busy = admit_holder(admission_lock(Err(fs::TryLockError::WouldBlock)));
        assert_eq!(
            busy.expect_err("busy").to_string(),
            "session is being moved"
        );
    }

    #[tokio::test]
    async fn holder_remains_until_last_same_process_owner_releases() -> Result<()> {
        // Given
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("session.jsonl");
        let first =
            hold_session_file_with_identity(&file, "session", "/work", false, identity(), 0, None)?;
        let second =
            hold_session_file_with_identity(&file, "session", "/work", false, identity(), 0, None)?;
        // When
        drop(first);
        // Then
        assert_eq!(
            live_session_holder_pids(&file, "session", &Probes).await?,
            vec![101]
        );
        drop(second);
        assert!(
            live_session_holder_pids(&file, "session", &Probes)
                .await?
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn missing_existing_session_releases_failed_open_holder() -> Result<()> {
        // Given
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("missing.jsonl");
        // When
        let result =
            hold_session_file_with_identity(&file, "session", "/work", true, identity(), 0, None);
        // Then
        assert!(result.is_err());
        assert!(
            !session_holders_dir(&file, "session")?
                .join("101.json")
                .exists()
        );
        Ok(())
    }

    #[test]
    fn active_move_lock_prevents_holder_admission() -> Result<()> {
        // Given
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("session.jsonl");
        let holders = session_holders_dir(&file, "session")?;
        ensure_dir(&holders)?;
        write_atomic(
            &holders.join("move.lock"),
            &serde_json::json!({"pid": std::process::id()}).to_string(),
        )?;
        // When
        let result =
            hold_session_file_with_identity(&file, "session", "/work", false, identity(), 0, None);
        // Then
        assert!(result.is_err());
        assert!(!holders.join("101.json").try_exists()?);
        Ok(())
    }

    #[test]
    fn stale_move_lock_does_not_block_holder_admission() -> Result<()> {
        // Given: a move.lock written by a mover whose pid is still absent-or-alive, but the lock
        // itself is older than MOVE_LOCK_STALE_MS (crashed mover never cleaned it up).
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("session.jsonl");
        let holders = session_holders_dir(&file, "session")?;
        ensure_dir(&holders)?;
        write_atomic(
            &holders.join("move.lock"),
            &serde_json::json!({"pid": std::process::id()}).to_string(),
        )?;
        // When: admission runs with `now` far enough past the lock's mtime to exceed the staleness
        // window, driving the clock through the same `now` seam production uses (`probes.now()`)
        // instead of sleeping past the real 30s threshold.
        let result = hold_session_file_with_identity(
            &file,
            "session",
            "/work",
            false,
            identity(),
            u64::MAX,
            None,
        );
        // Then: the stale lock no longer blocks admission.
        assert!(result.is_ok());
        assert!(holders.join("101.json").try_exists()?);
        Ok(())
    }

    /// A holder whose pid is alive but whose start time cannot be compared (`process_start_ms` is
    /// unknown): the lease stands unless `holder_ended` has positive evidence the generation ended.
    struct UnprovableProbes {
        ended: bool,
    }
    #[async_trait::async_trait]
    impl ProcessProbes for UnprovableProbes {
        fn own_identity(&self) -> RunnerIdentity {
            RunnerIdentity {
                pid: 202,
                process_started_at_ms: 5_000_000,
            }
        }
        fn boot_at_ms(&self) -> u64 {
            100_000
        }
        fn now(&self) -> u64 {
            2_000_000
        }
        fn pid_alive(&self, pid: u32) -> Result<bool> {
            Ok(pid == 101)
        }
        fn delivery_group_alive(&self, _: u32) -> Result<bool> {
            Ok(false)
        }
        async fn process_start_ms(&self, _: u32) -> Result<Option<u64>> {
            Ok(None)
        }
    }
    #[async_trait::async_trait]
    impl crate::session_holder_records::SessionHolderProbes for UnprovableProbes {
        async fn holder_ended(
            &self,
            _generation: &crate::session_holder_records::HolderGeneration,
        ) -> bool {
            self.ended
        }
    }

    #[tokio::test]
    async fn unprovable_lease_with_ended_generation_is_reclaimed() -> Result<()> {
        // Given: a holder lease whose process cannot be proven alive (pid alive, start time unknown).
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("session.jsonl");
        let _hold =
            hold_session_file_with_identity(&file, "session", "/work", false, identity(), 0, None)?;
        // When the probe has no evidence the holder's generation ended, the lease stands.
        assert_eq!(
            live_session_holder_pids(&file, "session", &UnprovableProbes { ended: false }).await?,
            vec![101]
        );
        // When the probe proves the holder's generation ended, the lease is reclaimed.
        assert!(
            live_session_holder_pids(&file, "session", &UnprovableProbes { ended: true })
                .await?
                .is_empty()
        );
        Ok(())
    }

    /// The macOS identity is read in process (libproc + sysctl), so it must succeed and agree with
    /// the wall clock: boot before start, start no later than now and within this test's lifetime.
    #[cfg(target_os = "macos")]
    #[test]
    fn darwin_native_identity_is_read_in_process() -> std::result::Result<(), String> {
        let now = u64::try_from(
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|error| error.to_string())?
                .as_millis(),
        )
        .map_err(|error| error.to_string())?;
        let (boot, start) = native_identity()?;
        assert_eq!(boot, darwin_boot_at_ms()?);
        assert!(boot > 0 && boot <= start, "boot {boot} start {start}");
        assert!(start <= now + 1_000, "start {start} now {now}");
        assert!(
            now - start < 3_600_000,
            "start {start} is not this test process (now {now})"
        );
        assert_eq!(start % 1000, 0);
        Ok(())
    }
}
