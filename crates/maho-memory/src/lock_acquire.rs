//! File-backed exclusive locks: acquiring, releasing only your own, and reclaiming dead owners.
//!
//! Behaviour spec: `docs/cleanroom/specs/memory-lock-acquire.md`.
//!
//! A lock file is the only thing stopping two processes from rewriting the same memory file. Its
//! two failure modes are asymmetric and both silent:
//!
//! - **Two owners at once** — a memory write is replaced by a concurrent one, with no error anywhere.
//! - **A dead owner that never yields** — every later writer waits forever on a lock nobody holds.
//!
//! So publication is atomic (`hard_link` of a fully written candidate, which fails with `AlreadyExists`
//! rather than overwriting), release checks the nonce, and reclamation needs positive proof the owner
//! is dead rather than merely old.
//!
//! The proof that works across containers and host names is the operating system's lock on
//! `<lock>.holder`: a holder keeps it for as long as it holds the lock, and the system drops it when
//! the process ends, however it ends.
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::host_identity::UNKNOWN_HOST;
use crate::lock_record::{LockRecord, parse_lock_record};

/// How long an unreadable/partial lock file is left alone before it may be reclaimed.
///
/// A file with no parseable record is normally a publisher mid-write — it created the file and has not
/// finished the body. Treating that as stale would delete a lock that is about to be held.
pub const INCOMPLETE_LOCK_GRACE_MS: u64 = 5_000;

/// Suffix of the empty file next to a lock file whose OS lock serialises its removals.
pub const REMOVAL_GUARD_SUFFIX: &str = ".removal";

/// Suffix of the empty file next to a lock file whose OS lock its holder keeps. The lock file itself
/// is never locked: a locked file cannot be read on Windows, and contenders must read the record.
/// Never remove this file: a process that locks a new one would not notice the holder of the old one.
pub const HOLDER_SUFFIX: &str = ".holder";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockContention {
    pub lock_path: PathBuf,
    /// The holder as recorded. `None` means the file exists but its record is unreadable.
    pub owner: Option<LockRecord>,
}

impl std::fmt::Display for LockContention {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "lock is held: {}", self.lock_path.display())?;
        match &self.owner {
            Some(owner) if owner.holder_lock != Some(true) && owner.hostname == UNKNOWN_HOST => {
                write!(
                    f,
                    " (by pid {} on a machine that did not record its name; if that process no \
                     longer runs on any machine that uses this folder, delete this file)",
                    owner.pid
                )
            }
            _ => Ok(()),
        }
    }
}

impl std::error::Error for LockContention {}

#[derive(Debug)]
pub enum AcquireError {
    Contention(Box<LockContention>),
    Io(io::Error),
}

impl std::fmt::Display for AcquireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Contention(error) => write!(f, "{error}"),
            Self::Io(error) => write!(f, "io error during lock acquisition: {error}"),
        }
    }
}

impl std::error::Error for AcquireError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Contention(error) => Some(error.as_ref()),
            Self::Io(error) => Some(error),
        }
    }
}

impl From<io::Error> for AcquireError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Whether `pid` is still alive, as far as this host can tell.
///
/// Injected rather than called directly so dead-owner reclamation is testable without spawning and
/// killing real processes.
pub trait Liveness {
    fn is_alive(&self, record: &LockRecord) -> bool;
}

/// Which process a stale-owner decision is being made on behalf of.
pub trait LocalHost {
    fn hostname(&self) -> String;
}

/// The three answers a stale-owner check can give. `Unknown` is not `Dead`: reclaiming a lock whose
/// owner might still be running destroys mutual exclusion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Freshness {
    Alive,
    ProvenDead,
    Unknown,
}

/// Whether somebody holds the OS lock on the `.holder` file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HolderLock {
    Free,
    Held,
    /// The file could not be opened, or its file system has no locks.
    Unknown,
}

/// Decide whether `owner` may be reclaimed.
///
/// An owner that recorded that it holds the `.holder` lock is judged by that lock alone, whatever its
/// host and pid say: containers have their own host names and count their pids from 1. For any other
/// owner, a lock held on another host is never reclaimed: this process cannot observe that host's
/// process table, so it cannot prove anything about the owner. That includes an owner whose host is
/// [`UNKNOWN_HOST`], unless this machine does not know its own name either. A record with no parseable
/// owner falls back to the file's age.
pub fn freshness(
    owner: Option<&LockRecord>,
    holder: HolderLock,
    liveness: Option<&dyn Liveness>,
    local: &dyn LocalHost,
    lock_age: Option<Duration>,
) -> Freshness {
    let Some(owner) = owner else {
        return match lock_age {
            Some(age) if age.as_millis() > u128::from(INCOMPLETE_LOCK_GRACE_MS) => {
                Freshness::ProvenDead
            }
            _ => Freshness::Unknown,
        };
    };
    if owner.holder_lock == Some(true) {
        return match holder {
            HolderLock::Free => Freshness::ProvenDead,
            HolderLock::Held => Freshness::Alive,
            HolderLock::Unknown => Freshness::Unknown,
        };
    }
    if owner.hostname != local.hostname() {
        return Freshness::Unknown;
    }
    match liveness {
        Some(probe) if probe.is_alive(owner) => Freshness::Alive,
        // Without a liveness probe the only honest answer about a parseable owner is "cannot tell".
        Some(_) => Freshness::ProvenDead,
        None => Freshness::Unknown,
    }
}

