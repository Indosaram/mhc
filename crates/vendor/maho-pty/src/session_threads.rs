use crate::signals::{kill_signal, send_signal};
use portable_pty::ChildKiller;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub(crate) fn spawn_reader(
    mut reader: Box<dyn Read + Send>,
    mut on_chunk: impl FnMut(&[u8]) + Send + 'static,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut buffer = [0_u8; 8192];
        while let Ok(count) = reader.read(&mut buffer) {
            if count == 0 {
                break;
            }
            on_chunk(&buffer[..count]);
        }
        on_chunk(&[]);
    })
}

/// The deadline thread of a session started with a timeout.
///
/// The thread waits on a condition variable instead of sleeping through the whole deadline, so a
/// command that exits early releases it at once instead of leaving a sleeper behind for the rest of
/// the timeout. Dropping the guard cancels the wait and joins the thread; [`TimeoutGuard::detach`]
/// leaves the wait armed, which is what a session dropped before its child was reaped needs: there
/// the deadline thread is the only thing left that can still kill the abandoned child.
pub(crate) struct TimeoutGuard {
    state: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl TimeoutGuard {
    /// Leave the deadline armed after the guard itself is dropped.
    pub(crate) fn detach(mut self) {
        self.handle = None;
    }
}

impl Drop for TimeoutGuard {
    fn drop(&mut self) {
        let Some(handle) = self.handle.take() else {
            return;
        };
        *self.state.0.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.state.1.notify_all();
        let _ = handle.join();
    }
}

pub(crate) fn spawn_timeout(
    timeout: Duration,
    finished: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
    timed_out: Arc<AtomicBool>,
    process_group: Option<i32>,
    mut killer: Box<dyn ChildKiller + Send + Sync>,
) -> TimeoutGuard {
    // `true` means the owner released the deadline; the thread holds its own reference, so a
    // detached guard cannot set it and the deadline still runs its course.
    let state = Arc::new((Mutex::new(false), Condvar::new()));
    let thread_state = Arc::clone(&state);
    let handle = std::thread::spawn(move || {
        let (lock, wake) = &*thread_state;
        let started = Instant::now();
        let released = {
            let mut released = lock.lock().unwrap_or_else(PoisonError::into_inner);
            loop {
                if *released {
                    break true;
                }
                // `wait_timeout` can wake without the timeout elapsing; the deadline is measured
                // from the start, so an early wake only re-arms the remaining time.
                match timeout.checked_sub(started.elapsed()) {
                    Some(left) if !left.is_zero() => {
                        let (guard, _) = wake
                            .wait_timeout(released, left)
                            .unwrap_or_else(PoisonError::into_inner);
                        released = guard;
                    }
                    _ => break false,
                }
            }
        };
        if released || finished.load(Ordering::SeqCst) {
            return;
        }
        timed_out.store(true, Ordering::SeqCst);
        cancelled.store(true, Ordering::SeqCst);
        let _ = send_signal(process_group, kill_signal(), &mut *killer);
    });
    TimeoutGuard {
        state,
        handle: Some(handle),
    }
}
