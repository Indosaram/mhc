//! RevTask #8: an eval handle watch is closed however the bridge call that opened it ends.
use maho_codemode::bridges::eval_handle_bridge::{
    EvalHandleBridgeOptions, RESERVED_HANDLE_STATUS_TOOL, RESERVED_WAIT_TOOL, run_handle_tool,
};
use maho_codemode::bridges::handles::CompletionHandleRegistry;
use maho_ext_api::{
    EvalHandleCallContext, EvalHandleCancelReceipt, EvalHandleHost, EvalHandleOutcome,
    EvalHandleOutputRequest, EvalHandleOutputSnapshot, EvalHandlePhase, EvalHandleRef,
    EvalHandleSnapshot, EvalHandleUpdateStream, EvalHandleWatch, ExtensionFailure, ExtensionFuture,
};
use serde_json::json;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A stream that never yields.
struct Silent;

impl EvalHandleUpdateStream for Silent {
    fn poll_next(
        self: Pin<&mut Self>,
        _context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<EvalHandleSnapshot>> {
        std::task::Poll::Pending
    }
}

/// A host whose watches count their `close` calls; `snapshot` says whether a watch reports its
/// handle at all.
struct CountingHost {
    closed: Arc<AtomicUsize>,
    snapshot: bool,
}

fn unused<'a, T: Send + 'a>() -> ExtensionFuture<'a, T> {
    Box::pin(async { Err(ExtensionFailure::new("not used by this test")) })
}

impl EvalHandleHost for CountingHost {
    fn watch<'a>(
        &'a self,
        references: Vec<EvalHandleRef>,
        _context: EvalHandleCallContext,
    ) -> ExtensionFuture<'a, EvalHandleWatch> {
        let closed = Arc::clone(&self.closed);
        let initial = if self.snapshot {
            references
                .into_iter()
                .map(|reference| EvalHandleSnapshot {
                    reference,
                    phase: EvalHandlePhase::Pending,
                    host_status: "running".to_owned(),
                    revision: 1,
                })
                .collect()
        } else {
            Vec::new()
        };
        Box::pin(async move {
            Ok(EvalHandleWatch {
                initial,
                updates: Box::pin(Silent),
                close: Arc::new(move || {
                    closed.fetch_add(1, Ordering::SeqCst);
                }),
            })
        })
    }
    fn result<'a>(
        &'a self,
        _reference: EvalHandleRef,
        _context: EvalHandleCallContext,
    ) -> ExtensionFuture<'a, EvalHandleOutcome> {
        unused()
    }
    fn send<'a>(
        &'a self,
        _reference: EvalHandleRef,
        _message: String,
        _context: EvalHandleCallContext,
    ) -> ExtensionFuture<'a, EvalHandleSnapshot> {
        unused()
    }
    fn cancel<'a>(
        &'a self,
        _reference: EvalHandleRef,
        _context: EvalHandleCallContext,
    ) -> ExtensionFuture<'a, EvalHandleCancelReceipt> {
        unused()
    }
    fn output<'a>(
        &'a self,
        _reference: EvalHandleRef,
        _request: EvalHandleOutputRequest,
        _context: EvalHandleCallContext,
    ) -> ExtensionFuture<'a, EvalHandleOutputSnapshot> {
        unused()
    }
}

fn reference_json() -> serde_json::Value {
    json!({"kind": "agent", "id": "T", "run_epoch": 1})
}

#[tokio::test]
async fn given_a_watch_without_the_handle_snapshot_when_status_fails_then_the_watch_is_closed() {
    // Given a host whose watch does not report the requested handle.
    let closed = Arc::new(AtomicUsize::new(0));
    let host = CountingHost {
        closed: Arc::clone(&closed),
        snapshot: false,
    };
    let completions = Arc::new(CompletionHandleRegistry::default());
    // When a status call fails on the missing snapshot.
    let result = run_handle_tool(
        RESERVED_HANDLE_STATUS_TOOL,
        &json!({"ref": reference_json()}),
        EvalHandleBridgeOptions {
            host: Some(&host),
            completions: &completions,
            owner_session_id: "S",
            signal: None,
        },
    )
    .await;
    // Then the error is reported and the watch it opened is closed.
    assert!(result.is_err());
    assert_eq!(closed.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn given_a_pending_wait_when_its_cell_drops_it_then_the_watch_is_closed() {
    // Given a wait on a handle that never settles, parked on its updates.
    let closed = Arc::new(AtomicUsize::new(0));
    let host = CountingHost {
        closed: Arc::clone(&closed),
        snapshot: true,
    };
    let completions = Arc::new(CompletionHandleRegistry::default());
    let args = json!({"refs": [reference_json()]});
    let wait = run_handle_tool(
        RESERVED_WAIT_TOOL,
        &args,
        EvalHandleBridgeOptions {
            host: Some(&host),
            completions: &completions,
            owner_session_id: "S",
            signal: None,
        },
    );
    let mut wait = Box::pin(wait);
    let parked = std::future::poll_fn(|context| {
        std::task::Poll::Ready(wait.as_mut().poll(context).is_pending())
    })
    .await;
    assert!(parked, "the wait parks on the silent stream");
    assert_eq!(closed.load(Ordering::SeqCst), 0);
    // When the cell is killed and the wait future dropped.
    drop(wait);
    // Then the watch was closed once.
    assert_eq!(closed.load(Ordering::SeqCst), 1);
}
