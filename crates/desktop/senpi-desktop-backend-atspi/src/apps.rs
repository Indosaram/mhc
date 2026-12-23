//! Applications and their top-level frames: window enumeration, the frame a
//! `DesktopWindow` maps to, hit-testing, and the focused element.

use std::cmp::Reverse;

use atspi::{Role, State};
use senpi_desktop_core::error::{CoreResult, DesktopError};
use senpi_desktop_core::types::DesktopWindow;

use crate::bus::{AtSpiBus, BusError, BusResult, CallBudget, Extents, ScreenPoint};

/// Enumeration cap, matching oh-my-pi's window list.
const MAX_WINDOWS: usize = 48;
/// Frames smaller than this on either edge are tooltips and popups.
const MIN_WINDOW_EDGE: i32 = 16;
/// Depth guard for the focused-element search.
const MAX_FOCUS_DEPTH: u8 = 40;
/// Depth guard for the walk from an element up to its frame.
const MAX_OWNER_DEPTH: u8 = 64;

/// Runs `scan`, a pass over every application, under the scan budget.
fn scanning<B: AtSpiBus, T>(bus: &mut B, scan: impl FnOnce(&mut B) -> T) -> T {
    bus.set_call_budget(CallBudget::Scan);
    let found = scan(bus);
    bus.set_call_budget(CallBudget::Direct);
    found
}

/// A scan's reading of one reply: an application that did not answer in time
/// is not asked again (`Err`); any other failure only leaves that value out.
fn unless_hung<T>(reply: BusResult<T>) -> BusResult<Option<T>> {
    match reply {
        Ok(value) => Ok(Some(value)),
        Err(BusError::Failed(_)) => Ok(None),
        Err(hung @ BusError::NoReply(_)) => Err(hung),
    }
}

fn report_hung(error: &BusError) {
    eprintln!("senpi-desktop-backend-atspi: an application was left out: {error}");
}

/// Every top-level frame of every registered application, in registry order.
/// An application that hangs keeps the frames it already described.
pub(crate) fn windows<B: AtSpiBus>(bus: &mut B) -> CoreResult<Vec<DesktopWindow>> {
    let apps = bus.applications().map_err(DesktopError::ax_failed)?;
    Ok(scanning(bus, |bus| {
        let mut windows = Vec::new();
        for app in apps {
            if let Err(hung) = app_windows(bus, &app, &mut windows) {
                report_hung(&hung);
            }
            if windows.len() == MAX_WINDOWS {
                break;
            }
        }
        windows
    }))
}

/// Appends `app`'s top-level frames to `windows`, up to [`MAX_WINDOWS`].
fn app_windows<B: AtSpiBus>(
    bus: &mut B,
    app: &B::Node,
    windows: &mut Vec<DesktopWindow>,
) -> BusResult<()> {
    let app_name = unless_hung(bus.name(app))?.unwrap_or_default();
    let pid = bus.process_id(app);
    for frame in unless_hung(frames(bus, app))?.unwrap_or_default() {
        let Some(extents) = unless_hung(bus.extents(&frame))? else {
            continue;
        };
        if extents.width < MIN_WINDOW_EDGE || extents.height < MIN_WINDOW_EDGE {
            continue;
        }
        let focused = unless_hung(bus.state(&frame))?.is_some_and(|states| {
            states.contains(State::Focused) || states.contains(State::Active)
        });
        windows.push(DesktopWindow {
            id: bus.object_id(&frame),
            title: unless_hung(bus.name(&frame))?.unwrap_or_default(),
            app: app_name.clone(),
            pid,
            x: extents.x,
            y: extents.y,
            width: extents.width.unsigned_abs(),
            height: extents.height.unsigned_abs(),
            focused,
            elevated: None,
        });
        if windows.len() == MAX_WINDOWS {
            break;
        }
    }
    Ok(())
}

/// The children of `app` that are frames, dialogs, or windows. Children whose
/// role cannot be read are left out, unless `app` has stopped answering.
pub(crate) fn frames<B: AtSpiBus>(bus: &mut B, app: &B::Node) -> BusResult<Vec<B::Node>> {
    let mut frames = Vec::new();
    for child in bus.children(app)? {
        if matches!(
            unless_hung(bus.role(&child))?,
            Some(Role::Frame | Role::Dialog | Role::Window)
        ) {
            frames.push(child);
        }
    }
    Ok(frames)
}

/// The application owning `win`: the one whose bus connection belongs to
/// `win.pid`, else the last one whose name matches the window's app or title.
fn app_for_window<B: AtSpiBus>(bus: &mut B, win: &DesktopWindow) -> BusResult<B::Node> {
    let mut name_match = None;
    for app in bus.applications()? {
        let name = bus.name(&app).unwrap_or_default();
        if name.eq_ignore_ascii_case(&win.app) || (!name.is_empty() && win.title.contains(&name)) {
            name_match = Some(app.clone());
        }
        if win.pid.is_some() && bus.process_id(&app) == win.pid {
            return Ok(app);
        }
    }
    name_match.ok_or_else(|| {
        BusError::Failed(format!(
            "application '{}' (pid {:?}) not found",
            win.app, win.pid
        ))
    })
}

