//! Port of senpi packages/coding-agent/src/core/output-guard.ts.
//!
//! deviation: Rust has no process-global `process.stdout.write` to reassign, so this module owns
//! the process-wide sink maho's own writers use (maho_write_stdout / maho_write_stderr) and applies
//! the same takeover rules to it.

use std::any::Any;
use std::cell::Cell;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

pub const RAW_STDOUT_RETRY_DELAY_MS: u64 = 10;

type HiddenDiagnostic = Arc<dyn Fn(&str) + Send + Sync>;
type WriteSink = Arc<dyn Fn(&str) + Send + Sync>;
type Observer = Arc<dyn Fn() + Send + Sync>;
type ObserverList = Arc<Mutex<Vec<Observer>>>;
type DiagnosticFallback = Arc<dyn Fn(&str) -> String + Send + Sync>;
type PanicHook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Send + Sync + 'static>;

thread_local! {
    static IN_GUARDED_PANIC_HOOK: Cell<bool> = const { Cell::new(false) };
    static HANDLER_ACTIVE: Cell<bool> = const { Cell::new(false) };
}

/// A panic report went to the debug log because the TUI owned the terminal. A panic somebody caught
/// sets it too; [`restore_stderr`] clears it when the TUI ends without unwinding.
static PANIC_REPORT_HIDDEN: AtomicBool = AtomicBool::new(false);

struct StdoutTakeover {
    raw_stdout_write: WriteSink,
    raw_stderr_write: WriteSink,
}

struct StderrTakeover {
    original_stderr_write: WriteSink,
    on_hidden_diagnostic: Option<HiddenDiagnostic>,
    format_hidden_diagnostic_fallback: Option<DiagnosticFallback>,
}

struct VisibleStderrObservation {
    original: WriteSink,
    writer: WriteSink,
    listeners: ObserverList,
}

fn default_stdout_write() -> WriteSink {
    Arc::new(|text: &str| {
        let mut out = std::io::stdout();
        let _ = out.write_all(text.as_bytes());
        let _ = out.flush();
    })
}

fn default_stderr_write() -> WriteSink {
    Arc::new(|text: &str| {
        let mut err = std::io::stderr();
        let _ = err.write_all(text.as_bytes());
        let _ = err.flush();
    })
}

/// While stderr is taken over, the process-wide stderr writer (`maho_tui::process_stdio`, the
/// sink extension crates use for diagnostics) is routed through [`maho_write_stderr`] as well, so
/// no diagnostic reaches the terminal behind the renderer (senpi patches `process.stderr.write`).
fn guarded_process_stderr() -> maho_tui::process_stdio::StreamWrite {
    Arc::new(|text: &str| {
        maho_write_stderr(text);
    })
}

struct OutputGuardState {
    stdout_takeover: Option<StdoutTakeover>,
    stderr_takeover: Option<StderrTakeover>,
    visible_stderr: Option<VisibleStderrObservation>,
}

fn state() -> &'static Mutex<OutputGuardState> {
    static STATE: OnceLock<Mutex<OutputGuardState>> = OnceLock::new();
    STATE.get_or_init(|| {
        Mutex::new(OutputGuardState {
            stdout_takeover: None,
            stderr_takeover: None,
            visible_stderr: None,
        })
    })
}

fn raw_stdout_write() -> WriteSink {
    let guard = state().lock().expect("output guard lock");
    match &guard.stdout_takeover {
        Some(takeover) => Arc::clone(&takeover.raw_stdout_write),
        None => default_stdout_write(),
    }
}

/// Redirect every stdout write to the raw stderr sink (senpi's `takeOverStdout`).
pub fn take_over_stdout() {
    let mut guard = state().lock().expect("output guard lock");
    if guard.stdout_takeover.is_some() {
        return;
    }
    guard.stdout_takeover = Some(StdoutTakeover {
        raw_stdout_write: default_stdout_write(),
        raw_stderr_write: default_stderr_write(),
    });
}

pub fn restore_stdout() {
    let mut guard = state().lock().expect("output guard lock");
    guard.stdout_takeover = None;
}

pub fn is_stdout_taken_over() -> bool {
    state()
        .lock()
        .expect("output guard lock")
        .stdout_takeover
        .is_some()
}

