//! Wayland capture through the ScreenCast portal and PipeWire, with
//! libpipewire loaded at runtime (`libloading`): one frame per monitor
//! stream, composited at the portal's logical positions like the X11
//! desktop composite. Absent libpipewire, capture stays on the Screenshot
//! portal.

mod ffi;
#[cfg(test)]
mod geometry_tests;
mod lib;
#[cfg(test)]
mod live_tests;
mod pixels;
mod pod;
mod screencast;
mod selection;
#[cfg(test)]
mod selection_tests;
mod stream;
#[cfg(test)]
mod tests;
mod window;

use image::{imageops, RgbaImage};
use senpi_desktop_core::types::DesktopDisplay;
use tokio::runtime::Runtime;

use super::layout::{monitor_size, EisRegion};
use screencast::{Cast, MonitorStream};
pub(super) use selection::select_capture;
use stream::GrabError;
pub use window::crop_window;

pub const DISPLAY_PREFIX: &str = "wayland-screencast-";

#[derive(Debug)]
pub enum CastError {
    /// libpipewire is not installed: use the Screenshot portal instead.
    Unavailable(String),
    Refused(String),
    Failed(String),
}

/// Where the composite's logical geometry came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Geometry {
    /// Every stream reported its logical size.
    Reported,
    /// A stream without a size took it from the libei region at its position.
    FromEis,
    /// A stream reported no size and no libei region proves one.
    Unknown,
}

pub struct Composite {
    pub image: RgbaImage,
    pub displays: Vec<DesktopDisplay>,
    pub geometry: Geometry,
}

pub struct ScreenCast {
    cast: Option<Cast>,
}

impl ScreenCast {
    pub const fn new() -> Self {
        Self { cast: None }
    }

    pub fn capture(
        &mut self,
        runtime: &Runtime,
        eis: Option<&[EisRegion]>,
    ) -> Result<Composite, CastError> {
        let pipewire =
            lib::pipewire().map_err(|reason| CastError::Unavailable(reason.to_owned()))?;
        if self.cast.is_none() {
            let cast = screencast::start(runtime).map_err(|(refused, message)| {
                if refused {
                    CastError::Refused(message)
                } else {
                    CastError::Failed(message)
                }
            })?;
            self.cast = Some(cast);
        }
        let grabbed = self.cast.as_ref().map(|cast| {
            grab_all(&cast.monitors, |monitor| {
                let fd = cast
                    .remote()
                    .map_err(|error| GrabError::Connect(format!("PipeWire remote fd: {error}")))?;
                stream::grab_frame(pipewire, monitor.node, fd)
            })
        });
        match grabbed {
            Some(Ok(frames)) => Ok(composite(&frames, eis)),
            Some(Err(error)) => {
                if !keeps_cast(&error) {
                    self.cast = None;
                }
                Err(CastError::Failed(error.to_string()))
            }
            None => Err(CastError::Failed("ScreenCast session missing".to_owned())),
        }
    }
}

/// One frame per monitor. A monitor that sends none in time is asked once more
/// on the same cast, so `Timeout` comes back only for two in a row.
fn grab_all(
    monitors: &[MonitorStream],
    mut grab: impl FnMut(&MonitorStream) -> Result<RgbaImage, GrabError>,
) -> Result<Vec<(MonitorStream, RgbaImage)>, GrabError> {
    monitors
        .iter()
        .map(|monitor| {
            let grabbed = match grab(monitor) {
                Err(GrabError::Timeout) => grab(monitor),
                grabbed => grabbed,
            };
            grabbed.map(|image| (*monitor, image))
        })
        .collect()
}

/// Whether the cast outlives a failure of [`grab_all`]. Dropping it makes the
/// next capture ask the user to share the screen again, so only a cast that is
/// dead, or silent twice in a row, is dropped.
const fn keeps_cast(error: &GrabError) -> bool {
    match error {
        GrabError::Format(_) => true,
        GrabError::Timeout | GrabError::Stream(_) | GrabError::Connect(_) => false,
    }
}

