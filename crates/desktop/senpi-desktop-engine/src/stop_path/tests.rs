use senpi_desktop_core::error::ErrorCode;
use senpi_desktop_safety::{
    gate, FakeClock, FrameContext, FrameId, LockState, MutatingAction, PermissionGate,
    StopPathError,
};

use super::*;

struct DeniedListener;

impl StopPathListener for DeniedListener {
    fn start(&mut self, _: &Chord, _: Arc<Supervisor>) -> Result<(), StopPathError> {
        Err(StopPathError::PermissionDenied(
            "accessibility missing".to_owned(),
        ))
    }

    fn is_live(&self) -> bool {
        false
    }

    fn restart(&mut self) {}
}

struct View;
impl PermissionGate for View {
    fn input_granted(&self) -> bool {
        false
    }
}
impl FrameContext for View {
    fn screen_locked(&self) -> LockState {
        LockState::Unlocked
    }
    fn is_latest(&self, _: &FrameId) -> bool {
        true
    }
}

#[test]
fn accessibility_denied_stop_path_is_a_permission_error() {
    let supervisor = Arc::new(Supervisor::new(Arc::new(FakeClock::new(0))));
    let paths = StopPaths::new(
        supervisor.clone(),
        &BackendSelection::Platform,
        ResumeToken::new("test-resume".to_owned()),
    );
    paths.state.lock().global = Some(Box::new(DeniedListener));

    let status = paths.start(&Chord::parse("ctrl+alt+shift+escape").unwrap());
    let refused = gate(
        &MutatingAction::Click,
        &supervisor,
        &StopPolicy::default(),
        &View,
        &View,
        None,
    );

    assert!(status.host_relay_live);
    assert_eq!(
        supervisor.status().global_failure,
        Some(StopPathFailure::AccessibilityDenied)
    );
    assert_eq!(status.stop_path, StopPathKind::HostRelay);
    assert!(
        refused.is_err(),
        "permission failure must never authorize input"
    );
    assert_eq!(refused.unwrap_err().code(), ErrorCode::PermissionDenied);
    assert_eq!(status.reason.as_deref(), Some("accessibility-denied"));
}

#[test]
fn successful_start_clears_the_previous_global_failure() {
    struct Live;
    impl StopPathListener for Live {
        fn start(&mut self, _: &Chord, sup: Arc<Supervisor>) -> Result<(), StopPathError> {
            sup.set_live(senpi_desktop_safety::StopPathId::Global, true);
            Ok(())
        }
        fn is_live(&self) -> bool {
            false
        }
        fn restart(&mut self) {}
    }
    let supervisor = Arc::new(Supervisor::new(Arc::new(FakeClock::new(0))));
    let paths = StopPaths::new(
        supervisor.clone(),
        &BackendSelection::Platform,
        ResumeToken::new("test".into()),
    );
    paths.state.lock().global = Some(Box::new(DeniedListener));
    let chord = Chord::parse("ctrl+alt+shift+escape").unwrap();
    paths.start(&chord);
    paths.state.lock().global = Some(Box::new(Live));
    let status = paths.start(&chord);
    assert!(status.global_live);
    assert_eq!(supervisor.status().global_failure, None);
    assert_eq!(status.reason, None);
}