/// Write one chunk to the process stdout sink, honouring an active stdout takeover.
pub fn maho_write_stdout(text: &str) {
    if text.is_empty() {
        return;
    }
    let (sink, taken_over) = {
        let guard = state().lock().expect("output guard lock");
        match &guard.stdout_takeover {
            Some(takeover) => (Arc::clone(&takeover.raw_stderr_write), true),
            None => (default_stdout_write(), false),
        }
    };
    let _ = taken_over;
    sink(text);
}

fn visible_stderr_sink() -> WriteSink {
    let mut guard = state().lock().expect("output guard lock");
    if let Some(observation) = &guard.visible_stderr {
        return Arc::clone(&observation.writer);
    }
    let original = match &guard.stderr_takeover {
        Some(takeover) => Arc::clone(&takeover.original_stderr_write),
        None => default_stderr_write(),
    };
    let listeners: ObserverList = Arc::new(Mutex::new(Vec::new()));
    let writer: WriteSink = {
        let original = Arc::clone(&original);
        let listeners = Arc::clone(&listeners);
        Arc::new(move |text: &str| {
            let notified = listeners
                .lock()
                .map(|listeners| listeners.clone())
                .unwrap_or_default();
            for notify in notified {
                notify();
            }
            original(text);
        })
    };
    guard.visible_stderr = Some(VisibleStderrObservation {
        original,
        writer: Arc::clone(&writer),
        listeners,
    });
    writer
}

/// Observe the visible stderr sink; the returned handle unsubscribes when dropped.
pub fn observe_visible_stderr_writes(listener: Observer) -> StderrObservation {
    visible_stderr_sink();
    let listeners = {
        let guard = state().lock().expect("output guard lock");
        guard
            .visible_stderr
            .as_ref()
            .map(|observation| Arc::clone(&observation.listeners))
    };
    if let Some(listeners) = listeners
        && let Ok(mut listeners) = listeners.lock()
    {
        listeners.push(Arc::clone(&listener));
    }
    StderrObservation { listener }
}

pub struct StderrObservation {
    listener: Observer,
}

impl Drop for StderrObservation {
    fn drop(&mut self) {
        let (remaining, original, writer) = {
            let guard = state().lock().expect("output guard lock");
            let Some(observation) = &guard.visible_stderr else {
                return;
            };
            let mut remaining = 0usize;
            if let Ok(mut listeners) = observation.listeners.lock() {
                listeners.retain(|candidate| !Arc::ptr_eq(candidate, &self.listener));
                remaining = listeners.len();
            }
            (
                remaining,
                Arc::clone(&observation.original),
                Arc::clone(&observation.writer),
            )
        };
        if remaining > 0 {
            return;
        }
        let mut guard = state().lock().expect("output guard lock");
        if let Some(takeover) = guard.stderr_takeover.as_mut()
            && Arc::ptr_eq(&takeover.original_stderr_write, &writer)
        {
            takeover.original_stderr_write = original;
        }
        guard.visible_stderr = None;
    }
}

