//! Display layout on macOS from CoreGraphics: each active display's bounds in points (the global
//! display space, with the main display's top-left corner at the origin and y growing down) and
//! its current mode's pixels per point. A display that mirrors another adds nothing to the
//! desktop. The desktop space built from the displays is `super::desktop`'s; the cursor is placed
//! in it the same way. If the query fails every answer is "unknown", and the first failure logs why.

use super::desktop::{Measured, desktop_scale};
use objc2_core_graphics::{
  CGDirectDisplayID, CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayIsBuiltin,
  CGDisplayMirrorsDisplay, CGDisplayMode, CGError, CGEvent, CGGetActiveDisplayList,
  kCGNullDirectDisplay,
};

pub(super) fn report(error: impl std::fmt::Display) {
  static REPORTED: std::sync::Once = std::sync::Once::new();
  REPORTED.call_once(|| tracing::warn!(%error, "Monitor detection is not available"));
}

/// More displays than a Mac can drive.
const MAX_DISPLAYS: usize = 64;

/// The active displays, the main display first.
fn active_displays() -> Result<Vec<CGDirectDisplayID>, String> {
  let mut displays = [kCGNullDirectDisplay; MAX_DISPLAYS];
  let mut count = 0u32;
  // SAFETY: `displays` holds `MAX_DISPLAYS` IDs and `count` is a valid `u32`.
  let error =
    unsafe { CGGetActiveDisplayList(MAX_DISPLAYS as u32, displays.as_mut_ptr(), &mut count) };
  if error != CGError::Success {
    return Err(format!(
      "CoreGraphics cannot list the displays (error {})",
      error.0
    ));
  }
  Ok(displays[..(count as usize).min(MAX_DISPLAYS)].to_vec())
}

/// One display as CoreGraphics describes it.
struct Display {
  id: CGDirectDisplayID,
  builtin: bool,
  /// Origin and size in points.
  bounds: (f64, f64, f64, f64),
  /// The current mode's width in points and in pixels, both in the mode's own orientation.
  mode_width: (usize, usize),
}

/// A display's pixels from its bounds and its mode's pixels per point; a display with no usable
/// size or mode is left out.
fn measure(display: &Display, index: usize) -> Option<Measured> {
  let (x, y, width, height) = display.bounds;
  let (points, pixels) = display.mode_width;
  if points == 0 || pixels == 0 || !(width > 0.0 && height > 0.0) {
    return None;
  }
  let scale = pixels as f64 / points as f64;
  let native = |points: f64| u32::try_from((points * scale).round() as i64).ok();
  Some(Measured {
    name: Some(display.id.to_string()),
    description: Some(if display.builtin {
      "Built-in Display".to_owned()
    } else {
      format!("Display {}", index + 1)
    }),
    native: (native(width)?, native(height)?),
    logical_position: (x.round() as i32, y.round() as i32),
    // macOS puts the main display at the origin.
    primary: (x.round() as i32, y.round() as i32) == (0, 0),
    logical_size: (width.round() as i32, height.round() as i32),
    scale,
  })
}

/// The displays, measured for the desktop space (`super::desktop`).
pub(super) fn measured() -> Result<Vec<(usize, Measured)>, String> {
  let measured: Vec<(usize, Measured)> = active_displays()?
    .into_iter()
    .filter(|id| CGDisplayMirrorsDisplay(*id) == kCGNullDirectDisplay)
    .enumerate()
    .filter_map(|(index, id)| {
      let bounds = CGDisplayBounds(id);
      let mode = CGDisplayCopyDisplayMode(id)?;
      let display = Display {
        id,
        builtin: CGDisplayIsBuiltin(id),
        bounds: (
          bounds.origin.x,
          bounds.origin.y,
          bounds.size.width,
          bounds.size.height,
        ),
        mode_width: (
          CGDisplayMode::width(Some(&mode)),
          CGDisplayMode::pixel_width(Some(&mode)),
        ),
      };
      measure(&display, index).map(|measured| (index, measured))
    })
    .collect();
  if measured.is_empty() {
    return Err("CoreGraphics reports no usable display".into());
  }
  Ok(measured)
}

