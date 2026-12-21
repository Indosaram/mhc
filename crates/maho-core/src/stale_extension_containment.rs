//! Port of senpi packages/coding-agent/src/core/stale-extension-containment.ts.
//!
//! The runner's stale guard throws before a retired generation's operation runs, so the live session
//! must keep running: the stack is logged (it names the extension to fix) and the error stops there
//! (oh-my-openagent#7114). Upstream installs a process `uncaughtException` listener; Rust has no
//! process-level recoverable throw, so callers that catch a failure ask `contain_stale_extension_error`.

use crate::bootstrap_crash_listeners::CrashEvent;
use crate::hidden_stdout_log::append_debug_log_entry;

/// The stale-guard message prefix, shared with the goal extension's `stale_context`.
pub const STALE_EXTENSION_CONTEXT_ERROR_PREFIX: &str =
    "This extension ctx is stale after session replacement or reload.";

pub fn is_stale_extension_context_error(message: &str) -> bool {
    message.starts_with(STALE_EXTENSION_CONTEXT_ERROR_PREFIX)
}

/// True when the error was the stale-ctx guard and has been contained (logged, not rethrown).
pub fn contain_stale_extension_error(
    message: &str,
    stack: Option<&str>,
    origin: CrashEvent,
) -> bool {
    if !is_stale_extension_context_error(message) {
        return false;
    }
    let origin = match origin {
        CrashEvent::UncaughtException => "uncaughtException",
        CrashEvent::UnhandledRejection => "unhandledRejection",
    };
    append_debug_log_entry(
        &format!("contained stale extension ctx ({origin})"),
        stack.unwrap_or(message),
    );
    true
}

/// Whether a panic is the stale-ctx guard, contained the way upstream's `uncaughtException` listener
/// contains the throw: logged to the debug log and kept off stderr. The guard panics with an
/// [`maho_ext_api::ExtensionFailure`] when a retired generation's background task touches its ctx;
/// the panic already ends only that task, so the report on stderr made a finished task child look
/// like a crash.
pub fn contain_stale_extension_panic(info: &std::panic::PanicHookInfo<'_>) -> bool {
    let Some(failure) = info
        .payload()
        .downcast_ref::<maho_ext_api::ExtensionFailure>()
    else {
        return false;
    };
    let location = info.location().map(ToString::to_string);
    let stack = failure.stack.clone().or(location);
    contain_stale_extension_error(
        &failure.message,
        stack.as_deref(),
        CrashEvent::UncaughtException,
    )
}

/// Install [`contain_stale_extension_panic`] in front of the process panic hook. Every other panic
/// still reaches the hook that was installed before.
pub fn install_stale_extension_panic_containment() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if !contain_stale_extension_panic(info) {
            previous(info);
        }
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stale-ctx panic from a spawned task is contained; any other `ExtensionFailure` or plain
    /// panic is not.
    #[test]
    fn only_a_stale_context_panic_is_contained() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let previous = std::panic::take_hook();
        let record = std::sync::Arc::clone(&seen);
        // The hook is process-wide: count only this test's threads.
        std::panic::set_hook(Box::new(move |info| {
            if std::thread::current().name() == Some("stale-probe") {
                record
                    .lock()
                    .expect("seen")
                    .push(contain_stale_extension_panic(info));
            }
        }));
        let stale = maho_ext_api::ExtensionFailure::new(format!(
            "{STALE_EXTENSION_CONTEXT_ERROR_PREFIX} retired"
        ));
        let probes: [fn(maho_ext_api::ExtensionFailure); 3] = [
            |stale| std::panic::panic_any(stale),
            |_| std::panic::panic_any(maho_ext_api::ExtensionFailure::new("boom")),
            |_| panic!("plain"),
        ];
        for probe in probes {
            let stale = stale.clone();
            let ended = std::thread::Builder::new()
                .name("stale-probe".to_owned())
                .spawn(move || probe(stale))
                .expect("probe thread")
                .join();
            assert!(ended.is_err());
        }
        std::panic::set_hook(previous);
        assert_eq!(*seen.lock().expect("seen"), [true, false, false]);
    }

    #[test]
    fn contains_only_the_stale_context_error() {
        let stale = format!("{STALE_EXTENSION_CONTEXT_ERROR_PREFIX} retired");
        assert!(contain_stale_extension_error(
            &stale,
            None,
            CrashEvent::UncaughtException
        ));
        assert!(!contain_stale_extension_error(
            "boom",
            Some("at x"),
            CrashEvent::UnhandledRejection
        ));
    }
}