/// Sum of edge differences between a frame's extents and the window's rect.
pub(crate) fn bounds_distance(extents: Extents, win: &DesktopWindow) -> u64 {
    let gap = |a: i64, b: i64| (a - b).unsigned_abs();
    gap(extents.x.into(), win.x.into())
        + gap(extents.y.into(), win.y.into())
        + gap(extents.width.into(), win.width.into())
        + gap(extents.height.into(), win.height.into())
}

/// The frame of `win`'s application that is `win`: a title match first, then
/// the nearest bounds, then registry order.
pub(crate) fn window_root<B: AtSpiBus>(bus: &mut B, win: &DesktopWindow) -> CoreResult<B::Node> {
    let pick = |bus: &mut B| -> BusResult<B::Node> {
        let app = app_for_window(bus, win)?;
        frames(bus, &app)?
            .into_iter()
            .min_by_key(|frame| {
                let title_matches = bus.name(frame).is_ok_and(|title| title == win.title);
                let distance = bus
                    .extents(frame)
                    .map_or(u64::MAX, |extents| bounds_distance(extents, win));
                (Reverse(title_matches), distance)
            })
            .ok_or_else(|| {
                BusError::Failed(format!("no frame or dialog found for '{}'", win.title))
            })
    };
    pick(bus).map_err(|err| DesktopError::ax_failed(format!("AT-SPI window root: {err}")))
}

/// The top-level frame holding `node`: the ancestor whose parent is its
/// application, when that ancestor is a frame, dialog, or window.
pub(crate) fn frame_of<B: AtSpiBus>(bus: &mut B, node: &B::Node) -> CoreResult<Option<B::Node>> {
    let mut current = node.clone();
    for _ in 0..MAX_OWNER_DEPTH {
        let parent = bus.parent(&current).map_err(DesktopError::ax_failed)?;
        if bus.is_null(&parent) {
            return Ok(None);
        }
        if bus.role(&parent).map_err(DesktopError::ax_failed)? == Role::Application {
            let role = bus.role(&current).map_err(DesktopError::ax_failed)?;
            return Ok(matches!(role, Role::Frame | Role::Dialog | Role::Window).then_some(current));
        }
        current = parent;
    }
    Ok(None)
}

/// Rounds a global logical coordinate to the nearest screen pixel.
fn screen_coordinate(value: f64) -> i32 {
    // Clamped into i32 range first, so the cast is exact.
    value
        .round()
        .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
}

/// How likely a frame is the one the user sees at a point it shares with
/// others, best first. AT-SPI reports no stacking order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum OnTop {
    Active,
    Focused,
    Unknown,
}

/// The deepest element under a global point. Where frames overlap, the active
/// one is asked, then the focused one, then the first in registry order.
pub(crate) fn element_at<B: AtSpiBus>(bus: &mut B, x: f64, y: f64) -> CoreResult<Option<B::Node>> {
    let point = ScreenPoint {
        x: screen_coordinate(x),
        y: screen_coordinate(y),
    };
    let apps = bus.applications().map_err(DesktopError::ax_failed)?;
    let under_point = scanning(bus, |bus| {
        let mut under_point = Vec::new();
        for app in apps {
            match app_frames_at(bus, &app, point) {
                Ok(frames) => under_point.extend(frames),
                Err(hung) => report_hung(&hung),
            }
        }
        under_point
    });
    let Some((_, frame)) = under_point.into_iter().min_by_key(|&(on_top, _)| on_top) else {
        return Ok(None);
    };
    let found = bus
        .accessible_at_point(&frame, point)
        .map_err(DesktopError::ax_failed)?;
    Ok((!bus.is_null(&found)).then_some(found))
}

/// `app`'s frames that contain `point`, in its own order.
fn app_frames_at<B: AtSpiBus>(
    bus: &mut B,
    app: &B::Node,
    point: ScreenPoint,
) -> BusResult<Vec<(OnTop, B::Node)>> {
    let mut found = Vec::new();
    for frame in unless_hung(frames(bus, app))?.unwrap_or_default() {
        if !unless_hung(bus.contains(&frame, point))?.unwrap_or(false) {
            continue;
        }
        let on_top = match unless_hung(bus.state(&frame))? {
            Some(states) if states.contains(State::Active) => OnTop::Active,
            Some(states) if states.contains(State::Focused) => OnTop::Focused,
            Some(_) | None => OnTop::Unknown,
        };
        found.push((on_top, frame));
    }
    Ok(found)
}

/// The first element in depth-first order whose state holds `Focused`.
pub(crate) fn focused_element<B: AtSpiBus>(bus: &mut B) -> CoreResult<Option<B::Node>> {
    let apps = bus.applications().map_err(DesktopError::ax_failed)?;
    Ok(scanning(bus, |bus| {
        for app in apps {
            match find_focused(bus, app, 0) {
                Ok(None) => {}
                Ok(found) => return found,
                Err(hung) => report_hung(&hung),
            }
        }
        None
    }))
}

fn find_focused<B: AtSpiBus>(bus: &mut B, node: B::Node, depth: u8) -> BusResult<Option<B::Node>> {
    if depth > MAX_FOCUS_DEPTH {
        return Ok(None);
    }
    if unless_hung(bus.state(&node))?.is_some_and(|states| states.contains(State::Focused)) {
        return Ok(Some(node));
    }
    for child in unless_hung(bus.children(&node))?.unwrap_or_default() {
        if let Some(found) = find_focused(bus, child, depth + 1)? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}
