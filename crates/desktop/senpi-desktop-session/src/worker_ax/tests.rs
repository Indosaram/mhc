use senpi_desktop_backend_fake::{FakeMethod, SinkOp};
use senpi_desktop_core::error::ErrorCode;
use senpi_desktop_core::protocol_params::{AxClickParams, AxElementAtParams};
use senpi_desktop_core::types::Target;
use serde_json::{json, Value};

use crate::request::{Op, Response};
use crate::test_support::{harness, Harness};

fn window(id: &str, pid: u32, x: u32) -> Value {
    json!({"id": id, "title": id, "app": "App", "pid": pid, "x": x, "y": 120,
           "width": 800, "height": 600, "focused": false, "elevated": null})
}

fn overlapping_windows() -> Value {
    json!({"windows": [window("202", 8, 100), window("101", 4242, 100)]})
}

/// A 2x display with one element around logical (100, 50) and one around
/// logical (200, 100).
fn scaled_display() -> Value {
    let button = |title: &str, x: u32, y: u32| {
        json!({"role": "button", "native_role": "AXButton", "title": title,
               "bounds": {"x": x, "y": y, "width": 20, "height": 20}, "actions": ["press"]})
    };
    json!({
        "displays": [{"id": "1", "name": "Retina", "x": 0, "y": 0, "width": 480, "height": 300,
                      "scale": 2.0, "pixelX": 0, "pixelY": 0, "pixelWidth": 960,
                      "pixelHeight": 600, "isPrimary": true}],
        "windows": [{"id": "101", "title": "App", "app": "App", "pid": 7, "x": 0, "y": 0,
                     "width": 480, "height": 300, "focused": true, "elevated": null}],
        "ax": {"101": {"role": "window", "native_role": "AXWindow", "title": "App",
                       "bounds": {"x": 0, "y": 0, "width": 480, "height": 300},
                       "children": [button("near", 90, 40), button("far", 190, 90)]}}
    })
}

/// The title of the element `ax.elementAt` finds at (200, 100) of the desktop.
fn title_at(harness: &mut Harness, frame_id: Option<String>) -> Result<Option<String>, ErrorCode> {
    let reply = harness.process(Op::AxElementAt(AxElementAtParams {
        target: "desktop".into(),
        x: 200.0,
        y: 100.0,
        frame_id,
    }));
    match reply {
        Ok(Response::MaybeNode(node)) => Ok(node.and_then(|node| node.title)),
        Ok(other) => panic!("unexpected reply: {other:?}"),
        Err(error) => Err(error.code),
    }
}

#[test]
fn element_at_maps_screenshot_pixels_through_the_named_frame() {
    // Given: a capture with two pixels per logical point.
    let mut harness = harness(&scaled_display());
    let frame = harness.capture("desktop");
    // When / Then: pixel (200, 100) is the logical point (100, 50); without a
    // frame the same numbers stay logical.
    assert_eq!(title_at(&mut harness, Some(frame)), Ok(Some("near".into())));
    assert_eq!(title_at(&mut harness, None), Ok(Some("far".into())));
}

#[test]
fn element_at_refuses_a_frame_that_is_no_longer_the_latest() {
    let mut harness = harness(&scaled_display());
    let old = harness.capture("desktop");
    harness.capture("desktop");
    assert_eq!(
        title_at(&mut harness, Some(old)),
        Err(ErrorCode::InvalidCoordinateFrame)
    );
}

fn click(harness: &mut Harness, reference: String) -> Result<Response, ErrorCode> {
    harness
        .process(Op::AxClick(AxClickParams {
            ref_: reference,
            opts: None,
        }))
        .map_err(|error| error.code)
}

fn pointer_targets(harness: &Harness) -> Vec<Target> {
    harness
        .sink
        .ops()
        .into_iter()
        .filter_map(|op| match op {
            SinkOp::Pointer { target, .. } => Some(target),
            _ => None,
        })
        .collect()
}

#[test]
fn focused_ax_click_targets_owner_not_first_overlapping_window() {
    // Given: B covers A's focused AX element and is enumerated first.
    let mut harness = harness(&overlapping_windows());
    let reference = harness.focused_ref();
    // When: the desktop-scoped ref is clicked without a screenshot.
    let result = harness.process(Op::AxClick(AxClickParams {
        ref_: reference,
        opts: None,
    }));
    // Then: only A receives coordinate input.
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(pointer_targets(&harness), [Target::Window("101".into())]);
}

#[test]
fn ax_click_ignores_unrelated_hit_test_target_provenance() {
    // Given: a hit test finds A's node even when the caller names B.
    let mut harness = harness(&overlapping_windows());
    let reference = match harness.process(Op::AxElementAt(AxElementAtParams {
        target: "202".into(),
        x: 120.0,
        y: 170.0,
        frame_id: None,
    })) {
        Ok(Response::MaybeNode(Some(node))) => node.ref_,
        other => panic!("hit test failed: {other:?}"),
    };
    // When
    let result = harness.process(Op::AxClick(AxClickParams {
        ref_: reference,
        opts: None,
    }));
    // Then: snapshot provenance is not evidence of element ownership.
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(pointer_targets(&harness), [Target::Window("101".into())]);
}

#[test]
fn ax_click_window_enumeration_failure_posts_no_input() {
    // Given: window availability cannot be established.
    let mut harness = harness(&overlapping_windows());
    let reference = harness.focused_ref();
    harness
        .faults
        .fail_next(FakeMethod::Windows, ErrorCode::WindowNotFound);
    // When
    let result = harness.process(Op::AxClick(AxClickParams {
        ref_: reference,
        opts: None,
    }));
    // Then: no pointer is delivered.
    assert_eq!(
        result.map_err(|error| error.code),
        Err(ErrorCode::WindowNotFound)
    );
    assert!(pointer_targets(&harness).is_empty());
}

#[test]
fn ax_click_refuses_an_unknown_owner_without_geometric_fallback() {
    // Given: B covers the focused element, whose owner the backend cannot name.
    let mut overlay = overlapping_windows();
    overlay["ax_owner_unknown"] = json!(true);
    let mut harness = harness(&overlay);
    let reference = harness.focused_ref();
    // When
    let result = click(&mut harness, reference);
    // Then: refused before any pointer event; B is not chosen by geometry.
    assert_eq!(result, Err(ErrorCode::AxFailed));
    assert!(pointer_targets(&harness).is_empty());
}

#[test]
fn ax_click_refuses_when_the_owner_no_longer_contains_the_centre() {
    // Given: A has moved off its element's centre, which B still covers.
    let mut harness =
        harness(&json!({"windows": [window("202", 8, 100), window("101", 4242, 1000)]}));
    let reference = harness.focused_ref();
    // When
    let result = click(&mut harness, reference);
    // Then: neither A nor B receives input.
    assert_eq!(result, Err(ErrorCode::AxFailed));
    assert!(pointer_targets(&harness).is_empty());
}