pub fn take_over_stderr(
    on_hidden_diagnostic: Option<HiddenDiagnostic>,
    format_hidden_diagnostic_fallback: Option<DiagnosticFallback>,
) {
    let mut guard = state().lock().expect("output guard lock");
    if guard.stderr_takeover.is_some() {
        return;
    }
    guard.stderr_takeover = Some(StderrTakeover {
        original_stderr_write: default_stderr_write(),
        on_hidden_diagnostic,
        format_hidden_diagnostic_fallback,
    });
    drop(guard);
    let previous = maho_tui::process_stdio::set_stderr_writer(guarded_process_stderr());
    *process_stderr_before_takeover()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(previous);
    // The default panic hook writes to fd 2 directly; route its report through the same guard.
    let previous_hook = std::panic::take_hook();
    *process_panic_hook_before_takeover()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(previous_hook);
    std::panic::set_hook(Box::new(|info| {
        // This hook replaces the process hook while the TUI owns the terminal, so it keeps the
        // stale-ctx containment that hook carried.
        if crate::stale_extension_containment::contain_stale_extension_panic(info) {
            return;
        }
        let text = describe_panic(info);
        let reentrant = IN_GUARDED_PANIC_HOOK.with(|active| active.replace(true));
        if reentrant {
            default_stderr_write()(&text);
            return;
        }
        struct PanicHookReset;
        impl Drop for PanicHookReset {
            fn drop(&mut self) {
                IN_GUARDED_PANIC_HOOK.with(|active| active.set(false));
            }
        }
        let _reset = PanicHookReset;
        let handler_active = HANDLER_ACTIVE.with(Cell::get);
        if handler_active {
            let fallback = {
                let guard = state()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard
                    .stderr_takeover
                    .as_ref()
                    .and_then(|takeover| takeover.format_hidden_diagnostic_fallback.clone())
            };
            let text = fallback.map(|fallback| fallback(&text)).unwrap_or(text);
            if !text.is_empty() {
                default_stderr_write()(&text);
            }
        } else {
            let hidden = state()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .stderr_takeover
                .is_some();
            if hidden {
                PANIC_REPORT_HIDDEN.store(true, Ordering::SeqCst);
            }
            maho_write_stderr(&text);
        }
    }));
}

/// The std report prints nothing for a non-string payload (`panic_any(ExtensionFailure)`), which
/// left only "panicked at <file>" in the debug log; name the payload type and its message instead.
fn describe_panic(info: &std::panic::PanicHookInfo<'_>) -> String {
    let payload = info.payload();
    if payload.is::<&str>() || payload.is::<String>() {
        return format!("{info}\n");
    }
    let location = info
        .location()
        .map_or_else(String::new, |location| format!(" at {location}"));
    format!("panicked{location}:\n{}\n", panic_message(payload))
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        return (*message).to_owned();
    }
    if let Some(message) = payload.downcast_ref::<String>() {
        return message.clone();
    }
    payload
        .downcast_ref::<maho_ext_api::ExtensionFailure>()
        .map_or_else(
            || "non-string panic payload".to_owned(),
            |failure| format!("ExtensionFailure: {}", failure.message),
        )
}

/// What the terminal still has to be told about the panic that ends the process (senpi
/// `uncaughtCrash`), once unwinding has put the terminal back. `None` when the panic hook already
/// said it there.
pub fn report_uncaught_panic(payload: &(dyn Any + Send)) -> Option<String> {
    let hidden = PANIC_REPORT_HIDDEN.swap(false, Ordering::SeqCst);
    if let Some(failure) = payload.downcast_ref::<maho_ext_api::ExtensionFailure>()
        && (!hidden
            || crate::stale_extension_containment::is_stale_extension_context_error(
                &failure.message,
            ))
    {
        return Some(failure.message.clone());
    }
    if !hidden {
        return None;
    }
    let message = panic_message(payload);
    crate::hidden_stdout_log::append_uncaught_crash_log("uncaughtException", &message);
    Some(uncaught_panic_text(
        &crate::config::app_command(),
        &message,
        &crate::config::get_debug_log_path(),
    ))
}

/// One readable line and where to look: the full report is in the debug log.
fn uncaught_panic_text(command: &str, message: &str, debug_log_path: &str) -> String {
    let summary = message.lines().next().unwrap_or_default();
    format!("{command} exiting due to uncaughtException: {summary}\nDetails: {debug_log_path}")
}

fn process_stderr_before_takeover() -> &'static Mutex<Option<maho_tui::process_stdio::StreamWrite>>
{
    static PREVIOUS: Mutex<Option<maho_tui::process_stdio::StreamWrite>> = Mutex::new(None);
    &PREVIOUS
}

fn process_panic_hook_before_takeover() -> &'static Mutex<Option<PanicHook>> {
    static PREVIOUS: Mutex<Option<PanicHook>> = Mutex::new(None);
    &PREVIOUS
}