#[test]
fn withheld_keys_are_reported_and_announced_until_they_return() {
    // Given: a listener that starts while the OS withholds key events
    struct Withheld;
    impl StopPathListener for Withheld {
        fn start(&mut self, _: &Chord, sup: Arc<Supervisor>) -> Result<(), StopPathError> {
            sup.set_withheld(senpi_desktop_safety::StopPathId::Global);
            Ok(())
        }
        fn is_live(&self) -> bool {
            false
        }
        fn restart(&mut self) {}
    }
    let supervisor = Arc::new(Supervisor::new(Arc::new(FakeClock::new(0))));
    let paths = StopPaths::new(
        supervisor.clone(),
        &BackendSelection::Platform,
        ResumeToken::new("test".into()),
    );
    paths.state.lock().global = Some(Box::new(Withheld));

    // When
    let status = paths.start(&Chord::parse("ctrl+alt+shift+escape").unwrap());

    // Then: the stop chord is reported as unavailable, with the cause
    assert!(!status.global_live);
    assert_eq!(status.stop_path, StopPathKind::HostRelay);
    assert_eq!(status.reason.as_deref(), Some("secure-input-active"));
    assert_eq!(
        paths.report().stop_reason.as_deref(),
        Some("secure-input-active")
    );
    assert!(paths.transition().is_some());
    assert!(paths.transition().is_none());

    // When: the keys return
    supervisor.set_live(senpi_desktop_safety::StopPathId::Global, true);

    // Then: the change is announced and no reason is left
    let announced = paths.transition().expect("the listener went live");
    assert!(announced.global_live);
    assert_eq!(announced.reason, None);
    assert_eq!(paths.report().stop_reason, None);
}

#[test]
fn report_reports_heartbeat_stale_for_stale_global_and_allowed_relay() {
    struct Live;
    impl StopPathListener for Live {
        fn start(&mut self, _: &Chord, sup: Arc<Supervisor>) -> Result<(), StopPathError> {
            sup.set_live(senpi_desktop_safety::StopPathId::Global, true);
            Ok(())
        }
        fn is_live(&self) -> bool {
            false
        }
        fn restart(&mut self) {}
    }

    let clock = Arc::new(FakeClock::new(0));
    let supervisor = Arc::new(Supervisor::new(clock.clone()));
    let paths = StopPaths::new(
        supervisor,
        &BackendSelection::Platform,
        ResumeToken::new("test".into()),
    );
    paths.state.lock().global = Some(Box::new(Live));
    let chord = Chord::parse("ctrl+alt+shift+escape").unwrap();
    paths.start(&chord);
    clock.advance(senpi_desktop_safety::HEARTBEAT_FRESH_MS + 1);
    assert_eq!(paths.status().reason.as_deref(), Some("heartbeat-stale"));
    assert_eq!(
        paths.report().stop_reason.as_deref(),
        Some("heartbeat-stale")
    );

    let relay_clock = Arc::new(FakeClock::new(0));
    let relay_sup = Arc::new(Supervisor::new(relay_clock.clone()));
    let relay_paths = StopPaths::new(
        relay_sup,
        &BackendSelection::Platform,
        ResumeToken::new("test".into()),
    );
    relay_paths.state.lock().global = None;
    relay_paths.state.lock().global_failure_reason = Some("invalid-chord".to_owned());
    relay_paths.set_policy(StopPolicy {
        allow_host_relay_only: true,
    });
    relay_paths.start(&chord);
    relay_clock.advance(senpi_desktop_safety::HEARTBEAT_FRESH_MS + 1);
    assert_eq!(
        relay_paths.status().reason.as_deref(),
        Some("heartbeat-stale")
    );
    assert_eq!(
        relay_paths.report().stop_reason.as_deref(),
        Some("heartbeat-stale")
    );
}

#[test]
fn stamp_preserves_backend_stop_reason_when_global_is_fresh() {
    let caps = DesktopCapabilities {
        stop_reason: Some("skylight-canary-failed".to_owned()),
        ..DesktopCapabilities::unavailable()
    };
    let fresh_global = StopReport {
        stop_path: "global".to_owned(),
        stop_reason: None,
    };
    assert_eq!(
        fresh_global.stamp(caps.clone()).stop_reason.as_deref(),
        Some("skylight-canary-failed")
    );

    let stale_global = StopReport {
        stop_path: "global".to_owned(),
        stop_reason: Some("heartbeat-stale".to_owned()),
    };
    assert_eq!(
        stale_global.stamp(caps).stop_reason.as_deref(),
        Some("heartbeat-stale")
    );
}
