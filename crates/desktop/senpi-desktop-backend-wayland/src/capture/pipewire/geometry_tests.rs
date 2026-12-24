//! A ScreenCast stream that reports no logical size must not silently mean
//! scale 1: its size comes from the libei region at its position, or the
//! composite's geometry is unknown.

use image::RgbaImage;
use senpi_desktop_core::frame::FrameGeometry;

use super::screencast::MonitorStream;
use super::{composite, Geometry};
use crate::capture::layout::EisRegion;

const fn monitor(node: u32, position: (i32, i32), size: Option<(i32, i32)>) -> MonitorStream {
    MonitorStream {
        node,
        position,
        size,
    }
}

const fn region(x: u32, width: u32, height: u32, scale: f32) -> EisRegion {
    EisRegion {
        x,
        y: 0,
        width,
        height,
        scale,
    }
}

#[test]
fn a_stream_without_a_size_and_no_eis_layout_has_unknown_geometry() {
    for unsized_monitor in [monitor(1, (0, 0), None), monitor(2, (0, 0), Some((0, 0)))] {
        let cast = composite(&[(unsized_monitor, RgbaImage::new(1920, 1080))], None);
        assert_eq!(cast.geometry, Geometry::Unknown, "{unsized_monitor:?}");
    }
}

#[test]
fn a_stream_without_a_size_takes_its_logical_size_from_the_eis_region() {
    let regions = [region(0, 1280, 720, 2.0)];

    let cast = composite(
        &[(monitor(1, (0, 0), None), RgbaImage::new(2560, 1440))],
        Some(&regions),
    );

    assert_eq!(cast.geometry, Geometry::FromEis);
    let display = &cast.displays[0];
    assert_eq!(
        (display.width, display.height, display.scale),
        (1280, 720, 2.0)
    );
    assert_eq!(
        FrameGeometry::for_displays(&cast.displays).map_point(1000.0, 600.0, None),
        Ok((500.0, 300.0))
    );
}

#[test]
fn an_eis_region_that_does_not_fit_the_unsized_frame_leaves_geometry_unknown() {
    let regions = [region(0, 1280, 720, 1.5)];

    let cast = composite(
        &[(monitor(1, (0, 0), None), RgbaImage::new(2560, 1440))],
        Some(&regions),
    );

    assert_eq!(cast.geometry, Geometry::Unknown);
}

#[test]
fn one_unsized_stream_makes_the_whole_composite_unknown() {
    let sized = monitor(1, (0, 0), Some((1280, 720)));
    let unsized_monitor = monitor(2, (1280, 0), None);
    let regions = [region(0, 1280, 720, 2.0)];

    let cast = composite(
        &[
            (sized, RgbaImage::new(2560, 1440)),
            (unsized_monitor, RgbaImage::new(1920, 1080)),
        ],
        Some(&regions),
    );

    assert_eq!(
        cast.geometry,
        Geometry::Unknown,
        "no region sits at (1280, 0)"
    );
}

/// Two shared monitors of `first` and `second` (position, scale), each 1920x1080
/// logical; asserts that their tiles are disjoint and that a pixel of each
/// tile maps to its own monitor.
fn assert_tiles_map_to_their_monitors(first: ((i32, i32), u32), second: ((i32, i32), u32)) {
    let monitors = [first, second];
    let frames = monitors.map(|(position, scale)| {
        (
            monitor(1, position, Some((1920, 1080))),
            RgbaImage::new(1920 * scale, 1080 * scale),
        )
    });

    let displays = composite(&frames, None).displays;

    let [a, b] = displays.as_slice() else {
        panic!("two displays expected: {displays:?}");
    };
    assert!(
        a.pixel_x + a.pixel_width <= b.pixel_x
            || b.pixel_x + b.pixel_width <= a.pixel_x
            || a.pixel_y + a.pixel_height <= b.pixel_y
            || b.pixel_y + b.pixel_height <= a.pixel_y,
        "the tiles overlap: {displays:?}"
    );
    let frame = FrameGeometry::for_displays(&displays);
    for (display, ((x, y), scale)) in displays.iter().zip(monitors) {
        // 100 logical points into the monitor, both ways.
        let inside = 100 * scale;
        let mapped = frame.map_point(
            f64::from(display.pixel_x + inside),
            f64::from(display.pixel_y + inside),
            None,
        );
        assert_eq!(
            mapped,
            Ok((f64::from(x) + 100.0, f64::from(y) + 100.0)),
            "{display:?}"
        );
    }
}

#[test]
fn a_click_on_mixed_scale_monitors_maps_to_the_monitor_under_the_pixel() {
    for (first, second) in [
        // 2x left of 1x, the mirrored order, and one above the other.
        (((0, 0), 2), ((1920, 0), 1)),
        (((0, 0), 1), ((1920, 0), 2)),
        (((0, 0), 2), ((0, 1080), 1)),
        // The portal may list the right-hand monitor first.
        (((1920, 0), 1), ((0, 0), 2)),
    ] {
        assert_tiles_map_to_their_monitors(first, second);
    }
}

#[test]
fn the_gap_beside_a_low_scale_tile_is_no_input_coordinate() {
    let frames = [
        (
            monitor(1, (0, 0), Some((1920, 1080))),
            RgbaImage::new(1920, 1080),
        ),
        (
            monitor(2, (1920, 0), Some((1920, 1080))),
            RgbaImage::new(3840, 2160),
        ),
    ];

    let displays = composite(&frames, None).displays;

    assert_eq!(displays[1].pixel_x, 3840);
    assert!(FrameGeometry::for_displays(&displays)
        .map_point(3000.0, 500.0, None)
        .is_err());
}

/// M-54: with only the right-hand monitor shared, its pixels still mean its
/// place on the whole desktop.
#[test]
fn a_shared_monitor_keeps_its_global_position() {
    let shared = monitor(1, (1920, 0), Some((1920, 1080)));

    let cast = composite(&[(shared, RgbaImage::new(1920, 1080))], None);

    let display = &cast.displays[0];
    assert_eq!((display.x, display.pixel_x), (1920, 0));
    assert_eq!(cast.image.dimensions(), (1920, 1080));
    assert_eq!(
        FrameGeometry::for_displays(&cast.displays).map_point(0.0, 0.0, None),
        Ok((1920.0, 0.0))
    );
}

#[test]
fn streams_that_report_their_size_need_no_eis_layout() {
    let cast = composite(
        &[(
            monitor(1, (0, 0), Some((1280, 720))),
            RgbaImage::new(2560, 1440),
        )],
        None,
    );
    assert_eq!(cast.geometry, Geometry::Reported);
    assert_eq!(cast.displays[0].scale, 2.0);
}
