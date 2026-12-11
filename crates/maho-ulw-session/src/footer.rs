//! The animated `ulw-loop` footer label.

use maho_ext_api::ExtensionUi;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

pub const STATUS_KEY: &str = "ulw-loop";
pub const FRAME_INTERVAL: Duration = Duration::from_millis(250);
pub const FRAMES: [&str; 4] = [
    "ultrawork \u{25B8}   ",
    "ultrawork \u{25B8}\u{25B8}  ",
    "ultrawork \u{25B8}\u{25B8}\u{25B8} ",
    "ultrawork  \u{25B8}\u{25B8}",
];

#[derive(Default)]
struct AnimatorInner {
    shown: bool,
    frame: usize,
    timer: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for AnimatorInner {
    fn drop(&mut self) {
        if let Some(timer) = self.timer.take() {
            timer.abort();
        }
    }
}

/// Shows or hides the label; the frame timer only holds a weak reference, so it ends with the hook.
#[derive(Clone, Default)]
pub struct FooterAnimator {
    inner: Arc<Mutex<AnimatorInner>>,
}

fn lock(inner: &Mutex<AnimatorInner>) -> std::sync::MutexGuard<'_, AnimatorInner> {
    inner.lock().unwrap_or_else(PoisonError::into_inner)
}

fn run_timer(
    weak: Weak<Mutex<AnimatorInner>>,
    ui: Arc<dyn ExtensionUi>,
) -> Option<tokio::task::JoinHandle<()>> {
    let handle = tokio::runtime::Handle::try_current().ok()?;
    Some(handle.spawn(async move {
        let mut interval = tokio::time::interval(FRAME_INTERVAL);
        interval.tick().await;
        loop {
            interval.tick().await;
            let Some(inner) = weak.upgrade() else {
                break;
            };
            let frame = {
                let mut guard = lock(&inner);
                if !guard.shown {
                    break;
                }
                guard.frame = (guard.frame + 1) % FRAMES.len();
                guard.frame
            };
            ui.set_status(STATUS_KEY, Some(FRAMES[frame]));
        }
    }))
}

impl FooterAnimator {
    /// Publishes the label when `show` turns true and clears it once when it turns false.
    pub fn update(&self, ui: &Arc<dyn ExtensionUi>, show: bool) {
        let mut inner = lock(&self.inner);
        if show == inner.shown {
            return;
        }
        inner.shown = show;
        if show {
            inner.frame = 0;
            inner.timer = run_timer(Arc::downgrade(&self.inner), Arc::clone(ui));
            drop(inner);
            ui.set_status(STATUS_KEY, Some(FRAMES[0]));
        } else {
            if let Some(timer) = inner.timer.take() {
                timer.abort();
            }
            drop(inner);
            ui.set_status(STATUS_KEY, None);
        }
    }

    pub fn is_shown(&self) -> bool {
        lock(&self.inner).shown
    }
}
