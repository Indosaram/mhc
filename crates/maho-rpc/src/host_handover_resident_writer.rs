//! The process that holds a retained session resident (senpi#6190). A host records each retained
//! session it has open, stamped with this writer, so the next host on the endpoint can restore it
//! after a crash; while that writer is still alive (a generation handoff's draining predecessor) the
//! session is not its successor's to reopen - the predecessor parks it, and the unstamped park is
//! what the successor consumes. Liveness follows the session writer claims: same host, live pid, same
//! boot and start time. Setting the clock moves the boot instant, so that alone ends no writer.

use maho_core::schedule::runner_lease::{
    BOOT_INSTANT_TOLERANCE_MS, Boot, same_process, same_process_start,
};
use maho_core::session_writer_claims::WriterProbes;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResidentWriter {
    pub host: String,
    pub pid: u32,
    pub boot_at_ms: u64,
    pub process_started_at_ms: u64,
    /// The Linux boot the writer runs in (`WriterProbes::boot_id`); older records do not hold it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
}

pub fn current_resident_writer(probes: &dyn WriterProbes) -> ResidentWriter {
    let (pid, process_started_at_ms) = probes.own();
    ResidentWriter {
        host: probes.host(),
        pid,
        boot_at_ms: probes.boot_at_ms(),
        process_started_at_ms,
        boot_id: probes.boot_id(),
    }
}

pub fn is_resident_writer(value: &Value) -> bool {
    let Some(record) = value.as_object() else {
        return false;
    };
    record.get("host").is_some_and(Value::is_string)
        && record
            .get("pid")
            .and_then(Value::as_u64)
            .is_some_and(|p| u32::try_from(p).is_ok())
        && record.get("bootAtMs").is_some_and(Value::is_number)
        && record
            .get("processStartedAtMs")
            .is_some_and(Value::is_number)
        && record.get("bootId").is_none_or(Value::is_string)
}

/// Whether the live pid of `writer` is still that writer, given its start time read now.
fn is_writer(writer: &ResidentWriter, observed: Boot<'_>, started_at_ms: Option<u64>) -> bool {
    let recorded = Boot {
        at_ms: writer.boot_at_ms,
        id: writer.boot_id.as_deref(),
    };
    let Some(started_at_ms) = started_at_ms else {
        return recorded.is_same(&observed);
    };
    if same_process(
        (recorded, writer.process_started_at_ms),
        (observed, started_at_ms),
        BOOT_INSTANT_TOLERANCE_MS,
    ) {
        return true;
    }
    // macOS and Windows have no boot id, but keep a process start as the wall clock of that moment: setting
    // the clock moves the boot instant only, and a later process with this pid has another start.
    (recorded.id.is_none() || observed.id.is_none())
        && same_process_start(writer.process_started_at_ms, started_at_ms)
}

/// A liveness probe for one reopen watch, which polls: a writer found gone stays gone, and a live
/// pid's start time is read once. A writer on another host cannot be probed from here, so it is
/// never displaced.
pub struct ResidentWriterProbe<'a> {
    probes: &'a dyn WriterProbes,
    gone: HashSet<String>,
    verified: HashSet<String>,
}

impl<'a> ResidentWriterProbe<'a> {
    pub fn new(probes: &'a dyn WriterProbes) -> Self {
        Self {
            probes,
            gone: HashSet::new(),
            verified: HashSet::new(),
        }
    }