/// Serialize `record` into a candidate file and publish it with a hard link.
///
/// Returns `Ok(false)` when another owner published first. The candidate is always removed, including
/// on failure, so a failed acquire leaves no `*.candidate-*` debris for the next sweep to reason about.
pub fn publish(lock_path: &Path, record: &LockRecord, nonce: &str) -> io::Result<bool> {
    publish_with(lock_path, record, nonce, |candidate, lock| {
        std::fs::hard_link(candidate, lock)
    })
}

fn publish_with(
    lock_path: &Path,
    record: &LockRecord,
    nonce: &str,
    link: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<bool> {
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let base = lock_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "lock".to_owned());
    let candidate = lock_path.with_file_name(format!("{base}.candidate-{nonce}"));

    let written = write_new_record(&candidate, record);
    let linked = written.and_then(|()| match link(&candidate, lock_path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) if lacks_hard_links(&error) => create_in_place(lock_path, record, nonce),
        Err(error) => Err(error),
    });

    match std::fs::remove_file(&candidate) {
        // A published lock is held even if its candidate stays: an error would leave it to nobody.
        Err(error) if error.kind() != io::ErrorKind::NotFound && !matches!(linked, Ok(true)) => {
            Err(error)
        }
        _ => linked,
    }
}

/// Whether `error` says that the file system cannot make hard links, as FAT and exFAT. EPERM can also
/// be a refusal; the write that follows then fails with the real reason.
fn lacks_hard_links(error: &io::Error) -> bool {
    /// EPERM and ENOTSUP, which is not the EOPNOTSUPP that std knows.
    #[cfg(target_os = "macos")]
    const CODES: &[i32] = &[1, 45];
    /// ERROR_INVALID_FUNCTION and ERROR_NOT_SUPPORTED.
    #[cfg(windows)]
    const CODES: &[i32] = &[1, 50];
    /// EPERM.
    #[cfg(not(any(target_os = "macos", windows)))]
    const CODES: &[i32] = &[1];

    error.kind() == io::ErrorKind::Unsupported
        || error
            .raw_os_error()
            .is_some_and(|code| CODES.contains(&code))
}

/// Publish without a hard link: only one process can create the lock file. Until its record is
/// complete, contenders read an unparseable one, which [`INCOMPLETE_LOCK_GRACE_MS`] covers.
fn create_in_place(lock_path: &Path, record: &LockRecord, nonce: &str) -> io::Result<bool> {
    match write_new_record(lock_path, record) {
        // A write that took longer than the grace may have lost the file to another process.
        Ok(()) => holds_nonce(lock_path, nonce),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        // Windows answers this for a name whose file is deleted but still open somewhere.
        #[cfg(windows)]
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Ok(false),
        Err(error) => Err(error),
    }
}

/// Create `path` with the record as its content. A file that could not be completed is removed; one
/// that was already there is left alone.
fn write_new_record(path: &Path, record: &LockRecord) -> io::Result<()> {
    let json = serde_json::to_string(record)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    let written = file
        .write_all(format!("{json}\n").as_bytes())
        .and_then(|()| file.sync_all());
    drop(file);
    if written.is_err() {
        // The write error is the one to report. A file that stays is an unparseable record, which
        // is reclaimed by its age.
        let _ignored = std::fs::remove_file(path);
    }
    written
}

pub fn read_owner(lock_path: &Path) -> io::Result<Option<Option<LockRecord>>> {
    let raw = match std::fs::read_to_string(lock_path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        // Windows reports a file another process holds open this way. The lock exists; the record is
        // simply not readable right now.
        #[cfg(windows)]
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => return Ok(Some(None)),
        Err(error) => return Err(error),
    };
    Ok(Some(parse_lock_record(&raw)))
}

pub fn lock_age(lock_path: &Path, now: SystemTime) -> Option<Duration> {
    std::fs::metadata(lock_path)
        .ok()?
        .modified()
        .ok()
        .and_then(|modified| now.duration_since(modified).ok())
}

/// Hold the operating system's lock that serialises removals of `lock_path`, until dropped.
///
/// Reading a record and unlinking its path are two steps. Every remover takes this first, so the file
/// it unlinks is the one it read: a present lock file can only be replaced after somebody removes it.
fn lock_removal(lock_path: &Path) -> io::Result<File> {
    let guard = open_lock_handle(&beside(lock_path, REMOVAL_GUARD_SUFFIX))?;
    guard.lock()?;
    Ok(guard)
}

