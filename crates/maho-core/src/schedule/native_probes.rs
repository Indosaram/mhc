//! Process probes backed by the live host process, for a session that runs scheduled-prompt passes
//! itself and for the CLI's `schedule` command.
use super::{Result, ScheduleError, runner_lease::*, store::RunnerIdentity};
use maho_support::process_probe::{ProcessProbe, probe};
use std::sync::Arc;

pub type NowFn = Arc<dyn Fn() -> u64 + Send + Sync>;

pub struct NativeProbes {
    owner: RunnerIdentity,
    boot: u64,
    now: NowFn,
}
impl NativeProbes {
    pub fn new(now: NowFn) -> Result<Self> {
        let (boot, start) = native_identity().map_err(ScheduleError::Invalid)?;
        Ok(Self {
            owner: RunnerIdentity {
                pid: std::process::id(),
                process_started_at_ms: start,
            },
            boot,
            now,
        })
    }
}
#[async_trait::async_trait]
impl ProcessProbes for NativeProbes {
    fn own_identity(&self) -> RunnerIdentity {
        self.owner.clone()
    }
    fn boot_at_ms(&self) -> u64 {
        self.boot
    }
    fn now(&self) -> u64 {
        (self.now)()
    }
    fn pid_alive(&self, pid: u32) -> Result<bool> {
        Ok(native_pid_alive(pid))
    }
    fn delivery_group_alive(&self, pid: u32) -> Result<bool> {
        #[cfg(unix)]
        {
            let pid =
                i32::try_from(pid).map_err(|error| ScheduleError::Invalid(error.to_string()))?;
            match nix::sys::signal::kill(nix::unistd::Pid::from_raw(-pid), None) {
                Ok(()) | Err(nix::errno::Errno::EPERM) => Ok(true),
                Err(nix::errno::Errno::ESRCH) => Ok(false),
                Err(error) => Err(ScheduleError::Invalid(error.to_string())),
            }
        }
        #[cfg(not(unix))]
        {
            Ok(native_pid_alive(pid))
        }
    }
    async fn process_start_ms(&self, pid: u32) -> Result<Option<u64>> {
        if pid == self.owner.pid {
            return Ok(Some(self.owner.process_started_at_ms));
        }
        let boot = self.boot;
        tokio::task::spawn_blocking(move || read_process_start_ms(pid, boot))
            .await
            .map_err(|error| ScheduleError::Invalid(error.to_string()))
    }
    fn boot_id(&self) -> Option<String> {
        crate::kernel_process_identity::linux_boot_id()
    }
}
impl crate::session_holder_records::SessionHolderProbes for NativeProbes {}
/// When `pid` started, in milliseconds since the Unix epoch; `None` when the system does not say. On
/// Linux it is counted from `boot`, so it fits the boot instant the caller compares with.
pub(crate) fn read_process_start_ms(pid: u32, boot: u64) -> Option<u64> {
    started_at_ms(probe(pid), boot)
}

#[cfg(target_os = "linux")]
fn started_at_ms(probed: ProcessProbe, boot: u64) -> Option<u64> {
    let ProcessProbe::Alive {
        start: Some(ticks), ..
    } = probed
    else {
        return None;
    };
    let per_second = nix::unistd::sysconf(nix::unistd::SysconfVar::CLK_TCK)
        .ok()
        .flatten()
        .and_then(|per_second| u64::try_from(per_second).ok())?;
    let since_boot = ticks
        .parse::<u64>()
        .ok()?
        .checked_mul(1000)?
        .checked_div(per_second)?;
    boot.checked_add(since_boot)
}

#[cfg(not(target_os = "linux"))]
fn started_at_ms(probed: ProcessProbe, _boot: u64) -> Option<u64> {
    match probed {
        ProcessProbe::Alive { started_ms, .. } => started_ms,
        ProcessProbe::Dead | ProcessProbe::Unknown => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probes() -> NativeProbes {
        NativeProbes::new(Arc::new(|| 0)).expect("own identity")
    }

    #[test]
    fn the_own_process_is_alive_with_the_start_its_records_hold() {
        let probes = probes();
        let own = probes.own_identity();
        assert!(probes.pid_alive(own.pid).expect("alive"));
        let read = read_process_start_ms(own.pid, probes.boot_at_ms()).expect("start");
        assert!(
            same_process_start(own.process_started_at_ms, read),
            "{} and {read}",
            own.process_started_at_ms
        );
    }

    #[tokio::test]
    async fn an_exited_and_waited_child_is_dead_and_has_no_start() {
        // This test program, listing its tests: a child that ends by itself on every system.
        let mut child = std::process::Command::new(std::env::current_exe().expect("test program"))
            .arg("--list")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("child");
        assert!(child.wait().expect("exit").success());
        let probes = probes();
        assert!(!probes.pid_alive(child.id()).expect("dead"));
        assert_eq!(
            probes.process_start_ms(child.id()).await.expect("start"),
            None
        );
    }

    #[test]
    fn a_probe_without_an_answer_tells_no_start() {
        for probed in [
            ProcessProbe::Unknown,
            ProcessProbe::Dead,
            ProcessProbe::Alive {
                start: None,
                started_ms: None,
            },
        ] {
            assert_eq!(started_at_ms(probed.clone(), 1_000), None, "{probed:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_linux_start_is_counted_from_the_given_boot() {
        let probed = || ProcessProbe::Alive {
            start: Some("0".into()),
            started_ms: Some(77),
        };
        assert_eq!(started_at_ms(probed(), 5_000), Some(5_000));
        assert_eq!(started_at_ms(probed(), 9_000), Some(9_000));
    }
}