    pub async fn is_alive(&mut self, writer: &ResidentWriter) -> bool {
        let key = format!(
            "{}:{}:{}",
            writer.host, writer.pid, writer.process_started_at_ms
        );
        if self.gone.contains(&key) {
            return false;
        }
        if writer.host != self.probes.host() {
            return true;
        }
        if !self.probes.pid_alive(writer.pid) {
            self.gone.insert(key);
            return false;
        }
        if self.verified.contains(&key) {
            return true;
        }
        let started_at_ms = self.probes.read_process_start_ms(writer.pid).await;
        let boot_id = self.probes.boot_id();
        let observed = Boot {
            at_ms: self.probes.boot_at_ms(),
            id: boot_id.as_deref(),
        };
        if !is_writer(writer, observed, started_at_ms) {
            self.gone.insert(key);
            return false;
        }
        self.verified.insert(key);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct MockProbes {
        host: String,
        boot: u64,
        own: (u32, u64),
        alive: AtomicBool,
        start_reads: AtomicUsize,
        observed_start: Option<u64>,
        boot_id: Option<&'static str>,
    }

    #[async_trait::async_trait]
    impl WriterProbes for MockProbes {
        fn pid_alive(&self, _pid: u32) -> bool {
            self.alive.load(Ordering::SeqCst)
        }

        async fn read_process_start_ms(&self, _pid: u32) -> Option<u64> {
            self.start_reads.fetch_add(1, Ordering::SeqCst);
            self.observed_start
        }

        fn boot_at_ms(&self) -> u64 {
            self.boot
        }

        fn host(&self) -> String {
            self.host.clone()
        }

        fn own(&self) -> (u32, u64) {
            self.own
        }

        fn boot_id(&self) -> Option<String> {
            self.boot_id.map(str::to_owned)
        }
    }

    #[test]
    fn shape_validation_and_current_writer_match_schema() {
        let probes = MockProbes {
            host: "box-a".into(),
            boot: 1_000_000,
            own: (42, 1_005_000),
            alive: AtomicBool::new(true),
            start_reads: AtomicUsize::new(0),
            observed_start: Some(1_005_000),
            boot_id: None,
        };
        let writer = current_resident_writer(&probes);
        let wire = serde_json::to_value(&writer).expect("json");
        assert!(is_resident_writer(&wire));
        assert_eq!(wire.get("bootId"), None);
        assert!(!is_resident_writer(&json!([])));
        assert!(!is_resident_writer(&json!({"host": "a", "pid": 1.5})));
    }

    #[tokio::test]
    async fn probe_caches_verification_remembers_gone_and_keeps_remote_writers() {
        let probes = MockProbes {
            host: "box-a".into(),
            boot: 1_000_000,
            own: (42, 1_005_000),
            alive: AtomicBool::new(true),
            start_reads: AtomicUsize::new(0),
            observed_start: Some(1_005_000),
            boot_id: None,
        };
        let mut probe = ResidentWriterProbe::new(&probes);
        let local = current_resident_writer(&probes);
        assert!(probe.is_alive(&local).await);
        assert!(probe.is_alive(&local).await);
        assert_eq!(probes.start_reads.load(Ordering::SeqCst), 1);

        // Once dead, stays gone even if pid_alive flips back.
        probes.alive.store(false, Ordering::SeqCst);
        assert!(!probe.is_alive(&local).await);
        probes.alive.store(true, Ordering::SeqCst);
        assert!(!probe.is_alive(&local).await);

        let remote = ResidentWriter {
            host: "box-b".into(),
            ..local
        };
        assert!(probe.is_alive(&remote).await);
    }

    #[tokio::test]
    async fn recycled_pid_with_distant_start_time_is_gone() {
        let probes = MockProbes {
            host: "box-a".into(),
            boot: 1_000_000,
            own: (42, 1_005_000),
            alive: AtomicBool::new(true),
            start_reads: AtomicUsize::new(0),
            observed_start: Some(1_500_000),
            boot_id: None,
        };
        let mut probe = ResidentWriterProbe::new(&probes);
        let stale = current_resident_writer(&probes);
        assert!(!probe.is_alive(&stale).await);
    }

    #[tokio::test]
    async fn a_clock_step_keeps_a_live_writer_and_a_reused_pid_or_a_reboot_does_not() {
        const STEP: u64 = 600_000;
        const BOOT: u64 = 1_000_000;
        const START: u64 = 5_000_000;
        // (boot id recorded, boot id now, start read now, pid alive, expected), after a step of the clock.
        for (recorded, now, start, alive, expected) in [
            // Linux: the start is counted from the boot instant, so it moves with the clock.
            (Some("a"), Some("a"), Some(START + STEP), true, true),
            (Some("a"), Some("a"), Some(START + 3 * STEP), true, false),
            (Some("a"), Some("b"), Some(START + STEP), true, false),
            (Some("a"), Some("a"), Some(START + STEP), false, false),
            (Some("a"), Some("a"), None, true, true),
            // macOS and Windows: no boot id, and the start is a fixed instant.
            (None, None, Some(START), true, true),
            (None, None, Some(START + STEP), true, false),
            (None, None, Some(START), false, false),
        ] {
            let mut probes = MockProbes {
                host: "box-a".into(),
                boot: BOOT,
                own: (42, START),
                alive: AtomicBool::new(alive),
                start_reads: AtomicUsize::new(0),
                observed_start: start,
                boot_id: recorded,
            };
            let wire = serde_json::to_value(current_resident_writer(&probes)).expect("json");
            assert!(is_resident_writer(&wire));
            let writer: ResidentWriter = serde_json::from_value(wire).expect("writer");
            probes.boot += STEP;
            probes.boot_id = now;
            assert_eq!(
                ResidentWriterProbe::new(&probes).is_alive(&writer).await,
                expected,
                "recorded {recorded:?}, now {now:?}, start {start:?}, alive {alive}"
            );
        }
    }
}
