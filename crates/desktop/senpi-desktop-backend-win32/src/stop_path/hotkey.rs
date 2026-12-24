//! One armed lifetime of the kill switch, on the listener thread:
//! `RegisterHotKey` with a null window posts `WM_HOTKEY` to this thread's
//! queue, and a `MsgWaitForMultipleObjects` loop drains the queue and beats
//! every 500 ms while the chord is armed. A chord that is registered
//! elsewhere is watched by a keyboard hook ([`super::hook`]) until it can be
//! registered here.

use std::time::{Duration, Instant};

use senpi_desktop_safety::HEARTBEAT_INTERVAL_MS;
use windows_sys::Win32::Foundation::{GetLastError, ERROR_HOTKEY_ALREADY_REGISTERED, WAIT_FAILED};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    MsgWaitForMultipleObjects, PeekMessageW, PostThreadMessageW, MSG, PM_NOREMOVE, PM_REMOVE,
    QS_ALLINPUT, WM_APP, WM_HOTKEY,
};

use super::chord::{Hotkey, MOD_NOREPEAT};
use super::hook::{self, ChordHook};
use super::listener::Shared;

/// `stopReason` when another registration (any process) holds the chord and
/// Win32 also refused the keyboard hook.
const CHORD_TAKEN: &str = "hotkey-chord-taken";
/// `stopReason` when `RegisterHotKey` refused for any other reason.
pub(crate) const REGISTRATION_FAILED: &str = "hotkey-registration-failed";

/// The registration id (applications use 0x0000..=0xBFFF).
const HOTKEY_ID: i32 = 0x5E01;
/// Posted by the owner to wake the loop for a restart or shutdown request.
const WM_WAKE: u32 = WM_APP + 0x5E;
const HEARTBEAT: Duration = Duration::from_millis(HEARTBEAT_INTERVAL_MS);

/// How one armed lifetime ended.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Run {
    /// The chord could be neither registered nor watched.
    Refused,
    /// The wait failed while armed.
    Died,
    /// The owner asked for a new registration (a new chord or a retry).
    Restart,
    /// The owner dropped the listener.
    Shutdown,
}

/// Forces this thread's message queue into existence (the first
/// `PeekMessageW` creates it) and publishes the thread id, so a wake the
/// owner posts afterwards always lands.
pub(super) fn create_queue(shared: &Shared) {
    peek_queue();
    // SAFETY: [FFI] no arguments.
    let thread_id = unsafe { GetCurrentThreadId() };
    shared.update(|control| control.thread_id = Some(thread_id));
}

/// Looks at this thread's queue without removing a message, which also runs
/// the hook calls waiting for this thread.
pub(super) fn peek_queue() {
    let mut message = MSG::default();
    // SAFETY: [FFI] `message` is a valid out slot; a null window selects this
    // thread's messages, and PM_NOREMOVE leaves the queue untouched.
    unsafe { PeekMessageW(&raw mut message, std::ptr::null_mut(), 0, 0, PM_NOREMOVE) };
}

/// Wakes the listener thread's wait. A refused post means the thread has
/// already exited; the request itself travels in the shared control state.
pub(super) fn wake(thread_id: Option<u32>) {
    if let Some(thread_id) = thread_id {
        // SAFETY: [FFI] scalar arguments; Win32 validates the thread id.
        let _posted = unsafe { PostThreadMessageW(thread_id, WM_WAKE, 0, 0) };
    }
}

/// This thread's `RegisterHotKey` registration, released when it drops.
struct Registration;

impl Registration {
    /// # Errors
    /// The Win32 error code of the refusal.
    fn new(hotkey: Hotkey) -> Result<Self, u32> {
        // SAFETY: [FFI] a null window binds the hotkey to this thread's queue;
        // the rest are scalars.
        let registered = unsafe {
            RegisterHotKey(
                std::ptr::null_mut(),
                HOTKEY_ID,
                hotkey.modifiers | MOD_NOREPEAT,
                hotkey.vk,
            )
        };
        if registered == 0 {
            // SAFETY: [FFI] read immediately after the failed call.
            return Err(unsafe { GetLastError() });
        }
        Ok(Self)
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        // SAFETY: [FFI] releases the registration this thread made; a failure
        // leaves nothing to clean up (the thread's hotkeys die with it).
        unsafe { UnregisterHotKey(std::ptr::null_mut(), HOTKEY_ID) };
    }
}

