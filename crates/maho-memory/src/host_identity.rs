//! The machine this process is running on.
//!
//! Behaviour spec: `docs/cleanroom/specs/memory-support-host.md`. Lock records store a host name so a
//! contender can tell "same machine, dead process, safe to reclaim" from "another machine, might be
//! alive". A host name that is wrong in the empty direction stops every reclaim; one that is wrong in
//! the `unknown` direction makes an owner permanently unreclaimable. Both are worse than a name that is
//! merely imprecise.

use maho_support::process_probe::{ProcessProbe, probe};

use crate::lock_record::LockHost;

pub const UNKNOWN_HOST: &str = "unknown";

/// Best-effort host name. Never empty: lock-record validation rejects an empty host, so an
/// unidentifiable machine degrades to [`UNKNOWN_HOST`] instead of producing an invalid record.
///
/// The kernel's own name wins over environment variables. A supervisor started without `HOSTNAME` and
/// the child it spawns with one would otherwise disagree about "this machine" and refuse to reclaim
/// each other's dead locks.
pub fn hostname() -> String {
    if let Some(name) = kernel_hostname() {
        return name;
    }
    for key in ["HOSTNAME", "COMPUTERNAME"] {
        if let Ok(name) = std::env::var(key) {
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    UNKNOWN_HOST.to_string()
}

/// Whether a recorded host name was written by the machine now reporting `current`.
///
/// [`UNKNOWN_HOST`] matches: it is the sentinel written before the kernel name was consulted, so a
/// record carrying it could be ours. Treating it as foreign would make those dead owners
/// unreclaimable forever, which is worse than the under-claim it allows — a liveness check still runs
/// before any reclaim.
pub fn same_machine_for(recorded: &str, current: &str) -> bool {
    recorded == current || recorded == UNKNOWN_HOST
}

/// The real machine, for callers that need a [`LockHost`].
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemLockHost;

impl LockHost for SystemLockHost {
    fn process_id(&self) -> u32 {
        std::process::id()
    }

    fn process_start(&self, pid: u32) -> Option<String> {
        process_start(pid)
    }

    fn hostname(&self) -> String {
        hostname()
    }

    fn nonce(&self) -> String {
        crate::random_ids::random_uuid()
    }

    fn now(&self) -> String {
        chrono::Utc::now()
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string()
    }

    fn os_file_lock_available(&self) -> bool {
        true
    }
}

/// Names what the start token of this system measures. Tokens are only compared within one scheme.
///
/// The Windows name is not `windows-process-creation-filetime`: another program that shares these
/// lock files may write that one with a different precision, and two spellings of one start would
/// read as a reused pid.
const START_SCHEME: &str = if cfg!(target_os = "macos") {
    "darwin-start"
} else if cfg!(windows) {
    "windows-start"
} else {
    "proc-start"
};

/// A start-time token that distinguishes a live process from a later process that reused its pid.
///
/// `None` when the system does not tell. The record then stores `unavailable`: a caller must read that
/// as "cannot prove the owner is gone", never as "gone".
fn process_start(pid: u32) -> Option<String> {
    match probe(pid) {
        ProcessProbe::Alive { start, .. } => start.map(|token| format!("{START_SCHEME}:{token}")),
        ProcessProbe::Dead | ProcessProbe::Unknown => None,
    }
}

fn kernel_hostname() -> Option<String> {
    for path in ["/proc/sys/kernel/hostname", "/etc/hostname"] {
        if let Ok(contents) = std::fs::read_to_string(path) {
            let trimmed = contents.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hostname_is_never_empty() {
        assert!(!hostname().is_empty());
    }

    #[test]
    fn a_hostname_that_the_kernel_reports_is_not_the_placeholder() {
        if kernel_hostname().is_some() {
            assert_ne!(hostname(), UNKNOWN_HOST);
        }
    }

    #[test]
    fn the_hostname_is_stable_across_calls() {
        assert_eq!(hostname(), hostname());
    }

    #[test]
    fn this_host_matches_itself() {
        assert!(same_machine_for(&hostname(), &hostname()));
    }

    #[test]
    fn the_legacy_unknown_sentinel_matches_any_host() {
        assert!(same_machine_for(UNKNOWN_HOST, "any-host"));
    }

    #[test]
    fn another_host_does_not_match() {
        assert!(!same_machine_for("other-machine", "this-machine"));
    }

    #[test]
    fn the_system_host_reports_a_live_process() {
        let host = SystemLockHost;
        assert_eq!(host.process_id(), std::process::id());
        assert_eq!(host.hostname(), hostname());
        assert!(host.os_file_lock_available());
        assert!(!host.now().is_empty());
        assert_ne!(host.nonce(), host.nonce());
    }

    #[test]
    fn this_process_has_a_stable_start_token_that_names_its_scheme() {
        let token = SystemLockHost
            .process_start(std::process::id())
            .expect("every supported system tells the start of its own process");
        let (scheme, value) = token.split_once(':').expect("scheme");
        assert_eq!(scheme, START_SCHEME);
        assert!(!value.is_empty());
        assert_eq!(
            SystemLockHost.process_start(std::process::id()),
            Some(token)
        );
    }

    #[test]
    fn a_start_token_is_unavailable_for_a_pid_that_cannot_exist() {
        assert!(SystemLockHost.process_start(u32::MAX).is_none());
    }
}
