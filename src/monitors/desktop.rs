//! Flinch's desktop space on Linux and macOS, where the system lays displays out in logical
//! pixels (Wayland's `xdg-output` space, macOS points): every display sits at its logical place
//! times the highest display scale, so no display loses detail and displays at different scales
//! meet without gaps. Each platform measures its displays (`platform::measured`); the queries
//! here build the desktop from them.

use super::{MonitorInfo, platform};

/// A display's own pixels and its place in the system's logical desktop space.
pub(super) struct Measured {
  /// The platform's name for the display, which per-display screenshots are placed by.
  pub(super) name: Option<String>,
  /// The name shown to the user.
  pub(super) description: Option<String>,
  /// The current mode, upright.
  pub(super) native: (u32, u32),
  pub(super) logical_position: (i32, i32),
  pub(super) logical_size: (i32, i32),
  /// Native pixels per logical pixel.
  pub(super) scale: f64,
  /// The user's main display. Wayland does not name one, so the one at the origin stands in.
  pub(super) primary: bool,
}

/// Each display with its platform name, as a monitor in the desktop space, and its own size.
pub(super) type Layout = Vec<(Option<String>, MonitorInfo, (u32, u32))>;

/// The scale of Flinch's desktop space: the highest display's, so no display loses detail, as
/// grim, KWin and GNOME lay out whole-desktop screenshots. Every display sits at its logical place
/// times this scale, so displays at different scales meet without gaps.
pub(super) fn desktop_scale(scales: impl IntoIterator<Item = f64>) -> f64 {
  scales
    .into_iter()
    .filter(|scale| scale.is_finite() && *scale > 0.0)
    .fold(None, |highest: Option<f64>, scale| {
      Some(highest.map_or(scale, |highest| highest.max(scale)))
    })
    .unwrap_or(1.0)
}

/// Whether a display is drawn at its own pixels in the desktop space.
fn at_desktop_scale(output: &Measured, scale: f64) -> bool {
  (output.scale - scale).abs() <= scale * 1e-6
}

/// A display as a monitor in the desktop space (`desktop_scale`). Edges are rounded rather than
/// sizes, so neighbours meet exactly; a display at the desktop scale keeps its own size.
pub(super) fn monitor(output: &Measured, index: usize, scale: f64) -> Option<MonitorInfo> {
  let (logical_x, logical_y) = output.logical_position;
  let (logical_width, logical_height) = output.logical_size;
  let edge = |value: i32| (f64::from(value) * scale).round() as i32;
  let (x, y) = (edge(logical_x), edge(logical_y));
  let (width, height) = if at_desktop_scale(output, scale) {
    output.native
  } else {
    (
      u32::try_from(edge(logical_x + logical_width) - x).ok()?,
      u32::try_from(edge(logical_y + logical_height) - y).ok()?,
    )
  };
  Some(MonitorInfo {
    id: format!("{x},{y},{width}x{height}"),
    name: output
      .description
      .clone()
      .or_else(|| output.name.clone())
      .unwrap_or_else(|| format!("Display {}", index + 1)),
    x,
    y,
    width,
    height,
    is_primary: output.primary,
    dpi_scale: scale,
    logical_x,
    logical_y,
    logical_width: u32::try_from(logical_width).ok()?,
    logical_height: u32::try_from(logical_height).ok()?,
  })
}

/// The measured displays, each with its index among all the platform's displays, laid out.
pub(super) fn arrange(measured: &[(usize, Measured)]) -> Layout {
  let scale = desktop_scale(measured.iter().map(|(_, output)| output.scale));
  measured
    .iter()
    .filter_map(|(index, output)| {
      monitor(output, *index, scale).map(|monitor| (output.name.clone(), monitor, output.native))
    })
    .collect()
}

fn current() -> Result<Layout, String> {
  platform::measured().map(|measured| arrange(&measured))
}

