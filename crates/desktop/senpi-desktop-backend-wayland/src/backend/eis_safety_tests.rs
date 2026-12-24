//! Admission and lifecycle properties that must hold before libei sends an
//! event. The fake EIS server is the protocol peer, not an implementation
//! mock.

use senpi_desktop_core::backend::{Backend, DeliveryMode, Modifiers, MouseButton, PointerEvent};
use senpi_desktop_core::error::{DesktopError, ErrorCode};
use senpi_desktop_core::frame::FrameGeometry;
use senpi_desktop_core::types::Target;

use super::eis_tests::{session, session_with_topology};
use super::tests::FR;
use super::WaylandBackend;
use crate::test_support::fake_eis::{DeviceTopology, EisConfig, Recorded};
use crate::test_support::fake_portal::{fake_bus, Mode, Reply, Shot};
use crate::test_support::{env_lock, LibeiSocketEnv};

fn pointer(backend: &mut impl Backend, event: PointerEvent) -> Result<(), ErrorCode> {
    backend
        .pointer(
            &Target::Desktop,
            event,
            &FrameGeometry::for_displays(&[]),
            DeliveryMode::Background,
        )
        .map_err(|error| error.code)
}

fn modified_click() -> PointerEvent {
    PointerEvent::Click {
        x: 100.0,
        y: 200.0,
        button: MouseButton::Left,
        count: 1,
        modifiers: Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
    }
}

#[test]
fn modified_click_without_keyboard_refuses_before_pointer_input() {
    let _env = env_lock();
    let mut session = session_with_topology(
        EisConfig {
            keymap: FR,
            group: 0,
        },
        DeviceTopology::PointerOnly,
    );

    let result = pointer(&mut session.backend, modified_click());

    assert_eq!(result, Err(ErrorCode::PermissionDenied));
    let log = session.eis.wait_for(|log| log.connected);
    assert!(log.events.is_empty(), "{:?}", log.events);
}

#[test]
fn modified_click_with_keyboard_on_another_seat_refuses_before_input() {
    let _env = env_lock();
    let mut session = session_with_topology(
        EisConfig {
            keymap: FR,
            group: 0,
        },
        DeviceTopology::SplitSeats,
    );

    let result = pointer(&mut session.backend, modified_click());

    assert_eq!(result, Err(ErrorCode::PermissionDenied));
    let log = session.eis.wait_for(|log| log.connected);
    assert!(log.events.is_empty(), "{:?}", log.events);
}

#[test]
fn paused_pointer_is_refused_on_the_next_operation() {
    let _env = env_lock();
    let mut session = session(EisConfig {
        keymap: FR,
        group: 0,
    });
    assert_eq!(
        pointer(
            &mut session.backend,
            PointerEvent::Move { x: 10.0, y: 20.0 }
        ),
        Ok(())
    );
    session.eis.wait_for(|log| !log.events.is_empty());
    session.eis.pause_pointer();

    let result = pointer(
        &mut session.backend,
        PointerEvent::Move { x: 30.0, y: 40.0 },
    );

    assert_eq!(result, Err(ErrorCode::InputFailed));
    let log = session.eis.wait_for(|log| !log.events.is_empty());
    assert_eq!(log.events, [Recorded::Motion { x: 10.0, y: 20.0 }]);
}

#[test]
fn removed_pointer_is_refused_on_the_next_operation() {
    let _env = env_lock();
    let mut session = session(EisConfig {
        keymap: FR,
        group: 0,
    });
    assert_eq!(
        pointer(
            &mut session.backend,
            PointerEvent::Move { x: 10.0, y: 20.0 }
        ),
        Ok(())
    );
    session.eis.wait_for(|log| !log.events.is_empty());
    session.eis.remove_pointer();

    let result = pointer(
        &mut session.backend,
        PointerEvent::Move { x: 30.0, y: 40.0 },
    );

    assert_eq!(result, Err(ErrorCode::InputFailed));
    let log = session.eis.wait_for(|log| !log.events.is_empty());
    assert_eq!(log.events, [Recorded::Motion { x: 10.0, y: 20.0 }]);
}

#[test]
fn scroll_delta_is_emitted_as_discrete_wheel_units() {
    let _env = env_lock();
    let mut session = session(EisConfig {
        keymap: FR,
        group: 0,
    });

    let result = pointer(
        &mut session.backend,
        PointerEvent::Scroll {
            x: 50.0,
            y: 60.0,
            dx: 40.0,
            dy: -80.0,
        },
    );

    assert_eq!(result, Ok(()));
    let log = session.eis.wait_for(|log| !log.discrete_scroll.is_empty());
    assert_eq!(log.events, [Recorded::Motion { x: 50.0, y: 60.0 }]);
    assert!(log.continuous_scroll.is_empty());
    assert_eq!(log.discrete_scroll, [(120, -240)]);
}

/// The session's half, that a request cancelled meanwhile stops after
/// `prepare_input`, is `consent_that_outlives_the_request_sends_no_input` there.
#[test]
fn an_approval_after_the_request_gave_up_connects_and_clicks_nothing() {
    // Given: a request that waits in the RemoteDesktop dialog
    let _env = env_lock();
    let bus = fake_bus(Mode {
        remote_desktop: Reply::GrantWhenApproved,
        global_shortcuts: Reply::Absent,
        screenshot: Shot::Absent,
        eis: EisConfig {
            keymap: FR,
            group: 0,
        },
    });
    let _libei = LibeiSocketEnv::set(None);
    let mut backend = WaylandBackend::with_ax(Err(DesktopError::ax_unsupported()));

    // When: the user approves only after the request was given up
    let prepared = std::thread::scope(|scope| {
        let prepared = scope.spawn(|| backend.prepare_input(&Target::Desktop));
        bus.wait_for_dialog();
        bus.approve();
        prepared.join().expect("prepare_input must not panic")
    });
    // and the next request moves the pointer
    let moved = pointer(&mut backend, PointerEvent::Move { x: 30.0, y: 40.0 });

    // Then: only that request's input arrived, without a second dialog
    assert_eq!((prepared, moved), (Ok(()), Ok(())));
    let recorded = bus.state.recorded();
    let log = recorded
        .eis
        .as_ref()
        .expect("ConnectToEIS served")
        .wait_for(|log| log.bursts >= 1);
    assert_eq!(log.events, [Recorded::Motion { x: 30.0, y: 40.0 }]);
    assert_eq!((log.bursts, recorded.dialogs), (1, 1));
}

#[test]
fn preparing_input_for_a_window_never_asks_the_user() {
    let _env = env_lock();
    let bus = fake_bus(Mode {
        remote_desktop: Reply::Grant,
        global_shortcuts: Reply::Absent,
        screenshot: Shot::Absent,
        eis: EisConfig {
            keymap: FR,
            group: 0,
        },
    });
    let _libei = LibeiSocketEnv::set(None);
    let mut backend = WaylandBackend::with_ax(Err(DesktopError::ax_unsupported()));

    let prepared = backend.prepare_input(&Target::Window("w1".to_owned()));

    assert_eq!(prepared, Ok(()));
    assert_eq!(bus.state.recorded().dialogs, 0);
}