fn beside(lock_path: &Path, suffix: &str) -> PathBuf {
    let mut name = lock_path.file_name().unwrap_or_default().to_owned();
    name.push(suffix);
    lock_path.with_file_name(name)
}

/// The OS lock on the `.holder` file, until dropped.
#[derive(Debug)]
struct HolderFile(File);

impl Drop for HolderFile {
    fn drop(&mut self) {
        // Closing is not enough: a child process that is just being started shares the open file,
        // and with it the lock, until its own program runs.
        let _ignored = self.0.unlock();
    }
}

/// Take the `.holder` lock without waiting. The state is [`HolderLock::Free`] exactly when the lock
/// was taken.
fn take_holder_lock(lock_path: &Path) -> (HolderLock, Option<HolderFile>) {
    // Without this lock the record alone decides, as in versions that did not have it. If the
    // directory cannot be written at all, publishing says so.
    let Ok(file) = open_lock_handle(&beside(lock_path, HOLDER_SUFFIX)) else {
        return (HolderLock::Unknown, None);
    };
    match file.try_lock() {
        Ok(()) => (HolderLock::Free, Some(HolderFile(file))),
        Err(TryLockError::WouldBlock) => (HolderLock::Held, None),
        Err(TryLockError::Error(_)) => (HolderLock::Unknown, None),
    }
}

/// A present lock file: who recorded itself in it, and whether that owner is still there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockState {
    pub owner: Option<LockRecord>,
    pub freshness: Freshness,
}

/// Judge `lock_path` without acquiring it. `None` when there is no lock file.
pub fn inspect(
    lock_path: &Path,
    liveness: &dyn Liveness,
    local: &dyn LocalHost,
    now: SystemTime,
) -> io::Result<Option<LockState>> {
    let Some(owner) = read_owner(lock_path)? else {
        return Ok(None);
    };
    // Read first, then ask: an owner takes the `.holder` lock before it publishes its record and
    // gives it up after removing it, so a free lock proves that the owner just read is gone.
    let holder = match &owner {
        Some(record) if record.holder_lock == Some(true) => take_holder_lock(lock_path).0,
        _ => HolderLock::Unknown,
    };
    let freshness = freshness(
        owner.as_ref(),
        holder,
        Some(liveness),
        local,
        lock_age(lock_path, now),
    );
    Ok(Some(LockState { owner, freshness }))
}

/// Remove `lock_path` only if it still holds `nonce`.
///
/// The nonce check is the whole point: a release that removed the file unconditionally would delete a
/// successor's lock after this holder's lease had already been reclaimed as stale, handing the lock to
/// a third process while the second still believes it is exclusive.
pub fn release(lock_path: &Path, nonce: &str) -> io::Result<bool> {
    if !lock_path.exists() {
        return Ok(false);
    }
    let _removal = lock_removal(lock_path)?;
    remove_if_holds(lock_path, nonce)
}

fn holds_nonce(lock_path: &Path, nonce: &str) -> io::Result<bool> {
    let owner = read_owner(lock_path)?.flatten();
    Ok(owner.is_some_and(|record| record.nonce == nonce))
}

