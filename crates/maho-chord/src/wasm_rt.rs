//! Cross-target task spawning (`tokio::spawn` on native, `spawn_local` on `wasm32`).
//!
//! `maho-ai` re-exports these items from its own `wasm_rt`, which adds the clock and timer primitives.

use std::future::Future;

#[cfg(not(target_arch = "wasm32"))]
pub type TaskHandle<T> = tokio::task::JoinHandle<T>;

#[cfg(not(target_arch = "wasm32"))]
pub type TaskAbortHandle = tokio::task::AbortHandle;

#[cfg(not(target_arch = "wasm32"))]
pub fn spawn<F>(future: F) -> TaskHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    tokio::spawn(future)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn spawn_detached<F>(future: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    drop(tokio::spawn(future));
}

#[cfg(target_arch = "wasm32")]
#[derive(Debug, Clone, thiserror::Error)]
#[error("wasm local task cancelled or ended before completion")]
pub struct WasmJoinError;

#[cfg(target_arch = "wasm32")]
#[derive(Clone)]
pub struct TaskAbortHandle {
    abort_tx: tokio::sync::watch::Sender<bool>,
}

#[cfg(target_arch = "wasm32")]
impl TaskAbortHandle {
    pub fn abort(&self) {
        let _ = self.abort_tx.send(true);
    }
}

#[cfg(target_arch = "wasm32")]
pub struct TaskHandle<T> {
    rx: tokio::sync::oneshot::Receiver<T>,
    abort_tx: tokio::sync::watch::Sender<bool>,
}

#[cfg(target_arch = "wasm32")]
impl<T> TaskHandle<T> {
    pub fn abort(&self) {
        let _ = self.abort_tx.send(true);
    }

    pub fn abort_handle(&self) -> TaskAbortHandle {
        TaskAbortHandle {
            abort_tx: self.abort_tx.clone(),
        }
    }
}

#[cfg(target_arch = "wasm32")]
impl<T> Future for TaskHandle<T> {
    type Output = Result<T, WasmJoinError>;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        std::pin::Pin::new(&mut self.rx)
            .poll(cx)
            .map_err(|_| WasmJoinError)
    }
}

/// Drives `future` and delivers its output through `tx`, unless `abort_rx` reads `true` first.
///
/// A closed abort channel never aborts: like a dropped `tokio::task::JoinHandle`, dropping every
/// `TaskHandle` and `TaskAbortHandle` detaches the task instead of cancelling it.
#[cfg(any(target_arch = "wasm32", test))]
async fn run_abortable<F: Future>(
    future: F,
    mut abort_rx: tokio::sync::watch::Receiver<bool>,
    tx: tokio::sync::oneshot::Sender<F::Output>,
) {
    tokio::pin!(future);
    tokio::select! {
        biased;
        Ok(_) = abort_rx.wait_for(|aborted| *aborted) => {}
        output = &mut future => {
            let _ = tx.send(output);
        }
    }
}

#[cfg(target_arch = "wasm32")]
pub fn spawn<F>(future: F) -> TaskHandle<F::Output>
where
    F: Future + 'static,
    F::Output: 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    let (abort_tx, abort_rx) = tokio::sync::watch::channel(false);
    wasm_bindgen_futures::spawn_local(run_abortable(future, abort_rx, tx));
    TaskHandle { rx, abort_tx }
}

#[cfg(target_arch = "wasm32")]
pub fn spawn_detached<F>(future: F)
where
    F: Future<Output = ()> + 'static,
{
    wasm_bindgen_futures::spawn_local(future);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::sync::{oneshot, watch};

    #[tokio::test]
    async fn dropping_every_abort_sender_detaches_the_task() {
        let (abort_tx, abort_rx) = watch::channel(false);
        let (tx, rx) = oneshot::channel();
        drop(abort_tx);
        run_abortable(async { 7 }, abort_rx, tx).await;
        assert_eq!(rx.await, Ok(7));
    }

    #[tokio::test]
    async fn an_abort_signal_drops_the_future_and_closes_the_output() {
        let (abort_tx, abort_rx) = watch::channel(false);
        let (tx, rx) = oneshot::channel::<u8>();
        abort_tx.send(true).expect("the abort receiver is alive");
        tokio::time::timeout(
            Duration::from_secs(5),
            run_abortable(std::future::pending::<u8>(), abort_rx, tx),
        )
        .await
        .expect("an abort ends a task that would never finish");
        assert!(rx.await.is_err());
    }
}