pub fn list_monitors() -> Vec<MonitorInfo> {
  match current() {
    Ok(layout) => layout.into_iter().map(|(_, monitor, _)| monitor).collect(),
    Err(error) => {
      platform::report(error);
      Vec::new()
    },
  }
}

/// Each display's platform name (`wl_output`'s, such as `DP-1`, or the macOS display ID) with the
/// monitor it is, for placing per-display screenshots on the desktop.
pub(crate) fn named_monitors() -> Result<Vec<(Option<String>, MonitorInfo)>, String> {
  Ok(
    current()?
      .into_iter()
      .map(|(name, monitor, _)| (name, monitor))
      .collect(),
  )
}

/// A recording reads one display's own pixels: `capture`'s area moves from the desktop space onto
/// the native pixels of the monitor holding its top-left corner, and the monitors come back at
/// their native sizes (each keeps its desktop origin). Displays at the desktop scale are unchanged.
pub(crate) fn native_recording_area(
  capture: &mut crate::video::capture::CaptureConfig,
) -> Vec<MonitorInfo> {
  match current() {
    Ok(layout) => {
      let (area, monitors) = native_area(
        &layout,
        (capture.x, capture.y, capture.width, capture.height),
      );
      (capture.x, capture.y, capture.width, capture.height) = area;
      monitors
    },
    Err(error) => {
      platform::report(error);
      Vec::new()
    },
  }
}

/// The display a recording names by its identity (`x,y,WxH`, `video::native`): its platform name
/// (the macOS display ID) and the monitor as `native_recording_area` gives it, at its own pixels.
#[cfg(target_os = "macos")]
pub(crate) fn display_with_id(identity: &str) -> Option<(String, MonitorInfo)> {
  let layout = current().map_err(platform::report).ok()?;
  layout
    .into_iter()
    .find_map(|(name, monitor, (width, height))| {
      if format!("{},{},{width}x{height}", monitor.x, monitor.y) != identity {
        return None;
      }
      Some((
        name?,
        MonitorInfo {
          width,
          height,
          ..monitor
        },
      ))
    })
}

/// An area `(x, y, width, height)` and the monitors, as `native_recording_area` gives them.
type Area = (i32, i32, u32, u32);

pub(super) fn native_area(
  layout: &[(Option<String>, MonitorInfo, (u32, u32))],
  (x, y, width, height): Area,
) -> (Area, Vec<MonitorInfo>) {
  let mut area = (x, y, width, height);
  if let Some((_, monitor, (native_width, native_height))) = layout
    .iter()
    .find(|(_, monitor, _)| monitor.contains_point(x, y))
    && (monitor.width, monitor.height) != (*native_width, *native_height)
  {
    let along = |offset: i64, desktop: u32, native: u32, round: fn(f64) -> f64| {
      let scaled = round(offset as f64 * f64::from(native) / f64::from(desktop.max(1)));
      (scaled.max(0.0) as i64).min(i64::from(native))
    };
    let left = along(
      i64::from(x - monitor.x),
      monitor.width,
      *native_width,
      f64::floor,
    );
    let top = along(
      i64::from(y - monitor.y),
      monitor.height,
      *native_height,
      f64::floor,
    );
    let right = along(
      i64::from(x - monitor.x) + i64::from(width),
      monitor.width,
      *native_width,
      f64::ceil,
    );
    let bottom = along(
      i64::from(y - monitor.y) + i64::from(height),
      monitor.height,
      *native_height,
      f64::ceil,
    );
    area = (
      monitor.x + left as i32,
      monitor.y + top as i32,
      (right - left) as u32,
      (bottom - top) as u32,
    );
  }
  let monitors = layout
    .iter()
    .map(|(_, monitor, (width, height))| MonitorInfo {
      width: *width,
      height: *height,
      ..monitor.clone()
    })
    .collect();
  (area, monitors)
}

pub fn monitor_at_point_impl(x: i32, y: i32) -> Option<MonitorInfo> {
  list_monitors()
    .into_iter()
    .find(|monitor| monitor.contains_point(x, y))
}