/// A display's ID and its own pixel size.
pub(crate) type DisplaySize = (CGDirectDisplayID, (u32, u32));

/// Each display with its own pixel size, which ScreenCaptureKit copies it at.
pub(crate) fn display_sizes() -> Result<Vec<DisplaySize>, String> {
  Ok(
    measured()?
      .into_iter()
      .filter_map(|(_, display)| Some((display.name?.parse().ok()?, display.native)))
      .collect(),
  )
}

/// Desktop pixels per point: global positions in points (the cursor's, windows' frames) times this
/// are positions in the desktop space.
pub(crate) fn current_scale() -> Result<f64, String> {
  Ok(desktop_scale(
    measured()?.iter().map(|(_, display)| display.scale),
  ))
}

/// Pixels per point of the display holding `(x, y)` (global points), or the desktop scale when no
/// display does: what a window there shows one of its pixels per screen pixel with.
pub(crate) fn backing_scale_at((x, y): (f64, f64)) -> f64 {
  let Ok(measured) = measured() else {
    return 1.0;
  };
  measured
    .iter()
    .find(|(_, display)| {
      let (left, top) = display.logical_position;
      let (width, height) = display.logical_size;
      (f64::from(left)..f64::from(left + width)).contains(&x)
        && (f64::from(top)..f64::from(top + height)).contains(&y)
    })
    .map(|(_, display)| display.scale)
    .unwrap_or_else(|| desktop_scale(measured.iter().map(|(_, display)| display.scale)))
}

/// The pointer in the desktop space: its global position in points times the desktop scale.
pub fn get_cursor_position() -> Option<(i32, i32)> {
  let event = CGEvent::new(None)?;
  let point = CGEvent::location(Some(&event));
  let scale = current_scale().ok()?;
  Some((
    (point.x * scale).floor() as i32,
    (point.y * scale).floor() as i32,
  ))
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::monitors::desktop::arrange;

  fn display(id: u32, bounds: (f64, f64, f64, f64), mode_width: (usize, usize)) -> Display {
    Display {
      id,
      builtin: id == 1,
      bounds,
      mode_width,
    }
  }

  #[test]
  fn a_retina_display_beside_a_standard_one_meets_at_the_highest_scale() {
    // A 1512x982-point Retina laptop at 2x, with a 1920x1080 display at 1x to its right.
    let measured: Vec<_> = [
      display(1, (0.0, 0.0, 1512.0, 982.0), (1512, 3024)),
      display(7, (1512.0, -100.0, 1920.0, 1080.0), (1920, 1920)),
    ]
    .iter()
    .enumerate()
    .filter_map(|(index, display)| measure(display, index).map(|m| (index, m)))
    .collect();
    let layout = arrange(&measured);
    let rects: Vec<_> = layout
      .iter()
      .map(|(name, m, native)| {
        (
          name.as_deref(),
          m.name.as_str(),
          (m.x, m.y, m.width, m.height),
          m.is_primary,
          *native,
        )
      })
      .collect();
    assert_eq!(
      rects,
      [
        (
          Some("1"),
          "Built-in Display",
          (0, 0, 3024, 1964),
          true,
          (3024, 1964)
        ),
        (
          Some("7"),
          "Display 2",
          (3024, -200, 3840, 2160),
          false,
          (1920, 1080)
        ),
      ]
    );
  }

  #[test]
  fn a_rotated_display_keeps_its_scale() {
    // Portrait: the bounds are rotated, the mode's widths are not, and their ratio still holds.
    let rotated = measure(&display(3, (0.0, 0.0, 1080.0, 1920.0), (1920, 3840)), 0);
    assert_eq!(
      rotated.map(|m| (m.native, m.scale, m.logical_size)),
      Some(((2160, 3840), 2.0, (1080, 1920)))
    );
  }

  #[test]
  fn a_display_without_a_size_or_mode_is_left_out() {
    assert!(measure(&display(2, (0.0, 0.0, 0.0, 900.0), (1440, 2880)), 0).is_none());
    assert!(measure(&display(2, (0.0, 0.0, 1440.0, 900.0), (0, 0)), 0).is_none());
  }
}