fn remove_if_holds(lock_path: &Path, nonce: &str) -> io::Result<bool> {
    if !holds_nonce(lock_path, nonce)? {
        return Ok(false);
    }
    match std::fs::remove_file(lock_path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// An acquired lock, released on drop.
#[derive(Debug)]
#[must_use = "dropping it releases the lock"]
pub struct HeldLock {
    path: PathBuf,
    nonce: String,
    /// Dropped after the lock file is removed, so the record never outlives its proof of life.
    _holder: Option<HolderFile>,
}

impl Drop for HeldLock {
    fn drop(&mut self) {
        // The store may be gone; taking the removal lock would create its directory again.
        if !self.path.exists() {
            return;
        }
        // On a file system without locks this one cannot be taken. The file is still this process's
        // own while it runs, so it is removed all the same.
        let _removal = lock_removal(&self.path).ok();
        // A file that cannot be removed is reclaimed by the next acquirer.
        let _ignored = remove_if_holds(&self.path, &self.nonce);
    }
}

pub fn try_acquire(
    lock_path: &Path,
    record: &LockRecord,
    liveness: &dyn Liveness,
    local: &dyn LocalHost,
    now: SystemTime,
) -> Result<HeldLock, AcquireError> {
    let (holder_lock, holder) = take_holder_lock(lock_path);
    if holder_lock == HolderLock::Held {
        return Err(AcquireError::Contention(Box::new(LockContention {
            lock_path: lock_path.to_owned(),
            owner: read_owner(lock_path)?.flatten(),
        })));
    }
    let record = LockRecord {
        holder_lock: holder.is_some().then_some(true),
        ..record.clone()
    };
    for _ in 0..2 {
        if publish(lock_path, &record, &record.nonce)? {
            return Ok(HeldLock {
                path: lock_path.to_owned(),
                nonce: record.nonce,
                _holder: holder,
            });
        }
        let classify = || {
            let owner = read_owner(lock_path)?.flatten();
            let age = lock_age(lock_path, now);
            let state = freshness(owner.as_ref(), holder_lock, Some(liveness), local, age);
            Ok::<_, io::Error>((owner, state))
        };
        let (mut owner, mut state) = classify()?;
        let mut removal = None;
        if state == Freshness::ProvenDead {
            // Look again now that nobody else can remove the file: another process may have
            // reclaimed it and acquired the lock since.
            removal = Some(lock_removal(lock_path)?);
            (owner, state) = classify()?;
        }
        if state != Freshness::ProvenDead {
            return Err(AcquireError::Contention(Box::new(LockContention {
                lock_path: lock_path.to_owned(),
                owner,
            })));
        }
        // The loop retries the link once and then reports contention truthfully: a concurrent
        // acquirer may publish as soon as the dead owner's file is gone.
        match std::fs::remove_file(lock_path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(AcquireError::Io(error)),
        }
        drop(removal);
    }
    Err(AcquireError::Contention(Box::new(LockContention {
        lock_path: lock_path.to_owned(),
        owner: None,
    })))
}

pub fn is_held(lock_path: &Path) -> bool {
    lock_path.exists()
}

pub enum WithLockError<E> {
    Acquire(AcquireError),
    Body(E),
}

impl<E: std::fmt::Display> std::fmt::Display for WithLockError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Acquire(error) => write!(f, "{error}"),
            Self::Body(error) => write!(f, "{error}"),
        }
    }
}

pub fn with_lock<T, E>(
    lock_path: &Path,
    record: &LockRecord,
    liveness: &dyn Liveness,
    local: &dyn LocalHost,
    now: SystemTime,
    body: impl FnOnce() -> Result<T, E>,
) -> Result<T, WithLockError<E>> {
    let _held =
        try_acquire(lock_path, record, liveness, local, now).map_err(WithLockError::Acquire)?;
    body().map_err(WithLockError::Body)
}

