use maho_ext_api::{ExtensionUi, NotificationType, Theme};
use maho_interactive::interactive_extension_ui::{InteractiveExtensionUi, UiRequest};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

#[test]
fn request_render_from_worker_thread_enqueues_exactly_one_widget_frame() {
    let (ui, mut receiver) = InteractiveExtensionUi::channel(Theme::default());
    let worker: Arc<dyn ExtensionUi> = ui;
    std::thread::spawn(move || worker.request_render())
        .join()
        .expect("the repaint worker thread must not panic")
        .expect("the interactive context must accept the repaint request");
    assert!(
        matches!(receiver.try_recv(), Ok(UiRequest::WidgetFrame)),
        "the request must arrive as a WidgetFrame"
    );
    assert!(
        receiver.try_recv().is_err(),
        "one request must enqueue exactly one frame"
    );
}

#[test]
fn request_render_on_closed_channel_reports_closure() {
    let (ui, receiver) = InteractiveExtensionUi::channel(Theme::default());
    drop(receiver);
    let failure = ui
        .request_render()
        .expect_err("a closed request channel must not report success");
    assert!(
        failure.message.contains("closed"),
        "closure reason is carried on the failure: {}",
        failure.message
    );
}

/// A request queued off the render loop must wake the host's input wait. Without the wake the
/// request sits in the channel until the next frame or the idle poll interval, so an extension
/// repaint (an `/mcp` status update from a worker thread) trails by up to that interval.
#[test]
fn a_queued_request_wakes_the_host_exactly_once() {
    let (ui, mut receiver) = InteractiveExtensionUi::channel(Theme::default());
    let wakes = Arc::new(AtomicUsize::new(0));
    ui.set_request_wake(Arc::new({
        let wakes = wakes.clone();
        move || {
            wakes.fetch_add(1, Ordering::SeqCst);
        }
    }));
    let worker: Arc<dyn ExtensionUi> = ui.clone();
    std::thread::spawn(move || worker.request_render())
        .join()
        .expect("the repaint worker thread must not panic")
        .expect("the interactive context must accept the repaint request");
    assert_eq!(
        wakes.load(Ordering::SeqCst),
        1,
        "one request must wake the host once"
    );
    assert!(
        matches!(receiver.try_recv(), Ok(UiRequest::WidgetFrame)),
        "the request must arrive as a WidgetFrame"
    );
    assert!(
        receiver.try_recv().is_err(),
        "the wake must not enqueue a second request"
    );
    // Every queued request type wakes, not only a repaint: a notification from a tool task has to
    // reach the screen just as fast.
    ui.notify("status", NotificationType::Info);
    assert_eq!(wakes.load(Ordering::SeqCst), 2, "a notify wakes the host");
    assert!(receiver.try_recv().is_ok(), "the notify is queued");
    // A refused request must not wake: there is nothing to drain.
    drop(receiver);
    assert!(ui.request_render().is_err(), "the closed channel refuses");
    assert_eq!(
        wakes.load(Ordering::SeqCst),
        2,
        "a refused request must not wake the host"
    );
}
