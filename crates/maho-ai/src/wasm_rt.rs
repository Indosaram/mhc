//! Cross-target async task, clock, and timer primitives (`tokio` on native, JS event loop on `wasm32`).

use std::future::Future;
use std::time::Duration;

// ---------------------------------------------------------------------------
// Task spawning & handles
// ---------------------------------------------------------------------------

#[cfg(target_arch = "wasm32")]
pub use maho_chord::wasm_rt::WasmJoinError;
pub use maho_chord::wasm_rt::{TaskAbortHandle, TaskHandle, spawn, spawn_detached};

// ---------------------------------------------------------------------------
// Wall clock & monotonic instant
// ---------------------------------------------------------------------------

#[cfg(not(target_arch = "wasm32"))]
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[cfg(target_arch = "wasm32")]
pub fn now_ms() -> i64 {
    let millis = js_sys::Date::now();
    if millis.is_finite() && millis >= 0.0 {
        millis as i64
    } else {
        0
    }
}

pub fn now_ms_u64() -> u64 {
    u64::try_from(now_ms().max(0)).unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct MonotonicInstant(
    #[cfg(not(target_arch = "wasm32"))] tokio::time::Instant,
    #[cfg(target_arch = "wasm32")] u64,
);

impl MonotonicInstant {
    pub fn now() -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        {
            Self(tokio::time::Instant::now())
        }
        #[cfg(target_arch = "wasm32")]
        {
            Self(now_ms_u64())
        }
    }

    pub fn elapsed(self) -> Duration {
        Self::now().saturating_duration_since(self)
    }

    pub fn duration_since(self, earlier: Self) -> Duration {
        self.saturating_duration_since(earlier)
    }

    pub fn saturating_duration_since(self, earlier: Self) -> Duration {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.0.saturating_duration_since(earlier.0)
        }
        #[cfg(target_arch = "wasm32")]
        {
            Duration::from_millis(self.0.saturating_sub(earlier.0))
        }
    }

    pub fn checked_add(self, duration: Duration) -> Option<Self> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.0.checked_add(duration).map(Self)
        }
        #[cfg(target_arch = "wasm32")]
        {
            let add_ms = u64::try_from(duration.as_millis()).ok()?;
            self.0.checked_add(add_ms).map(Self)
        }
    }
}

impl std::ops::Add<Duration> for MonotonicInstant {
    type Output = Self;

    fn add(self, rhs: Duration) -> Self::Output {
        #[cfg(not(target_arch = "wasm32"))]
        {
            Self(self.0 + rhs)
        }
        #[cfg(target_arch = "wasm32")]
        {
            let add_ms = u64::try_from(rhs.as_millis()).unwrap_or(u64::MAX);
            Self(self.0.saturating_add(add_ms))
        }
    }
}

// ---------------------------------------------------------------------------
// Timers (`sleep`, `timeout`, `timeout_at`) — `Send` on both native and wasm32
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("deadline has elapsed")]
pub struct TimeoutElapsed;

#[cfg(not(target_arch = "wasm32"))]
pub async fn sleep(duration: Duration) {
    tokio::time::sleep(duration).await;
}

#[cfg(target_arch = "wasm32")]
pub async fn sleep(duration: Duration) {
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let ms = i32::try_from(duration.as_millis()).unwrap_or(i32::MAX);
    wasm_bindgen_futures::spawn_local(async move {
        let promise = js_sys::Promise::new(&mut |resolve, _| {
            if let Ok(set_timeout) = js_sys::Reflect::get(
                &js_sys::global(),
                &wasm_bindgen::JsValue::from_str("setTimeout"),
            ) && let Ok(func) = wasm_bindgen::JsCast::dyn_into::<js_sys::Function>(set_timeout)
            {
                let _ = func.call2(
                    &wasm_bindgen::JsValue::UNDEFINED,
                    &resolve,
                    &wasm_bindgen::JsValue::from_f64(f64::from(ms)),
                );
            } else {
                let _ = resolve.call0(&wasm_bindgen::JsValue::UNDEFINED);
            }
        });
        let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
        let _ = tx.send(());
    });
    let _ = rx.await;
}

pub async fn timeout<F>(duration: Duration, future: F) -> Result<F::Output, TimeoutElapsed>
where
    F: Future,
{
    #[cfg(not(target_arch = "wasm32"))]
    {
        tokio::time::timeout(duration, future)
            .await
            .map_err(|_| TimeoutElapsed)
    }
    #[cfg(target_arch = "wasm32")]
    {
        tokio::pin!(future);
        tokio::select! {
            biased;
            output = &mut future => Ok(output),
            () = sleep(duration) => Err(TimeoutElapsed),
        }
    }
}

pub async fn timeout_at<F>(
    deadline: MonotonicInstant,
    future: F,
) -> Result<F::Output, TimeoutElapsed>
where
    F: Future,
{
    #[cfg(not(target_arch = "wasm32"))]
    {
        tokio::time::timeout_at(deadline.0, future)
            .await
            .map_err(|_| TimeoutElapsed)
    }
    #[cfg(target_arch = "wasm32")]
    {
        let remaining = deadline.saturating_duration_since(MonotonicInstant::now());
        timeout(remaining, future).await
    }
}