/// An `OpenOptions` handle an OS-level advisory lock would be taken on.
///
/// Kept separate from [`publish`] because the two answer different questions: the record file says
/// *who* holds the lock (needed for diagnostics), the OS lock says whether a holder is still alive
/// (needed when a process dies without releasing).
pub fn open_lock_handle(lock_path: &Path) -> io::Result<File> {
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::Mutex;

    struct FixedHost(&'static str);

    impl LocalHost for FixedHost {
        fn hostname(&self) -> String {
            self.0.to_owned()
        }
    }

    struct DeadPids(HashSet<u32>);

    impl Liveness for DeadPids {
        fn is_alive(&self, record: &LockRecord) -> bool {
            !self.0.contains(&record.pid)
        }
    }

    struct Panics;

    impl Liveness for Panics {
        fn is_alive(&self, _record: &LockRecord) -> bool {
            panic!("liveness must not be probed for this case");
        }
    }

    fn record(nonce: &str, pid: u32) -> LockRecord {
        LockRecord {
            pid,
            process_start: "start-token".to_owned(),
            hostname: "host-a".to_owned(),
            nonce: nonce.to_owned(),
            created_at: "2026-11-10T00:00:00.000Z".to_owned(),
            purpose: "memory-write".to_owned(),
            run_id: None,
            git_activity_lock: None,
            holder_lock: None,
        }
    }

    /// The record of an owner in a container: this machine knows neither its host nor its pid.
    fn in_a_container(nonce: &str) -> LockRecord {
        LockRecord {
            hostname: "container-1".to_owned(),
            holder_lock: Some(true),
            ..record(nonce, 1)
        }
    }

    fn acquire(path: &Path, record: &LockRecord) -> Result<HeldLock, AcquireError> {
        try_acquire(path, record, &Panics, &local(), now())
    }

    fn owner_nonce(path: &Path) -> String {
        let owner = read_owner(path).expect("read").flatten();
        owner.expect("record").nonce
    }

    fn local() -> FixedHost {
        FixedHost("host-a")
    }

    fn now() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000)
    }

    #[test]
    fn publishing_creates_the_lock_and_records_the_owner() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("locks/memory-write.lock");
        assert!(publish(&path, &record("n1", 1), "n1").expect("publish"));
        let owner = read_owner(&path).expect("read").expect("present");
        assert_eq!(owner.expect("record").nonce, "n1");
    }

    #[test]
    fn a_second_publish_reports_contention_without_overwriting() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("memory-write.lock");
        assert!(publish(&path, &record("first", 1), "first").expect("publish"));
        assert!(!publish(&path, &record("second", 2), "second").expect("publish"));
        let owner = read_owner(&path)
            .expect("read")
            .expect("present")
            .expect("record");
        assert_eq!(owner.nonce, "first");
    }

    #[test]
    fn publishing_leaves_no_candidate_file_behind() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("memory-write.lock");
        publish(&path, &record("n1", 1), "n1").expect("publish");
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .expect("dir")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(names, ["memory-write.lock"]);
    }

    #[test]
    fn a_lost_link_race_also_leaves_no_candidate_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("memory-write.lock");
        publish(&path, &record("winner", 1), "winner").expect("first");
        assert!(!publish(&path, &record("loser", 2), "loser").expect("second"));
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .expect("dir")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(names, ["memory-write.lock"]);
    }

    #[test]
    fn reading_an_absent_lock_reports_absence() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            read_owner(&dir.path().join("nothing.lock")).expect("read"),
            None
        );
    }

    #[test]
    fn reading_a_lock_with_an_unparseable_body_reports_a_present_but_unknown_owner() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("partial.lock");
        std::fs::write(&path, "{\"pid\": 12").expect("write");
        let owner = read_owner(&path).expect("read").expect("present");
        assert_eq!(owner, None);
    }

    #[test]
    fn releasing_with_the_right_nonce_removes_the_lock() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("memory-write.lock");
        publish(&path, &record("mine", 1), "mine").expect("publish");
        assert!(release(&path, "mine").expect("release"));
        assert!(!path.exists());
    }

    #[test]
    fn releasing_with_someone_elses_nonce_leaves_the_lock_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("memory-write.lock");
        publish(&path, &record("successor", 2), "successor").expect("publish");
        assert!(!release(&path, "mine").expect("release"));
        assert!(path.exists());
        let owner = read_owner(&path)
            .expect("read")
            .expect("present")
            .expect("record");
        assert_eq!(owner.nonce, "successor");
    }

    #[test]
    fn releasing_an_absent_lock_reports_nothing_removed() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(!release(&dir.path().join("nothing.lock"), "mine").expect("release"));
    }

    #[test]
    fn acquiring_an_unheld_lock_succeeds() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("memory-write.lock");
        let held = try_acquire(
            &path,
            &record("n1", 1),
            &DeadPids(HashSet::new()),
            &local(),
            now(),
        )
        .expect("acquire");
        assert!(path.exists());
        drop(held);
        assert!(!path.exists());
    }

    #[test]
    fn acquiring_a_lock_held_by_a_live_process_reports_contention_with_the_owner() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("memory-write.lock");
        publish(&path, &record("theirs", 42), "theirs").expect("publish");
        let error = try_acquire(
            &path,
            &record("mine", 7),
            &DeadPids(HashSet::new()),
            &local(),
            now(),
        )
        .unwrap_err();
        match error {
            AcquireError::Contention(contention) => {
                assert_eq!(contention.owner.expect("owner").pid, 42);
                assert_eq!(contention.lock_path, path);
            }
            AcquireError::Io(error) => panic!("unexpected io error: {error}"),
        }
    }

    #[test]
    fn a_lock_whose_owner_is_proven_dead_is_reclaimed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("memory-write.lock");
        publish(&path, &record("theirs", 42), "theirs").expect("published");
        let dead = DeadPids(HashSet::from([42]));
        let _held =
            try_acquire(&path, &record("mine", 7), &dead, &local(), now()).expect("acquire");
        let owner = read_owner(&path)
            .expect("read")
            .expect("present")
            .expect("record");
        assert_eq!(owner.nonce, "mine");
    }

    #[test]
    fn a_lock_replaced_after_it_was_judged_dead_is_not_removed() {
        /// Reports pid 42 dead, but another process reclaims its lock at that very moment.
        struct ReplacedWhileProbed(PathBuf, std::cell::Cell<bool>);
        impl Liveness for ReplacedWhileProbed {
            fn is_alive(&self, owner: &LockRecord) -> bool {
                if !self.1.replace(true) {
                    std::fs::remove_file(&self.0).expect("reclaimed");
                    publish(&self.0, &record("successor", 43), "successor").expect("published");
                }
                owner.pid != 42
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("memory-write.lock");
        publish(&path, &record("theirs", 42), "theirs").expect("published");
        let probe = ReplacedWhileProbed(path.clone(), std::cell::Cell::new(false));
        let error = try_acquire(&path, &record("mine", 7), &probe, &local(), now()).unwrap_err();
        let AcquireError::Contention(contention) = error else {
            panic!("expected contention, got {error}");
        };
        assert_eq!(contention.owner.expect("owner").nonce, "successor");
        let owner = read_owner(&path).expect("read").flatten().expect("record");
        assert_eq!(owner.nonce, "successor");
    }

    #[test]
    fn a_lock_held_on_another_host_is_never_reclaimed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("memory-write.lock");
        let mut remote = record("theirs", 42);
        remote.hostname = "host-b".to_owned();
        publish(&path, &remote, "theirs").expect("publish");
        // The liveness probe would say dead, but it must not even be consulted across hosts.
        let error = try_acquire(&path, &record("mine", 7), &Panics, &local(), now()).unwrap_err();
        assert!(matches!(error, AcquireError::Contention(_)));
        let owner = read_owner(&path)
            .expect("read")
            .expect("present")
            .expect("record");
        assert_eq!(owner.nonce, "theirs");
    }

    #[test]
    fn a_partial_lock_inside_the_grace_window_is_not_reclaimed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("memory-write.lock");
        std::fs::write(&path, "{\"pid\": 12").expect("write");
        let fresh = SystemTime::now();
        assert_eq!(
            freshness(
                None,
                HolderLock::Unknown,
                Some(&Panics),
                &local(),
                lock_age(&path, fresh)
            ),
            Freshness::Unknown
        );
        let error = try_acquire(&path, &record("mine", 7), &Panics, &local(), fresh).unwrap_err();
        assert!(matches!(error, AcquireError::Contention(_)));
    }

    #[test]
    fn a_partial_lock_past_the_grace_window_is_reclaimed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("memory-write.lock");
        std::fs::write(&path, "{\"pid\": 12").expect("write");
        // One hour in the future, so the file looks far older than the grace window.
        let later = SystemTime::now() + Duration::from_secs(3_600);
        let _held =
            try_acquire(&path, &record("mine", 7), &Panics, &local(), later).expect("acquire");
        let owner = read_owner(&path)
            .expect("read")
            .expect("present")
            .expect("record");
        assert_eq!(owner.nonce, "mine");
    }

    #[test]
    fn freshness_of_a_parsed_owner_on_this_host_follows_the_probe() {
        let holder = record("n", 5);
        let alive = DeadPids(HashSet::new());
        let dead = DeadPids(HashSet::from([5]));
        assert_eq!(
            freshness(
                Some(&holder),
                HolderLock::Free,
                Some(&alive),
                &local(),
                None
            ),
            Freshness::Alive
        );
        assert_eq!(
            freshness(Some(&holder), HolderLock::Free, Some(&dead), &local(), None),
            Freshness::ProvenDead
        );
    }

    #[test]
    fn freshness_without_a_probe_is_unknown_rather_than_dead() {
        let holder = record("n", 5);
        assert_eq!(
            freshness(Some(&holder), HolderLock::Free, None, &local(), None),
            Freshness::Unknown
        );
    }

    #[test]
    fn freshness_of_a_remote_owner_is_unknown() {
        let mut remote = record("n", 5);
        remote.hostname = "host-b".to_owned();
        assert_eq!(
            freshness(
                Some(&remote),
                HolderLock::Free,
                Some(&Panics),
                &local(),
                None
            ),
            Freshness::Unknown
        );
    }

    #[test]
    fn a_lock_file_with_no_mtime_is_unknown() {
        assert_eq!(
            freshness(None, HolderLock::Free, Some(&Panics), &local(), None),
            Freshness::Unknown
        );
    }

    #[test]
    fn with_lock_runs_the_body_and_releases() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("memory-write.lock");
        let result: Result<u8, String> = with_lock(
            &path,
            &record("n1", 1),
            &DeadPids(HashSet::new()),
            &local(),
            now(),
            || Ok::<u8, String>(7),
        )
        .map_err(|error| error.to_string());
        assert_eq!(result, Ok(7));
        assert!(!path.exists());
    }

    #[test]
    fn with_lock_releases_when_the_body_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("memory-write.lock");
        let result = with_lock(
            &path,
            &record("n1", 1),
            &DeadPids(HashSet::new()),
            &local(),
            now(),
            || -> Result<(), &'static str> { Err("body failed") },
        );
        assert!(matches!(result, Err(WithLockError::Body("body failed"))));
        assert!(!path.exists());
    }

    #[test]
    fn with_lock_does_not_run_the_body_when_the_lock_is_held() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("memory-write.lock");
        publish(&path, &record("theirs", 42), "theirs").expect("publish");
        let ran = Mutex::new(false);
        let result = with_lock(
            &path,
            &record("mine", 7),
            &DeadPids(HashSet::new()),
            &local(),
            now(),
            || {
                *ran.lock().expect("lock") = true;
                Ok::<(), String>(())
            },
        );
        assert!(matches!(result, Err(WithLockError::Acquire(_))));
        assert!(!*ran.lock().expect("lock"));
        assert!(path.exists());
    }

    #[test]
    fn is_held_reflects_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("memory-write.lock");
        assert!(!is_held(&path));
        publish(&path, &record("n1", 1), "n1").expect("publish");
        assert!(is_held(&path));
    }

    #[test]
    fn opening_a_handle_creates_the_file_and_its_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested/locks/memory-write.lock");
        let file = open_lock_handle(&path).expect("handle");
        drop(file);
        assert!(path.exists());
    }

    #[test]
    fn contention_names_the_lock_path_in_its_message() {
        let contention = LockContention {
            lock_path: PathBuf::from("/locks/memory-write.lock"),
            owner: None,
        };
        assert!(contention.to_string().contains("memory-write.lock"));
    }

    #[test]
    fn a_korean_purpose_round_trips_through_a_lock_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("memory-write.lock");
        let mut korean = record("n1", 1);
        korean.purpose = "메모리 쓰기".to_owned();
        publish(&path, &korean, "n1").expect("publish");
        let owner = read_owner(&path)
            .expect("read")
            .expect("present")
            .expect("record");
        assert_eq!(owner.purpose, "메모리 쓰기");
    }

    #[test]
    fn an_owner_with_a_holder_lock_is_judged_by_that_lock_alone() {
        for (holder, expected) in [
            (HolderLock::Free, Freshness::ProvenDead),
            (HolderLock::Held, Freshness::Alive),
            (HolderLock::Unknown, Freshness::Unknown),
        ] {
            for hostname in ["host-a", "container-1"] {
                let owner = LockRecord {
                    hostname: hostname.to_owned(),
                    ..in_a_container("n")
                };
                assert_eq!(
                    freshness(Some(&owner), holder, Some(&Panics), &local(), None),
                    expected,
                    "{holder:?} {hostname}"
                );
            }
        }
    }

    #[test]
    fn an_owner_without_a_host_name_is_reclaimed_only_where_the_host_has_none_either() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("memory-write.lock");
        let mut theirs = record("theirs", 42);
        theirs.hostname = UNKNOWN_HOST.to_owned();
        publish(&path, &theirs, "theirs").expect("publish");

        // The pid is dead here, but its process may run on the machine that wrote the record.
        let dead = DeadPids(HashSet::from([42]));
        let error = try_acquire(&path, &record("mine", 7), &dead, &local(), now())
            .expect_err("nothing proves an exit");
        assert!(matches!(error, AcquireError::Contention(_)));
        let message = error.to_string();
        for part in [path.display().to_string().as_str(), "42", "delete"] {
            assert!(message.contains(part), "{message}");
        }
        assert_eq!(owner_nonce(&path), "theirs");

        let nameless = FixedHost(UNKNOWN_HOST);
        let alive = DeadPids(HashSet::new());
        let error = try_acquire(&path, &record("mine", 7), &alive, &nameless, now())
            .expect_err("its pid runs");
        assert!(matches!(error, AcquireError::Contention(_)));
        let _held =
            try_acquire(&path, &record("mine", 7), &dead, &nameless, now()).expect("acquire");
        assert_eq!(owner_nonce(&path), "mine");
    }

    #[test]
    fn a_lock_from_another_host_is_reclaimed_when_nobody_holds_its_holder_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("memory-write.lock");
        publish(&path, &in_a_container("theirs"), "theirs").expect("publish");
        let seen = inspect(&path, &Panics, &local(), now())
            .expect("inspect")
            .expect("present");
        assert_eq!(seen.freshness, Freshness::ProvenDead);
        assert_eq!(owner_nonce(&path), "theirs", "looking changes nothing");

        let _held = acquire(&path, &record("mine", 7)).expect("acquire");
        let owner = read_owner(&path).expect("read").flatten().expect("record");
        assert_eq!(owner.nonce, "mine");
        assert_eq!(owner.holder_lock, Some(true));
    }

    #[test]
    fn a_lock_from_another_host_is_kept_while_its_holder_file_is_held() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("memory-write.lock");
        let theirs = acquire(&path, &in_a_container("theirs")).expect("acquire");
        let seen = inspect(&path, &Panics, &local(), now())
            .expect("inspect")
            .expect("present");
        assert_eq!(seen.freshness, Freshness::Alive);
        let error = acquire(&path, &record("mine", 7)).expect_err("held");
        let AcquireError::Contention(contention) = error else {
            panic!("expected contention, got {error}");
        };
        assert_eq!(contention.owner.expect("owner").nonce, "theirs");
        assert_eq!(owner_nonce(&path), "theirs");

        drop(theirs);
        assert!(!path.exists());
        let _held = acquire(&path, &record("mine", 7)).expect("released");
    }

    #[test]
    fn a_live_holder_is_not_judged_by_a_pid_this_system_calls_dead() {
        // Two containers can share a host name; each one counts its pids from 1.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("memory-write.lock");
        let _theirs = acquire(&path, &record("theirs", 42)).expect("acquire");
        let dead = DeadPids(HashSet::from([42]));
        let error = try_acquire(&path, &record("mine", 7), &dead, &local(), now())
            .expect_err("the holder runs");
        assert!(matches!(error, AcquireError::Contention(_)));
        assert_eq!(owner_nonce(&path), "theirs");
    }

    #[test]
    fn without_a_usable_holder_file_only_the_record_decides() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("memory-write.lock");
        // A directory in its place cannot be opened as a file on any system.
        std::fs::create_dir(beside(&path, HOLDER_SUFFIX)).expect("blocked");
        publish(&path, &in_a_container("theirs"), "theirs").expect("publish");
        let error = acquire(&path, &record("mine", 7)).expect_err("nothing proves an exit");
        assert!(matches!(error, AcquireError::Contention(_)));
        assert_eq!(owner_nonce(&path), "theirs");

        std::fs::remove_file(&path).expect("by hand");
        publish(&path, &record("dead", 42), "dead").expect("publish");
        let dead = DeadPids(HashSet::from([42]));
        let _held =
            try_acquire(&path, &record("mine", 7), &dead, &local(), now()).expect("acquire");
        let owner = read_owner(&path).expect("read").flatten().expect("record");
        assert_eq!(owner.nonce, "mine");
        assert_eq!(owner.holder_lock, None, "it holds no such lock");
    }

    #[test]
    fn dropping_a_held_lock_leaves_a_successor_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("memory-write.lock");
        let held = acquire(&path, &record("mine", 7)).expect("acquire");
        std::fs::remove_file(&path).expect("by hand");
        publish(&path, &record("successor", 8), "successor").expect("publish");
        drop(held);
        assert_eq!(owner_nonce(&path), "successor");
    }

    /// Set for the child process of the test below: the lock it holds until it is killed.
    const HOLD_LOCK_ENV: &str = "MHC_TEST_HOLD_LOCK";
    const HOLDING: &str = "the child holds the lock";

    #[test]
    fn the_lock_of_a_killed_process_is_taken_over_whatever_its_host_was() {
        use std::io::BufRead;

        if let Some(path) = std::env::var_os(HOLD_LOCK_ENV) {
            let _held = acquire(Path::new(&path), &in_a_container("theirs")).expect("acquire");
            println!("{HOLDING}");
            // Ends when the parent kills this process, or when the parent itself is gone.
            let _ended = io::stdin().read_line(&mut String::new());
            return;
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("memory-write.lock");
        let mut child = std::process::Command::new(std::env::current_exe().expect("test program"))
            .args([
                "--exact",
                "lock_acquire::tests::the_lock_of_a_killed_process_is_taken_over_whatever_its_host_was",
                "--nocapture",
            ])
            .env(HOLD_LOCK_ENV, &path)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("child");
        let output = io::BufReader::new(child.stdout.take().expect("stdout"));
        assert!(
            output
                .lines()
                .any(|line| line.expect("line").contains(HOLDING)),
            "the child ended without the lock"
        );
        let error = acquire(&path, &record("mine", 7)).expect_err("the child runs");
        assert!(matches!(error, AcquireError::Contention(_)));

        child.kill().expect("kill");
        child.wait().expect("wait");
        assert_eq!(
            owner_nonce(&path),
            "theirs",
            "a killed process cleans nothing"
        );
        let _held = acquire(&path, &record("mine", 7)).expect("taken over");
        assert_eq!(owner_nonce(&path), "mine");
    }

    #[test]
    fn without_hard_links_exactly_one_of_two_contenders_publishes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("memory-write.lock");
        let start = std::sync::Barrier::new(2);
        let contend = |nonce: &str| {
            publish_with(&path, &record(nonce, 1), nonce, |_, _| {
                start.wait();
                Err(io::ErrorKind::Unsupported.into())
            })
            .expect("publish")
        };
        let (first, second) = std::thread::scope(|scope| {
            let first = scope.spawn(|| contend("first"));
            let second = scope.spawn(|| contend("second"));
            (first.join().expect("first"), second.join().expect("second"))
        });
        assert_ne!(first, second, "exactly one winner");
        assert_eq!(owner_nonce(&path), if first { "first" } else { "second" });
        let files = std::fs::read_dir(dir.path()).expect("dir").count();
        assert_eq!(files, 1, "no candidate is left");
    }

    #[test]
    fn only_a_missing_hard_link_feature_leads_to_the_fallback() {
        let codes: &[i32] = if cfg!(target_os = "macos") {
            &[1, 45, 102]
        } else if cfg!(windows) {
            &[1, 50, 120]
        } else {
            &[1, 38, 95]
        };
        for code in codes {
            assert!(
                lacks_hard_links(&io::Error::from_raw_os_error(*code)),
                "{code}"
            );
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("memory-write.lock");
        let error = publish_with(&path, &record("mine", 1), "mine", |_, _| {
            Err(io::ErrorKind::StorageFull.into())
        })
        .expect_err("a full disk");
        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
        assert!(!path.exists());
    }

    #[test]
    fn a_record_is_never_written_over_an_existing_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("memory-write.lock");
        std::fs::write(&path, "somebody's file").expect("write");
        let error = write_new_record(&path, &record("mine", 1)).expect_err("present");
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            "somebody's file"
        );
    }
}
