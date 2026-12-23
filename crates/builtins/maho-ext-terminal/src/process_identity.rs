//! Port of senpi `terminal/process-identity.ts`: boot and own-process start instants used to
//! tell a live lease holder or watcher apart from a recycled pid.
use maho_support::process_probe::ProcessProbe;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

pub use maho_tool_child::group_ownership::same_process_start_ms as same_process_start;

/// Upstream re-exports `PROCESS_START_TOLERANCE_MS` from `utils/process-identity.ts` (3 s).
pub const PROCESS_START_TOLERANCE_MS: f64 = 3_000.0;

/// Two boot instants further apart than this belong to different boots.
pub const BOOT_INSTANT_TOLERANCE_MS: f64 = 120_000.0;

fn now_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64() * 1000.0)
}

fn whole_seconds(ms: f64) -> f64 {
    (ms / 1000.0).round() * 1000.0
}

fn floor_to_second(ms: f64) -> f64 {
    (ms / 1000.0).floor() * 1000.0
}

/// macOS keeps `sysctl` here. The path is fixed because a PATH without `/usr/sbin` would lose the
/// boot instant, and every recorded identity would then look like one of an earlier boot.
#[cfg(any(target_os = "macos", test))]
const DARWIN_SYSCTL: &str = "/usr/sbin/sysctl";

#[cfg(any(target_os = "macos", test))]
fn darwin_boot_time_command() -> std::process::Command {
    let mut command = std::process::Command::new(DARWIN_SYSCTL);
    command.args(["-n", "kern.boottime"]);
    command
}