/// Monitors sit at their logical positions; pixels scale by frame / logical
/// size (a HiDPI monitor streams more pixels than its logical size).
/// A stream's logical size: reported by the portal, else proven by the
/// libei region at its position, else unknown (the pixel size stands in so
/// the image can still be shown).
fn logical_size(
    monitor: &MonitorStream,
    image: &RgbaImage,
    eis: Option<&[EisRegion]>,
) -> ((u32, u32), Geometry) {
    let reported = monitor
        .size
        .and_then(|(w, h)| Some((u32::try_from(w).ok()?, u32::try_from(h).ok()?)))
        .filter(|(w, h)| *w > 0 && *h > 0);
    if let Some(size) = reported {
        return (size, Geometry::Reported);
    }
    match eis
        .and_then(|regions| monitor_size(monitor.position, image.width(), image.height(), regions))
    {
        Some(size) => (size, Geometry::FromEis),
        None => ((image.width(), image.height()), Geometry::Unknown),
    }
}

/// Displays keep the compositor's global logical coordinates, which pointer
/// input and AT-SPI windows use; only their pixel offsets start at the
/// composite's corner. All offsets use the largest scale of any monitor: with
/// each monitor's own, a 1x tile right of a 2x one would land inside it.
fn composite(frames: &[(MonitorStream, RgbaImage)], eis: Option<&[EisRegion]>) -> Composite {
    let mut geometry = Geometry::Reported;
    let min_x = frames
        .iter()
        .map(|(monitor, _)| monitor.position.0)
        .min()
        .unwrap_or(0);
    let min_y = frames
        .iter()
        .map(|(monitor, _)| monitor.position.1)
        .min()
        .unwrap_or(0);
    let sizes: Vec<((u32, u32), Geometry)> = frames
        .iter()
        .map(|(monitor, image)| logical_size(monitor, image, eis))
        .collect();
    let layout_scale = frames
        .iter()
        .zip(&sizes)
        .flat_map(|((_, image), &((logical_w, logical_h), _))| {
            [
                f64::from(image.width()) / f64::from(logical_w),
                f64::from(image.height()) / f64::from(logical_h),
            ]
        })
        .fold(0.0, f64::max);
    let displays: Vec<DesktopDisplay> = frames
        .iter()
        .zip(sizes)
        .enumerate()
        .map(
            |(index, ((monitor, image), ((logical_w, logical_h), source)))| {
                geometry = match (geometry, source) {
                    (Geometry::Unknown, _) | (_, Geometry::Unknown) => Geometry::Unknown,
                    (Geometry::FromEis, _) | (_, Geometry::FromEis) => Geometry::FromEis,
                    (Geometry::Reported, Geometry::Reported) => Geometry::Reported,
                };
                let scale = f64::from(image.width()) / f64::from(logical_w);
                let (x, y) = monitor.position;
                DesktopDisplay {
                    id: format!("{DISPLAY_PREFIX}{index}"),
                    name: format!("Wayland monitor {index}"),
                    x,
                    y,
                    width: logical_w,
                    height: logical_h,
                    scale,
                    pixel_x: scaled(x.saturating_sub(min_x), layout_scale),
                    pixel_y: scaled(y.saturating_sub(min_y), layout_scale),
                    pixel_width: image.width(),
                    pixel_height: image.height(),
                    is_primary: index == 0,
                }
            },
        )
        .collect();
    let width = displays
        .iter()
        .map(|d| d.pixel_x.saturating_add(d.pixel_width))
        .max()
        .unwrap_or(1);
    let height = displays
        .iter()
        .map(|d| d.pixel_y.saturating_add(d.pixel_height))
        .max()
        .unwrap_or(1);
    let mut canvas = RgbaImage::new(width, height);
    for (display, (_, image)) in displays.iter().zip(frames) {
        imageops::replace(
            &mut canvas,
            image,
            i64::from(display.pixel_x),
            i64::from(display.pixel_y),
        );
    }
    Composite {
        image: canvas,
        displays,
        geometry,
    }
}

fn scaled(offset: i32, scale: f64) -> u32 {
    let pixels = (f64::from(offset.max(0)) * scale).round();
    if pixels >= f64::from(u32::MAX) {
        u32::MAX
    } else {
        // Non-negative and below u32::MAX by the guards above.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let whole = pixels as u32;
        whole
    }
}
