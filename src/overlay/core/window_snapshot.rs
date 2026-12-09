//! Snap-to-window queries over a frozen window snapshot, and pointer clamping to the monitors.
//! Platform-free: each platform fills the snapshot its own way (Windows enumerates top-level
//! windows, macOS lists them through CoreGraphics; Linux has none yet, so selections never snap
//! there).

use crate::overlay::selection::Rect;

/// Result of window detection at a screen point
#[derive(Debug, Clone)]
pub struct DetectedWindow {
  pub hwnd: isize,
  pub bounds: Rect,
  pub source_app: Option<String>,
}

/// Detect the topmost cached window under the given screen coordinates.
pub fn detect_window_in_snapshot_at_point(
  windows: &[DetectedWindow],
  screen_x: i32,
  screen_y: i32,
) -> Option<DetectedWindow> {
  windows.iter().find_map(|window| {
    let bounds = window.bounds;
    let screen_x = screen_x as f64;
    let screen_y = screen_y as f64;
    let contains = screen_x >= bounds.x
      && screen_x < bounds.x + bounds.w
      && screen_y >= bounds.y
      && screen_y < bounds.y + bounds.h;
    contains.then(|| window.clone())
  })
}

/// Detect the cached window under the given overlay-local coordinates, accounting for
/// the virtual desktop offset. Returns bounds in overlay-local coordinates.
pub fn detect_window_in_snapshot_at_overlay_point(
  windows: &[DetectedWindow],
  overlay_x: i32,
  overlay_y: i32,
  vd_offset_x: i32,
  vd_offset_y: i32,
) -> Option<DetectedWindow> {
  let screen_x = overlay_x + vd_offset_x;
  let screen_y = overlay_y + vd_offset_y;

  detect_window_in_snapshot_at_point(windows, screen_x, screen_y).map(|mut w| {
    w.bounds.x -= vd_offset_x as f64;
    w.bounds.y -= vd_offset_y as f64;
    w
  })
}

/// The app whose cached window holds the middle of an overlay-local selection, for naming the
/// capture after it.
pub fn source_app_at_selection_center(
  windows: &[DetectedWindow],
  selection: &crate::overlay::selection::Selection,
  vd_offset_x: i32,
  vd_offset_y: i32,
) -> Option<String> {
  let center_x = selection.x as i32 + selection.width as i32 / 2;
  let center_y = selection.y as i32 + selection.height as i32 / 2;
  detect_window_in_snapshot_at_overlay_point(windows, center_x, center_y, vd_offset_x, vd_offset_y)
    .and_then(|window| window.source_app)
}

/// Clamp an overlay-local point to the nearest valid monitor area.
///
/// On multi-monitor setups with different resolutions, the virtual desktop bounding box
/// contains "dead zones" not covered by any monitor. This function snaps points in dead
/// zones to the nearest monitor edge, preventing selection rectangles from extending
/// into invisible areas.
///
/// Points already on a monitor are returned unchanged.
pub fn clamp_to_monitor_area(
  overlay_x: f64,
  overlay_y: f64,
  vd_offset_x: i32,
  vd_offset_y: i32,
) -> (f64, f64) {
  let monitors = crate::monitors::list_monitors();
  if monitors.is_empty() {
    return (overlay_x, overlay_y);
  }

  // Convert to screen coords
  let screen_x = overlay_x + vd_offset_x as f64;
  let screen_y = overlay_y + vd_offset_y as f64;

  // Check if already on a monitor
  for m in &monitors {
    let mx = m.x as f64;
    let my = m.y as f64;
    let mw = m.width as f64;
    let mh = m.height as f64;
    if screen_x >= mx && screen_x < mx + mw && screen_y >= my && screen_y < my + mh {
      return (overlay_x, overlay_y);
    }
  }

  // Find nearest point on any monitor
  let mut best_x = screen_x;
  let mut best_y = screen_y;
  let mut best_dist = f64::MAX;
  for m in &monitors {
    let mx = m.x as f64;
    let my = m.y as f64;
    let mw = m.width as f64;
    let mh = m.height as f64;
    // Clamp to this monitor's bounds
    let cx = screen_x.max(mx).min(mx + mw - 1.0);
    let cy = screen_y.max(my).min(my + mh - 1.0);
    let dx = screen_x - cx;
    let dy = screen_y - cy;
    let dist = dx * dx + dy * dy;
    if dist < best_dist {
      best_dist = dist;
      best_x = cx;
      best_y = cy;
    }
  }

  // Convert back to overlay-local
  (best_x - vd_offset_x as f64, best_y - vd_offset_y as f64)
}