/// What reports the chord to this thread.
enum Armed {
    Registered { _held: Registration },
    Hooked(ChordHook),
}

impl Armed {
    /// # Errors
    /// The `stopReason` when nothing can report the chord.
    fn new(hotkey: Hotkey) -> Result<Self, &'static str> {
        match Registration::new(hotkey) {
            Ok(registration) => Ok(Self::Registered {
                _held: registration,
            }),
            Err(ERROR_HOTKEY_ALREADY_REGISTERED) => ChordHook::install(hotkey)
                .map(Self::Hooked)
                .ok_or(CHORD_TAKEN),
            Err(_) => Err(REGISTRATION_FAILED),
        }
    }

    /// Whether the chord is still reported. A hook gives way to a registration
    /// as soon as the chord is free, and is renewed until then.
    fn holds(&mut self, hotkey: Hotkey) -> bool {
        match self {
            Self::Registered { .. } => true,
            Self::Hooked(hook) => {
                if let Ok(registration) = Registration::new(hotkey) {
                    *self = Self::Registered {
                        _held: registration,
                    };
                    return true;
                }
                hook.renew()
            }
        }
    }
}

/// Arms `hotkey`, runs the wait loop while it holds, and disarms it. The
/// `Global` path is live exactly while armed.
pub(super) fn run(shared: &Shared, hotkey: Hotkey) -> Run {
    if let Some(exit) = pending(shared) {
        return exit;
    }
    let mut armed = match Armed::new(hotkey) {
        Ok(armed) => armed,
        Err(reason) => {
            shared.settled(Some(reason));
            return Run::Refused;
        }
    };
    shared.settled(None);
    let exit = pump(shared, hotkey, &mut armed);
    drop(armed);
    shared.unregistered();
    exit
}

/// A restart or shutdown request, consuming the restart flag.
fn pending(shared: &Shared) -> Option<Run> {
    let mut control = shared.control.lock();
    if control.shutdown {
        return Some(Run::Shutdown);
    }
    std::mem::take(&mut control.restart).then_some(Run::Restart)
}

fn pump(shared: &Shared, hotkey: Hotkey, armed: &mut Armed) -> Run {
    let mut next_beat = Instant::now() + HEARTBEAT;
    loop {
        if let Some(exit) = pending(shared) {
            return exit;
        }
        let now = Instant::now();
        if now >= next_beat {
            // Without a beat the path goes stale and input is refused until a
            // later turn can watch the chord again.
            if armed.holds(hotkey) {
                shared.heartbeat();
            }
            next_beat = now + HEARTBEAT;
        }
        let timeout =
            u32::try_from(next_beat.saturating_duration_since(now).as_millis()).unwrap_or(u32::MAX);
        // SAFETY: [FFI] no handles (count 0, null array); wakes on any new
        // message for this thread or after `timeout` ms.
        let woke =
            unsafe { MsgWaitForMultipleObjects(0, std::ptr::null(), 0, timeout, QS_ALLINPUT) };
        if woke == WAIT_FAILED {
            return Run::Died;
        }
        drain(shared);
    }
}

/// Removes every queued message, which also runs the keyboard hook; a
/// `WM_HOTKEY` for this registration or a chord the hook saw latches the
/// supervisor.
fn drain(shared: &Shared) {
    let mut message = MSG::default();
    // SAFETY: [FFI] `message` is a valid out slot; a null window selects all
    // of this thread's messages.
    while unsafe { PeekMessageW(&raw mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
        if message.message == WM_HOTKEY && i32::try_from(message.wParam) == Ok(HOTKEY_ID) {
            shared.chord_pressed();
        }
    }
    if hook::take_pressed() {
        shared.chord_pressed();
    }
}