/// The epoch second in `sysctl -n kern.boottime` output, `{ sec = 1700000000, usec = 5 } <date>`.
#[cfg(any(target_os = "macos", test))]
fn parse_darwin_boot_seconds(output: &str) -> Option<f64> {
    let (_, after) = output.split_once("sec = ")?;
    after
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

/// `os.uptime()` in integral seconds, as Node reports it.
fn os_uptime_seconds() -> f64 {
    #[cfg(target_os = "linux")]
    {
        if let Some(seconds) = std::fs::read_to_string("/proc/uptime")
            .ok()
            .and_then(|text| text.split_whitespace().next()?.parse::<f64>().ok())
        {
            return seconds.floor();
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(boot) = darwin_boot_time_command()
            .output()
            .ok()
            .and_then(|out| parse_darwin_boot_seconds(&String::from_utf8_lossy(&out.stdout)))
        {
            return (now_ms() / 1000.0 - boot).floor();
        }
    }
    platform_uptime_seconds()
}

/// libuv's `uv_uptime` on Windows: whole seconds since boot from GetTickCount64.
#[cfg(windows)]
fn platform_uptime_seconds() -> f64 {
    (winsafe::GetTickCount64() / 1000) as f64
}

#[cfg(not(windows))]
fn platform_uptime_seconds() -> f64 {
    0.0
}

/// `processBootAtMs`: the boot instant rounded to whole seconds.
pub fn process_boot_at_ms(now: Option<&dyn Fn() -> f64>) -> f64 {
    let now = now.map_or_else(now_ms, |now| now());
    whole_seconds(now - os_uptime_seconds() * 1000.0)
}

/// `process.uptime()` in ms, from the start the system reports for this process. When the system
/// does not tell, the origin is this module's first use, the native analogue of a worker isolate's
/// uptime origin.
fn process_uptime_ms() -> f64 {
    if let Some(started) = read_os_started_at_ms(std::process::id()) {
        return (now_ms() - started).max(0.0);
    }
    static FIRST_USE: OnceLock<std::time::Instant> = OnceLock::new();
    FIRST_USE
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_secs_f64()
        * 1000.0
}

static OWN_START_AT_LOAD: OnceLock<f64> = OnceLock::new();

/// `ownProcessStartedAtMs`: captured once, and floored like `ps -o lstart` so it never lands after
/// now. It is the start another process reads for this pid, so the two can be compared. Versions
/// that did not read it on macOS and Windows recorded a later instant, their first use of this
/// module.
pub fn own_process_started_at_ms(now: Option<&dyn Fn() -> f64>) -> f64 {
    match now {
        None => *OWN_START_AT_LOAD.get_or_init(|| {
            floor_to_second(
                read_os_started_at_ms(std::process::id())
                    .unwrap_or_else(|| now_ms() - process_uptime_ms()),
            )
        }),
        Some(now) => floor_to_second(now() - process_uptime_ms()),
    }
}

pub fn same_boot(boot_at_ms: f64, other_boot_at_ms: Option<f64>) -> bool {
    let Some(other) = other_boot_at_ms.filter(|value| value.is_finite()) else {
        return false;
    };
    (boot_at_ms - other).abs() <= BOOT_INSTANT_TOLERANCE_MS
}

/// The start instant the OS reports for `pid`, in epoch milliseconds, the frame
/// `orphan_reaper::confirm_owner` reads its evidence in; `None` where the system does not say or
/// the process is gone. Read in process on every system, with no `ps` child per spawn. On macOS
/// `ps` prints the same instant, floored to the second, as `lstart`, which
/// `orphan_reaper::parse_darwin_evidence` reads in UTC.
pub fn read_os_started_at_ms(pid: u32) -> Option<f64> {
    match maho_support::process_probe::probe(pid) {
        ProcessProbe::Alive { started_ms, .. } => started_ms.map(|started| started as f64),
        ProcessProbe::Dead | ProcessProbe::Unknown => None,
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChildProcessIdentity {
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_group_id: Option<u32>,
    /// The child's start instant, in the form `orphan_reaper::confirm_owner` compares with the OS's
    /// own reading of the pid (`OWNER_START_TOLERANCE_MS`). `TerminalRuntimeSession::identity`
    /// takes it from the OS where the platform reports one, not from a wall clock read after the
    /// spawn.
    pub started_at_ms: f64,
    pub boot_at_ms: f64,
    pub argv: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_a_whole_second_boot_instant_that_two_consecutive_reads_agree_on() {
        let boot = process_boot_at_ms(None);
        assert_eq!(boot % 1000.0, 0.0);
        assert!(boot < now_ms());
        assert!((process_boot_at_ms(None) - boot).abs() <= 1000.0);
    }

    #[test]
    fn reports_the_own_process_start_within_a_few_minutes_of_now() {
        let started = own_process_started_at_ms(None);
        assert_eq!(started % 1000.0, 0.0);
        assert!(started <= now_ms());
        assert!(now_ms() - started < 15.0 * 60_000.0);
    }

    #[test]
    fn floors_the_own_start_to_the_second_so_it_never_lands_after_now() {
        let fixed = 1_790_000_000_600.0 + process_uptime_ms();
        let started = {
            let clock = || fixed;
            own_process_started_at_ms(Some(&clock))
        };
        assert_eq!(started % 1000.0, 0.0);
        assert!(started <= fixed);
    }

    #[test]
    fn treats_two_boot_instants_as_the_same_boot_only_inside_the_tolerance() {
        let boot = 1_700_000_000_000.0;
        assert!(same_boot(boot, Some(boot + BOOT_INSTANT_TOLERANCE_MS)));
        assert!(same_boot(boot, Some(boot - BOOT_INSTANT_TOLERANCE_MS)));
        assert!(!same_boot(
            boot,
            Some(boot + BOOT_INSTANT_TOLERANCE_MS + 1.0)
        ));
        assert!(!same_boot(boot, None));
    }

    /// The recorded own start and the start another process reads for this pid are one instant, on
    /// every system. The tolerance covers Linux, where the boot second moves with the clock.
    #[test]
    fn the_own_start_is_the_one_the_system_reports_for_this_pid() {
        let first = read_os_started_at_ms(std::process::id());
        assert!(first.is_some());
        assert!(same_process_start(
            first,
            read_os_started_at_ms(std::process::id())
        ));
        assert!(same_process_start(
            Some(own_process_started_at_ms(None)),
            first
        ));
    }

    #[test]
    fn darwin_boot_instant_comes_from_a_fixed_program_path() {
        assert_eq!(darwin_boot_time_command().get_program(), "/usr/sbin/sysctl");
        assert_eq!(
            parse_darwin_boot_seconds(
                "{ sec = 1700000100, usec = 250 } Tue Nov 14 22:15:00 2023\n"
            ),
            Some(1_700_000_100.0)
        );
        assert_eq!(parse_darwin_boot_seconds(""), None);
        assert_eq!(parse_darwin_boot_seconds("sec = x"), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn darwin_boot_instant_is_read_with_an_empty_path() {
        let output = darwin_boot_time_command().env("PATH", "").output().unwrap();
        let boot = parse_darwin_boot_seconds(&String::from_utf8_lossy(&output.stdout)).unwrap();
        assert!(same_boot(process_boot_at_ms(None), Some(boot * 1000.0)));
    }
}
