//! Port of senpi `cli/session-opening.ts`.
//!
//! Startup admission before loading/migrating/running an existing session (senpi#5756, #6059),
//! plus interactive post-open foreign holder warning (`prepare_session_opening`).

use std::future::Future;
use std::pin::Pin;

use maho_core::foreign_session_holders::{
    CheckSessionHoldersOutcome, CheckedSessionHolder, SESSION_HOLDER_LOOKUP_FAILED,
    check_session_holders, describe_session_holders, host_attach_socket,
    session_holders_from_holders, session_id_from_file, stop_session_holders, take_over_refusal,
};
use maho_core::project_trust::AppMode;
use maho_core::schedule::native_probes::NativeProbes;
use maho_rpc::session_held::HostGenerationProbes;

pub(crate) fn native_holder_probes() -> Option<NativeProbes> {
    NativeProbes::new(std::sync::Arc::new(|| {
        jiff::Timestamp::now().as_millisecond().max(0) as u64
    }))
    .ok()
}

/// A live session on this machine's multi-session host that the terminal attaches to instead of opening it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostAttachTarget {
    pub socket: String,
    pub session_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartupAdmission {
    Open,
    Cancelled,
    Refused,
    Attach(HostAttachTarget),
}

/// Exit code of a startup refused because another live process holds the session.
/// The schedule runner reads it to leave the occurrence pending instead of failing it (senpi#5756).
pub const SESSION_HELD_EXIT_CODE: i32 = 76;

const RETRY: &str = "then open it again";

pub type ConfirmFuture<'a> = Pin<Box<dyn Future<Output = bool> + 'a>>;
pub type LookupHoldersFuture<'a> = Pin<Box<dyn Future<Output = CheckSessionHoldersOutcome> + 'a>>;
pub type StopHoldersFuture<'a> = Pin<Box<dyn Future<Output = Result<bool, String>> + 'a>>;
pub type StopHoldersFn<'a> =
    &'a mut dyn FnMut(String, Vec<CheckedSessionHolder>) -> StopHoldersFuture<'a>;

pub struct StartupAdmissionIo<'a> {
    pub can_ask: bool,
    pub confirm: &'a mut dyn FnMut(String) -> ConfirmFuture<'a>,
    pub err: &'a mut dyn FnMut(&str),
    pub can_attach: bool,
    pub lookup: Option<&'a mut dyn FnMut(String) -> LookupHoldersFuture<'a>>,
    pub stop: Option<StopHoldersFn<'a>>,
}

/// Startup admission for a session another live process holds (senpi#5756, #6059): opening it
/// would start a second run of the same session. Without a person to ask it is refused with the
/// holder named; on a terminal the person chooses to cancel or to take over.
pub async fn admit_startup_session(
    session_file: Option<&str>,
    io: &mut StartupAdmissionIo<'_>,
) -> StartupAdmission {
    let Some(session_file) = session_file else {
        return StartupAdmission::Open;
    };
    let check = if let Some(lookup) = io.lookup.as_mut() {
        lookup(session_file.to_owned()).await
    } else if let Some(native) = native_holder_probes() {
        let probes = HostGenerationProbes::from_process_env(&native);
        check_session_holders(session_file, &probes).await
    } else {
        CheckSessionHoldersOutcome::LookupFailed
    };
    let holders = match check {
        CheckSessionHoldersOutcome::LookupFailed => {
            (io.err)(&format!(
                "\x1b[33mWarning: {SESSION_HOLDER_LOOKUP_FAILED}\x1b[39m"
            ));
            return StartupAdmission::Open;
        }
        CheckSessionHoldersOutcome::Holders(holders) => holders,
    };
    if holders.is_empty() {
        return StartupAdmission::Open;
    }
    let socket = if io.can_ask && io.can_attach {
        host_attach_socket(&holders)
    } else {
        None
    };
    let session_id = match &socket {
        Some(_) => session_id_from_file(session_file).ok().flatten(),
        None => None,
    };
    if let (Some(socket), Some(session_id)) = (socket, session_id) {
        return StartupAdmission::Attach(HostAttachTarget { socket, session_id });
    }
    let bare_holders = session_holders_from_holders(&holders);
    let held =
        maho_core::foreign_session_holders::held_session_refusal(session_file, &bare_holders);
    let refusal = take_over_refusal(&holders, Some(RETRY));
    if !io.can_ask || refusal.is_some() {
        // The shared sentence already says to quit it there; only a reason take-over is not offered adds to it.
        let tail = refusal
            .map(|refusal| format!(" {refusal}"))
            .unwrap_or_default();
        (io.err)(&format!("\x1b[31mNot opened: {held}{tail}\x1b[39m"));
        return StartupAdmission::Refused;
    }
    if !(io.confirm)(format!("{held}\nTake over (stop it there)?")).await {
        (io.err)(&format!(
            "Not opened: the session is open in another process ({}).",
            describe_session_holders(&bare_holders)
        ));
        return StartupAdmission::Cancelled;
    }
    (io.err)(&format!(
        "Stopping the other process ({})...",
        describe_session_holders(&bare_holders)
    ));
    let stop_result = if let Some(stop) = io.stop.as_mut() {
        stop(session_file.to_owned(), holders).await
    } else if let Some(native) = native_holder_probes() {
        let probes = HostGenerationProbes::from_process_env(&native);
        Ok(stop_session_holders(session_file, &holders, &probes, None).await)
    } else {
        Err("Failed to initialize process probes".to_owned())
    };
    match stop_result {
        Err(error) => {
            (io.err)(&format!(
                "\x1b[31mNot opened: could not stop the other process ({error}).\x1b[39m"
            ));
            StartupAdmission::Refused
        }
        Ok(false) => {
            (io.err)(&format!(
                "\x1b[31mNot opened: the session is still open in another process; quit it there, {RETRY}.\x1b[39m"
            ));
            StartupAdmission::Refused
        }
        Ok(true) => StartupAdmission::Open,
    }
}