pub fn restore_stderr() {
    if !std::thread::panicking() {
        PANIC_REPORT_HIDDEN.store(false, Ordering::SeqCst);
    }
    // Called from drop guards, possibly while unwinding: a second panic here aborts the process.
    let mut guard = state()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.stderr_takeover = None;
    drop(guard);
    if let Some(previous) = process_stderr_before_takeover()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
    {
        maho_tui::process_stdio::set_stderr_writer(previous);
        // take_hook/set_hook panic on a panicking thread; the guarded hook stays installed and
        // falls through to plain stderr once the takeover state is cleared.
        if std::thread::panicking() {
            return;
        }
        if let Some(previous_hook) = process_panic_hook_before_takeover()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            drop(std::panic::take_hook());
            std::panic::set_hook(previous_hook);
        }
    }
}

/// Route one stderr chunk through the diagnostic redirect; a failing handler falls back to the
/// visible sink. Returns false when the hidden handler failed (the TS write callback error).
pub fn maho_write_stderr(text: &str) -> bool {
    let handler = {
        let guard = state().lock().expect("output guard lock");
        guard.stderr_takeover.as_ref().map(|takeover| {
            (
                takeover.on_hidden_diagnostic.clone(),
                takeover.format_hidden_diagnostic_fallback.clone(),
            )
        })
    };
    let Some((handler, fallback)) = handler else {
        default_stderr_write()(text);
        return true;
    };
    let Some(handler) = handler else {
        return true;
    };
    struct HandlerReset;
    impl Drop for HandlerReset {
        fn drop(&mut self) {
            HANDLER_ACTIVE.with(|active| active.set(false));
        }
    }
    let handler_panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        HANDLER_ACTIVE.with(|active| active.set(true));
        let _reset = HandlerReset;
        handler(text);
    }))
    .is_err();
    if handler_panicked {
        let fallback_text = fallback
            .map(|fallback| fallback(text))
            .unwrap_or_else(|| text.to_owned());
        if !fallback_text.is_empty() {
            default_stderr_write()(&fallback_text);
        }
        return false;
    }
    true
}

static RAW_STDOUT_PENDING: AtomicBool = AtomicBool::new(false);

/// Append text to the raw stdout queue (senpi's `writeRawStdout`).
pub fn write_raw_stdout(text: &str) {
    if text.is_empty() {
        return;
    }
    let sink = raw_stdout_write();
    let pending = RAW_STDOUT_PENDING.load(Ordering::SeqCst);
    RAW_STDOUT_PENDING.store(true, Ordering::SeqCst);
    let _ = pending;
    sink(text);
    RAW_STDOUT_PENDING.store(false, Ordering::SeqCst);
}

fn raw_stdout_tail() -> &'static tokio::sync::Mutex<()> {
    static TAIL: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    TAIL.get_or_init(|| tokio::sync::Mutex::new(()))
}

pub async fn write_raw_stdout_chunk(text: &str) {
    let _held = raw_stdout_tail().lock().await;
    write_raw_stdout(text);
}

pub async fn wait_for_raw_stdout_backpressure() {
    let _held = raw_stdout_tail().lock().await;
}

