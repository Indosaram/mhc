//! Port of senpi packages/coding-agent/src/core/process-footprint.ts.
//!
//! How much memory a process really holds, read from the kernel without spawning anything. RSS keeps
//! counting freed pages, so the footprint is reported: `RssAnon` from `/proc/<pid>/status` on Linux,
//! `phys_footprint` from `proc_pid_rusage` on macOS and `PrivateUsage` from `GetProcessMemoryInfo` on
//! Windows. The own process falls back to `VmRSS` labelled `rss` where it is readable.

/// Which kernel counter `bytes` came from; `Rss` means no footprint counter was readable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessFootprintMeasure {
    PhysFootprint,
    RssAnon,
    PrivateUsage,
    Rss,
}

impl ProcessFootprintMeasure {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PhysFootprint => "phys_footprint",
            Self::RssAnon => "rss_anon",
            Self::PrivateUsage => "private_usage",
            Self::Rss => "rss",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessFootprint {
    pub bytes: u64,
    pub measure: ProcessFootprintMeasure,
}

fn status_kib(status: &str, field: &str) -> Option<u64> {
    status.lines().find_map(|line| {
        let rest = line.strip_prefix(field)?.strip_prefix(':')?;
        let value = rest.trim().strip_suffix("kB")?.trim();
        value
            .chars()
            .all(|c| c.is_ascii_digit())
            .then(|| value.parse::<u64>().ok())
            .flatten()
    })
}

/// Anonymous resident memory in bytes from `/proc/<pid>/status` text, or `None` when absent.
pub fn parse_proc_status_rss_anon(status: &str) -> Option<u64> {
    status_kib(status, "RssAnon").map(|kib| kib * 1024)
}

fn read_status(pid: u32) -> Option<String> {
    std::fs::read_to_string(format!("/proc/{pid}/status")).ok()
}

#[cfg(target_os = "macos")]
fn phys_footprint(usage: &libproc::pid_rusage::RUsageInfoV2) -> ProcessFootprint {
    ProcessFootprint {
        bytes: usage.ri_phys_footprint,
        measure: ProcessFootprintMeasure::PhysFootprint,
    }
}

#[cfg(windows)]
fn private_usage(counters: &winsafe::PROCESS_MEMORY_COUNTERS_EX) -> ProcessFootprint {
    ProcessFootprint {
        bytes: counters.PrivateUsage as u64,
        measure: ProcessFootprintMeasure::PrivateUsage,
    }
}

/// The memory footprint of `pid`, or `None` when it cannot be read (the process is gone, is not ours to
/// inspect, or this platform has no reader).
pub fn read_process_footprint(pid: u32) -> Option<ProcessFootprint> {
    if pid == 0 {
        return None;
    }
    #[cfg(target_os = "linux")]
    {
        Some(ProcessFootprint {
            bytes: parse_proc_status_rss_anon(&read_status(pid)?)?,
            measure: ProcessFootprintMeasure::RssAnon,
        })
    }
    #[cfg(target_os = "macos")]
    {
        libproc::pid_rusage::pidrusage(i32::try_from(pid).ok()?)
            .ok()
            .as_ref()
            .map(phys_footprint)
    }
    #[cfg(windows)]
    {
        use winsafe::{HPROCESS, co};
        let process =
            HPROCESS::OpenProcess(co::PROCESS::QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        process
            .GetProcessMemoryInfo()
            .ok()
            .as_ref()
            .map(private_usage)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        None
    }
}

/// RSS (`VmRSS`) for a kernel whose status names no anonymous memory.
fn status_rss(status: &str) -> Option<ProcessFootprint> {
    status_kib(status, "VmRSS").map(|kib| ProcessFootprint {
        bytes: kib * 1024,
        measure: ProcessFootprintMeasure::Rss,
    })
}

/// The memory footprint of this process, its RSS when no footprint counter is readable, or `None` when
/// not even that is.
pub fn measure_own_footprint() -> Option<ProcessFootprint> {
    let pid = std::process::id();
    read_process_footprint(pid).or_else(|| status_rss(&read_status(pid)?))
}

/// [`measure_own_footprint`], with zero RSS for a process that cannot be measured.
pub fn read_own_footprint() -> ProcessFootprint {
    measure_own_footprint().unwrap_or(ProcessFootprint {
        bytes: 0,
        measure: ProcessFootprintMeasure::Rss,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rss_anon_in_kib() {
        assert_eq!(
            parse_proc_status_rss_anon("Name:\tx\nRssAnon:\t   12 kB\nVmRSS:\t900 kB\n"),
            Some(12 * 1024)
        );
        assert_eq!(parse_proc_status_rss_anon("VmRSS:\t900 kB\n"), None);
        assert_eq!(
            status_rss("VmRSS:\t900 kB\n"),
            Some(ProcessFootprint {
                bytes: 900 * 1024,
                measure: ProcessFootprintMeasure::Rss,
            })
        );
        assert_eq!(status_rss("Name:\tx\n"), None);
        assert_eq!(parse_proc_status_rss_anon("RssAnon:\t12 MB\n"), None);
    }

    #[test]
    fn reads_this_process_and_rejects_pid_zero() {
        assert_eq!(read_process_footprint(0), None);
        let expected = if cfg!(target_os = "macos") {
            ProcessFootprintMeasure::PhysFootprint
        } else if cfg!(windows) {
            ProcessFootprintMeasure::PrivateUsage
        } else {
            ProcessFootprintMeasure::RssAnon
        };
        let own = read_process_footprint(std::process::id()).expect("own footprint");
        assert_eq!(own.measure, expected);
        assert!(own.bytes > 0);
        assert_eq!(read_own_footprint().measure, expected);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_physical_footprint_is_read_and_not_the_resident_size() {
        for bytes in [0, 9_007_199_254_740_993] {
            let usage = libproc::pid_rusage::RUsageInfoV2 {
                ri_phys_footprint: bytes,
                ri_resident_size: 88_000,
                ..Default::default()
            };
            assert_eq!(phys_footprint(&usage).bytes, bytes);
        }
    }

    #[cfg(windows)]
    #[test]
    fn private_usage_is_read_and_not_the_working_set() {
        for bytes in [0, 9_007_199_254_740_993] {
            let mut counters = winsafe::PROCESS_MEMORY_COUNTERS_EX::default();
            counters.PrivateUsage = bytes;
            counters.WorkingSetSize = 90_000;
            counters.PagefileUsage = 80_000;
            assert_eq!(private_usage(&counters).bytes, bytes as u64);
        }
    }
}
