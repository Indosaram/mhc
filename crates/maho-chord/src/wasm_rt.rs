//! Cross-target task spawning (`tokio::spawn` on native, `spawn_local` on `wasm32`).

use std::future::Future;

#[cfg(not(target_arch = "wasm32"))]
pub type TaskHandle<T> = tokio::task::JoinHandle<T>;

#[cfg(not(target_arch = "wasm32"))]
pub fn spawn<F>(future: F) -> TaskHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    tokio::spawn(future)
}

#[cfg(target_arch = "wasm32")]
#[derive(Debug, thiserror::Error)]
#[error("wasm local task cancelled before completion")]
pub struct WasmJoinError;

#[cfg(target_arch = "wasm32")]
pub struct TaskHandle<T> {
    rx: tokio::sync::oneshot::Receiver<T>,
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

#[cfg(target_arch = "wasm32")]
pub fn spawn<F>(future: F) -> TaskHandle<F::Output>
where
    F: Future + 'static,
    F::Output: 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    wasm_bindgen_futures::spawn_local(async move {
        let out = future.await;
        let _ = tx.send(out);
    });
    TaskHandle { rx }
}