pub async fn flush_raw_stdout() {
    write_raw_stdout_chunk("").await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reset() {
        let mut guard = state().lock().expect("lock");
        guard.stdout_takeover = None;
        guard.stderr_takeover = None;
        guard.visible_stderr = None;
    }

    /// Serializes the tests that take over the process-wide stdout/stderr, because a takeover
    /// installed by one test would otherwise redirect another test's diagnostics.
    fn serial_guard() -> std::sync::MutexGuard<'static, ()> {
        static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
        SERIAL
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn stdout_takeover_is_idempotent_and_restorable() {
        let _serial = serial_guard();
        reset();
        assert!(!is_stdout_taken_over());
        take_over_stdout();
        take_over_stdout();
        assert!(is_stdout_taken_over());
        restore_stdout();
        assert!(!is_stdout_taken_over());
        restore_stdout();
        assert!(!is_stdout_taken_over());
    }

    #[test]
    fn hidden_diagnostics_are_redirected_and_failures_fall_back() {
        let _serial = serial_guard();
        reset();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let capture = Arc::clone(&seen);
        take_over_stderr(
            Some(Arc::new(move |text| {
                capture.lock().expect("lock").push(text.to_owned())
            })),
            None,
        );
        assert!(maho_write_stderr("diagnostic"));
        assert_eq!(
            seen.lock().expect("lock").as_slice(),
            &["diagnostic".to_owned()]
        );
        restore_stderr();
        reset();
        take_over_stderr(
            Some(Arc::new(|_| panic!("handler boom"))),
            Some(Arc::new(|text| format!("fallback: {text}"))),
        );
        assert!(!maho_write_stderr("hidden"));
        restore_stderr();
        reset();
        take_over_stderr(Some(Arc::new(|_| panic!("handler boom"))), None);
        assert!(!maho_write_stderr("hidden"));
        restore_stderr();
        reset();
    }

    /// A panic while the TUI owns the terminal is only in the debug log, so the exit path must still
    /// name it; one that was caught before the TUI ended normally must not be blamed later.
    #[test]
    fn a_panic_hidden_by_the_takeover_is_remembered_until_the_tui_ends_normally() {
        let _serial = serial_guard();
        reset();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let capture = Arc::clone(&seen);
        let take_over = move || {
            let capture = Arc::clone(&capture);
            take_over_stderr(
                Some(Arc::new(move |text| {
                    capture.lock().expect("lock").push(text.to_owned())
                })),
                None,
            );
        };

        take_over();
        assert!(std::panic::catch_unwind(|| panic!("render boom")).is_err());
        assert!(PANIC_REPORT_HIDDEN.load(Ordering::SeqCst));
        restore_stderr();
        assert!(!PANIC_REPORT_HIDDEN.load(Ordering::SeqCst));

        // The interactive entry's guard restores stderr while the panic unwinds.
        struct Restore;
        impl Drop for Restore {
            fn drop(&mut self) {
                restore_stderr();
            }
        }
        take_over();
        let unwound = std::panic::catch_unwind(|| {
            let _restore = Restore;
            panic!("loop boom")
        });
        assert!(unwound.is_err());
        assert!(PANIC_REPORT_HIDDEN.swap(false, Ordering::SeqCst));
        let seen = seen.lock().expect("lock").join("");
        assert!(seen.contains("render boom") && seen.contains("loop boom"));
        reset();
    }

    #[test]
    fn the_uncaught_panic_text_is_one_line_and_the_log_path() {
        let failure = maho_ext_api::ExtensionFailure::new("first\nsecond");
        assert_eq!(
            uncaught_panic_text("mhc", &panic_message(&failure), "/logs/maho-debug.log"),
            "mhc exiting due to uncaughtException: ExtensionFailure: first\nDetails: /logs/maho-debug.log"
        );
        assert_eq!(panic_message(&"static"), "static");
        assert_eq!(panic_message(&"owned".to_owned()), "owned");
        assert_eq!(panic_message(&7_u8), "non-string panic payload");
    }

    /// A stale extension ctx is contained by the hook, so only its own message is printed; a panic
    /// the ordinary hook reported on stderr is not repeated.
    #[test]
    fn a_contained_or_already_visible_panic_gets_no_crash_banner() {
        let _serial = serial_guard();
        let stale = maho_ext_api::ExtensionFailure::new(format!(
            "{} retired",
            crate::stale_extension_containment::STALE_EXTENSION_CONTEXT_ERROR_PREFIX
        ));
        PANIC_REPORT_HIDDEN.store(true, Ordering::SeqCst);
        assert_eq!(report_uncaught_panic(&stale), Some(stale.message.clone()));
        assert_eq!(report_uncaught_panic(&"boom"), None);
    }

    #[test]
    fn visible_stderr_observers_are_notified_and_detached_on_drop() {
        let _serial = serial_guard();
        reset();
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observer = {
            let count = Arc::clone(&count);
            observe_visible_stderr_writes(Arc::new(move || {
                count.fetch_add(1, Ordering::SeqCst);
            }))
        };
        let sink = visible_stderr_sink();
        sink("x");
        assert_eq!(count.load(Ordering::SeqCst), 1);
        drop(observer);
        reset();
    }

    #[tokio::test]
    async fn raw_stdout_writes_and_flushes() {
        reset();
        write_raw_stdout("a");
        write_raw_stdout_chunk("b").await;
        flush_raw_stdout().await;
        wait_for_raw_stdout_backpressure().await;
        reset();
    }
}