/// senpi `prepareSessionOpening`. `warn` receives the coloured `Warning: ...` line that senpi
/// prints with `console.error`.
pub async fn prepare_session_opening<F, Fut>(
    mode: AppMode,
    holder_warning: F,
    warn: &mut dyn FnMut(&str),
) where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Option<String>>,
{
    if mode != AppMode::Interactive {
        return;
    }
    if let Some(warning) = holder_warning().await {
        warn(&format!("\x1b[33mWarning: {warning}\x1b[39m"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(mode: AppMode, warning: Option<&str>) -> (Vec<String>, bool) {
        let mut lines = Vec::new();
        let mut asked = false;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        runtime.block_on(prepare_session_opening(
            mode,
            || {
                asked = true;
                std::future::ready(warning.map(str::to_owned))
            },
            &mut |line: &str| lines.push(line.to_owned()),
        ));
        (lines, asked)
    }

    #[test]
    fn an_interactive_launch_prints_the_holder_warning() {
        let (lines, asked) = run(AppMode::Interactive, Some("pid 7 holds this session"));
        assert!(asked);
        assert_eq!(lines, ["\x1b[33mWarning: pid 7 holds this session\x1b[39m"]);
        assert!(run(AppMode::Interactive, None).0.is_empty());
    }

    #[test]
    fn other_modes_never_look_up_holders() {
        for mode in [AppMode::Print, AppMode::Json, AppMode::Rpc] {
            let (lines, asked) = run(mode, Some("ignored"));
            assert!(!asked);
            assert!(lines.is_empty());
        }
    }

    /// T7: the CLI line and the TUI line for the same holder set must be the SAME formatter's output,
    /// so the two surfaces cannot drift. The interactive crate routes through the same function.
    #[tokio::test]
    async fn a_held_refusal_is_one_shared_vocabulary() {
        use maho_core::session_holder_records::SessionHolder;

        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("sess.jsonl");
        std::fs::write(&file, r#"{"type":"session","id":"sess-abc","cwd":"/work"}"#)
            .expect("write");
        let file_str = file.to_string_lossy().into_owned();
        let holders = vec![CheckedSessionHolder {
            holder: SessionHolder {
                pid: 4242,
                cwd: Some("/work".into()),
                host_socket: None,
                host_instance: None,
            },
            unproven: false,
        }];
        let bare = session_holders_from_holders(&holders);
        let shared = maho_core::foreign_session_holders::held_session_refusal(&file_str, &bare);

        // The CLI refusal, through the real admission, must contain the shared sentence verbatim.
        let mut errors: Vec<String> = Vec::new();
        {
            let mut confirm = |_: String| -> ConfirmFuture<'_> { Box::pin(async { true }) };
            let held = holders.clone();
            let mut lookup = |_: String| -> LookupHoldersFuture<'_> {
                let held = held.clone();
                Box::pin(async move { CheckSessionHoldersOutcome::Holders(held) })
            };
            let mut err = |line: &str| errors.push(line.to_owned());
            let mut io = StartupAdmissionIo {
                can_ask: false,
                confirm: &mut confirm,
                err: &mut err,
                can_attach: false,
                lookup: Some(&mut lookup),
                stop: None,
            };
            assert_eq!(
                admit_startup_session(Some(&file_str), &mut io).await,
                StartupAdmission::Refused
            );
        }
        let cli_line = errors.first().expect("one refusal line").clone();
        assert!(
            cli_line.contains(&shared),
            "CLI must use the shared sentence: {cli_line}"
        );
        assert!(
            cli_line.contains("host session close"),
            "CLI must offer the remedy: {cli_line}"
        );
        assert!(
            !cli_line.contains("--attach"),
            "the remedy must not be --attach: {cli_line}"
        );

        // The exit code keeps the documented value now that only one definition exists.
        assert_eq!(SESSION_HELD_EXIT_CODE, 76);
    }

    #[tokio::test]
    async fn admits_refuses_attaches_and_takes_over_held_sessions() {
        use maho_core::session_holder_records::SessionHolder;

        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("sess.jsonl");
        std::fs::write(&file, r#"{"type":"session","id":"sess-abc","cwd":"/work"}"#)
            .expect("write");
        let file_str = file.to_string_lossy().into_owned();

        let held_holder = CheckedSessionHolder {
            holder: SessionHolder {
                pid: 9001,
                cwd: Some("/work".into()),
                host_socket: None,
                host_instance: None,
            },
            unproven: false,
        };

        // Non-interactive refuses held sessions with stderr explanation.
        let mut errors = Vec::new();
        {
            let mut confirm = |_: String| -> ConfirmFuture<'_> { Box::pin(async { true }) };
            let mut lookup = |_: String| -> LookupHoldersFuture<'_> {
                let h = held_holder.clone();
                Box::pin(async move { CheckSessionHoldersOutcome::Holders(vec![h]) })
            };
            let mut err = |line: &str| errors.push(line.to_owned());
            let mut io = StartupAdmissionIo {
                can_ask: false,
                confirm: &mut confirm,
                err: &mut err,
                can_attach: false,
                lookup: Some(&mut lookup),
                stop: None,
            };
            assert_eq!(
                admit_startup_session(Some(&file_str), &mut io).await,
                StartupAdmission::Refused
            );
        }
        assert!(errors.iter().any(|l| l.contains("pid 9001")));

        // Multi-session host holder attaches when interactive & can_attach.
        let host_holder = CheckedSessionHolder {
            holder: SessionHolder {
                pid: 9002,
                cwd: Some("/work".into()),
                host_socket: Some("/tmp/rpc.sock".into()),
                host_instance: Some("inst-1".into()),
            },
            unproven: false,
        };
        let mut errors = Vec::new();
        let mut confirm = |_: String| -> ConfirmFuture<'_> { Box::pin(async { true }) };
        let mut lookup = |_: String| -> LookupHoldersFuture<'_> {
            let h = host_holder.clone();
            Box::pin(async move { CheckSessionHoldersOutcome::Holders(vec![h]) })
        };
        let mut err = |line: &str| errors.push(line.to_owned());
        let mut io = StartupAdmissionIo {
            can_ask: true,
            confirm: &mut confirm,
            err: &mut err,
            can_attach: true,
            lookup: Some(&mut lookup),
            stop: None,
        };
        assert_eq!(
            admit_startup_session(Some(&file_str), &mut io).await,
            StartupAdmission::Attach(HostAttachTarget {
                socket: "/tmp/rpc.sock".into(),
                session_id: "sess-abc".into(),
            })
        );
    }
    /// T4: startup admission must run on REAL generation evidence. The holder below is alive but its
    /// process identity cannot be proven, which is the only case generation evidence exists for. The
    /// probe is the production `HostGenerationProbes` and the read is the production
    /// `check_session_holders`, so the decision comes from the daemon directory on disk.
    #[tokio::test]
    async fn ended_generation_lease_does_not_refuse_startup() {
        use maho_core::schedule::Result as ScheduleResult;
        use maho_core::schedule::runner_lease::ProcessProbes;
        use maho_core::schedule::store::RunnerIdentity;
        use maho_rpc::host_daemon_paths::host_daemon_directory_paths;
        use maho_rpc::session_held::HostGenerationProbes;

        /// An alive holder whose start time cannot be read: the unprovable case, with identity fixed
        /// so the lease is never mistaken for this process.
        struct Unprovable;
        #[async_trait::async_trait]
        impl ProcessProbes for Unprovable {
            fn own_identity(&self) -> RunnerIdentity {
                RunnerIdentity {
                    pid: u32::MAX,
                    process_started_at_ms: 1,
                }
            }
            fn boot_at_ms(&self) -> u64 {
                1_000
            }
            fn now(&self) -> u64 {
                2_000
            }
            fn pid_alive(&self, _: u32) -> ScheduleResult<bool> {
                Ok(true)
            }
            fn delivery_group_alive(&self, _: u32) -> ScheduleResult<bool> {
                Ok(false)
            }
            async fn process_start_ms(&self, _: u32) -> ScheduleResult<Option<u64>> {
                Ok(None)
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("sess.jsonl");
        std::fs::write(&file, r#"{"type":"session","id":"sess-gen","cwd":"/work"}"#)
            .expect("write");
        let file_str = file.to_string_lossy().into_owned();

        // The daemon directory an endpoint leaves behind: endpoint.json exists, the generation's own
        // directory decides whether that generation is alive or gone.
        let daemon_dir = dir.path().join("daemon");
        std::fs::create_dir_all(&daemon_dir).expect("daemon dir");
        let paths = host_daemon_directory_paths(&daemon_dir);
        std::fs::write(&paths.endpoint_file, "{}").expect("endpoint");
        let generation_dir = paths.generations_dir.join("gen-1");

        let holders = file.parent().expect("parent").join("session-holders").join(
            maho_core::schedule::runner_lease::encode_session_id("sess-gen"),
        );
        std::fs::create_dir_all(&holders).expect("holders");
        let lease = serde_json::json!({
            "pid": 4242,
            "bootAtMs": 1_000,
            "processStartedAtMs": 5_000,
            "cwd": "/work",
            "token": "gen-evidence",
            "host_instance": "gen-1",
            "host_daemon_dir": daemon_dir.to_string_lossy(),
        });
        std::fs::write(
            holders.join("4242.json"),
            serde_json::to_string(&lease).expect("lease json"),
        )
        .expect("lease");

        let inner = Unprovable;
        let probes = HostGenerationProbes {
            inner: &inner,
            env: std::collections::HashMap::new(),
        };

        /// Drive the real admission decision with the real holder read for one probe.
        async fn admit_with(
            file: &str,
            probes: &HostGenerationProbes<'_, Unprovable>,
        ) -> StartupAdmission {
            let mut errors: Vec<String> = Vec::new();
            let mut confirm = |_: String| -> ConfirmFuture<'_> { Box::pin(async { true }) };
            let mut lookup = |path: String| -> LookupHoldersFuture<'_> {
                Box::pin(async move { check_session_holders(&path, probes).await })
            };
            let mut err = |line: &str| errors.push(line.to_owned());
            let mut io = StartupAdmissionIo {
                can_ask: false,
                confirm: &mut confirm,
                err: &mut err,
                can_attach: false,
                lookup: Some(&mut lookup),
                stop: None,
            };
            admit_startup_session(Some(file), &mut io).await
        }

        // A live generation: the lease stands, so startup is refused.
        std::fs::create_dir_all(&generation_dir).expect("generation dir");
        assert_eq!(
            admit_with(&file_str, &probes).await,
            StartupAdmission::Refused,
            "a lease whose host generation is alive must refuse startup"
        );

        // The generation ends: its directory is gone while the endpoint that recorded it remains.
        std::fs::remove_dir_all(&generation_dir).expect("remove generation dir");
        assert_eq!(
            admit_with(&file_str, &probes).await,
            StartupAdmission::Open,
            "a lease naming an ENDED generation must not refuse startup"
        );
    }
}
