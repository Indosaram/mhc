use crate::session_threads::{spawn_timeout, TimeoutGuard};
use portable_pty::ChildKiller;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug)]
struct RecorderKiller {
    signalled: Sender<()>,
}

impl RecorderKiller {
    fn new(signalled: Sender<()>) -> Self {
        Self { signalled }
    }
}

impl ChildKiller for RecorderKiller {
    fn kill(&mut self) -> std::io::Result<()> {
        let _ = self.signalled.send(());
        Ok(())
    }

    fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
        Box::new(Self {
            signalled: self.signalled.clone(),
        })
    }
}

fn armed_deadline(timeout: Duration, finished: bool, signalled: Sender<()>) -> TimeoutGuard {
    spawn_timeout(
        timeout,
        Arc::new(AtomicBool::new(finished)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        None,
        Box::new(RecorderKiller::new(signalled)),
    )
}

#[test]
fn dropping_an_armed_deadline_releases_it_without_firing() {
    let (signalled, signals) = mpsc::channel();
    let guard = armed_deadline(Duration::from_secs(30), false, signalled);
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
    let guard = armed_deadline(Duration::from_millis(50), false, signalled);

    guard.detach();

    signals
        .recv_timeout(Duration::from_secs(5))
        .expect("a detached deadline never signalled the child");
}

#[test]
fn a_finished_child_suppresses_the_deadline() {
    let (signalled, signals) = mpsc::channel();
    let guard = armed_deadline(Duration::from_millis(50), true, signalled);

    guard.detach();

    // The thread drops the recorder as it exits, so the outcome distinguishes all three cases:
    // a signal, a silent exit that observed `finished`, and a thread that never left the wait.
    match signals.recv_timeout(Duration::from_secs(5)) {
        Err(mpsc::RecvTimeoutError::Disconnected) => {}
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("the deadline thread never exited"),
        Ok(()) => panic!("the deadline signalled a finished child"),
    }
}
