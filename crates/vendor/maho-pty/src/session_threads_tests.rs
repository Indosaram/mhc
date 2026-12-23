use crate::session_threads::spawn_timeout;
#[cfg(unix)]
use crate::session_threads::{drain_step, DrainStep, DRAIN_LIMIT, DRAIN_QUIET, TERMINATE_GRACE};
#[cfg(unix)]
use crate::signals::Stopping;
use std::sync::mpsc;
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

#[test]
fn dropping_an_armed_deadline_releases_it_without_firing() {
    let (signalled, signals) = mpsc::channel();
    let guard = spawn_timeout(Duration::from_secs(30), move || {
        let _ = signalled.send(());
    });
    let (released, release_seen) = mpsc::channel();
    std::thread::spawn(move || {
        drop(guard);
        let _ = released.send(());
    });

    release_seen
        .recv_timeout(Duration::from_secs(2))
        .expect("dropping an armed deadline waited for the whole timeout");
    assert!(
        signals.try_recv().is_err(),
        "the released deadline still signalled the child"
    );
}

#[test]
fn a_detached_deadline_still_signals_the_child() {
    let (signalled, signals) = mpsc::channel();
    let guard = spawn_timeout(Duration::from_millis(50), move || {
        let _ = signalled.send(());
    });

    guard.detach();

    signals
        .recv_timeout(Duration::from_secs(5))
        .expect("a detached deadline never signalled the child");
}

#[cfg(unix)]
#[test]
fn a_held_terminal_is_given_up_when_quiet_and_at_the_latest_at_the_limit() {
    let exited = Instant::now();
    let step = |after: Duration, last_output: Option<Duration>| {
        let last_output = last_output.map(|offset| exited + offset);
        drain_step(exited + after, exited, last_output, Stopping::default(), || true)
    };
    let moment = Duration::from_millis(1);

    assert_eq!(step(Duration::ZERO, None), DrainStep::Wait(DRAIN_QUIET));
    assert_eq!(step(DRAIN_QUIET, None), DrainStep::GiveUp);
    // New output starts the quiet time again, but never past the limit.
    assert_eq!(step(DRAIN_QUIET, Some(moment)), DrainStep::Wait(moment));
    assert_eq!(
        step(DRAIN_LIMIT - moment, Some(DRAIN_LIMIT - moment)),
        DrainStep::Wait(moment)
    );
    assert_eq!(step(DRAIN_LIMIT, Some(DRAIN_LIMIT)), DrainStep::GiveUp);
}

#[cfg(unix)]
#[test]
fn leftovers_of_a_stopped_command_are_killed_after_the_grace() {
    let exited = Instant::now();
    let step = |after: Duration, stopping: Stopping, leftovers: bool| {
        drain_step(exited + after, exited, None, stopping, || leftovers)
    };
    let terminated = Stopping {
        terminated_at: Some(exited),
        killed_at: None,
    };
    let killed = Stopping {
        terminated_at: Some(exited),
        killed_at: Some(exited + TERMINATE_GRACE),
    };

    // Only a stranger holds the terminal.
    assert_eq!(step(DRAIN_QUIET, terminated, false), DrainStep::GiveUp);
    assert_eq!(step(DRAIN_QUIET, terminated, true), DrainStep::Wait(DRAIN_QUIET));
    assert_eq!(step(TERMINATE_GRACE, terminated, true), DrainStep::Kill);
    assert_eq!(step(TERMINATE_GRACE, killed, true), DrainStep::Wait(DRAIN_QUIET));
    assert_eq!(
        step(TERMINATE_GRACE + DRAIN_LIMIT, killed, true),
        DrainStep::GiveUp
    );
}
