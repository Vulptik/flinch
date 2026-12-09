//! The active window on macOS: the frontmost app's topmost normal window (layer 0, not fully
//! transparent), from the on-screen window list, which runs front to back. When Flinch itself is
//! frontmost or no app is, the topmost normal window of any other app stands in. As on Windows,
//! the capture is the desktop where the window's frame lies, so it shows the window as it is on
//! screen; with no usable window it is the primary display. The same list gives the selection
//! overlay its snapping targets (`snap_targets`): every normal window, front to back.

use super::super::stitch::Desktop;
use crate::overlay::core::window_snapshot::DetectedWindow;
use crate::overlay::selection::Rect;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_app_kit::NSWorkspace;
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::{CGWindowListCopyWindowInfo, CGWindowListOption, kCGNullWindowID};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString};

/// One entry of the window list, as a dictionary of CoreGraphics' `kCGWindow…` keys.
type Info = NSDictionary<AnyObject, AnyObject>;

/// An on-screen window as the window list describes it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Window {
  /// The window number, which ScreenCaptureKit and the window list share.
  id: i64,
  pid: i32,
  layer: i64,
  alpha: f64,
  /// The owning app's name.
  pub(super) owner: Option<String>,
  /// Origin and size in points, in the global display space.
  frame: (f64, f64, f64, f64),
}

/// The window being captured, as the user sees it now.
pub(super) fn active() -> Option<Window> {
  let front = NSWorkspace::sharedWorkspace()
    .frontmostApplication()
    .map(|app| app.processIdentifier());
  pick(&on_screen(), front, std::process::id() as i32).cloned()
}

/// The on-screen windows, front to back, without desktop elements.
fn on_screen() -> Vec<Window> {
  let Some(list) = CGWindowListCopyWindowInfo(
    CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements,
    kCGNullWindowID,
  ) else {
    return Vec::new();
  };
  // SAFETY: the window list is a CFArray of CFDictionaries, toll-free bridged to NSArray and
  // NSDictionary, and `list` keeps it alive for the borrow.
  let list: &NSArray<Info> = unsafe { &*CFRetained::as_ptr(&list).as_ptr().cast() };
  list.iter().filter_map(|info| window(&info)).collect()
}

fn value(info: &Info, key: &str) -> Option<Retained<AnyObject>> {
  info.objectForKey(&NSString::from_str(key))
}

fn number(info: &Info, key: &str) -> Option<f64> {
  value(info, key)?
    .downcast::<NSNumber>()
    .ok()
    .map(|number| number.doubleValue())
}

/// One list entry; an entry without an owner, layer or frame is left out.
fn window(info: &Info) -> Option<Window> {
  let frame = value(info, "kCGWindowBounds")?.downcast::<Info>().ok()?;
  Some(Window {
    id: number(info, "kCGWindowNumber")? as i64,
    pid: number(info, "kCGWindowOwnerPID")? as i32,
    layer: number(info, "kCGWindowLayer")? as i64,
    alpha: number(info, "kCGWindowAlpha").unwrap_or(1.0),
    owner: value(info, "kCGWindowOwnerName")
      .and_then(|owner| owner.downcast::<NSString>().ok())
      .map(|owner| owner.to_string()),
    frame: (
      number(&frame, "X")?,
      number(&frame, "Y")?,
      number(&frame, "Width")?,
      number(&frame, "Height")?,
    ),
  })
}

/// The frontmost app's topmost normal window, or any other app's when Flinch (`own`) or no app is
/// frontmost. A frontmost app without windows has none.
fn pick(windows: &[Window], front: Option<i32>, own: i32) -> Option<&Window> {
  let mut usable = windows
    .iter()
    .filter(|window| normal(window) && window.pid != own);
  match front {
    Some(pid) if pid != own => usable.find(|window| window.pid == pid),
    _ => usable.next(),
  }
}

/// The app of the topmost normal window under `(x, y)` (global points), Flinch's own left out,
/// as Windows names a recording after the window under its area.
pub(super) fn app_at(x: f64, y: f64) -> Option<String> {
  under(&on_screen(), (x, y), std::process::id() as i32).and_then(|window| window.owner.clone())
}

fn under(windows: &[Window], (x, y): (f64, f64), own: i32) -> Option<&Window> {
  windows.iter().find(|window| {
    let (left, top, width, height) = window.frame;
    normal(window)
      && window.pid != own
      && x >= left
      && x < left + width
      && y >= top
      && y < top + height
  })
}

/// A normal app window: at the normal level, not fully transparent, with a size.
fn normal(window: &Window) -> bool {
  window.layer == 0 && window.alpha > 0.0 && window.frame.2 >= 1.0 && window.frame.3 >= 1.0
}

/// Every normal window on screen, front to back, as targets a selection snaps to.
pub(super) fn snap_targets(scale: f64) -> Vec<DetectedWindow> {
  targets(&on_screen(), scale)
}

/// `windows`' normal ones in the desktop space (`scale` desktop pixels per point), each named
/// after its app, as on Windows.
fn targets(windows: &[Window], scale: f64) -> Vec<DetectedWindow> {
  windows
    .iter()
    .filter(|window| normal(window))
    .map(|window| {
      let (left, top, right, bottom) = edges(window, scale);
      DetectedWindow {
        hwnd: window.id as isize,
        bounds: Rect {
          x: f64::from(left),
          y: f64::from(top),
          w: f64::from(right - left),
          h: f64::from(bottom - top),
        },
        source_app: window.owner.clone(),
      }
    })
    .collect()
}

/// A window's frame as edges `(left, top, right, bottom)` in the desktop space, `scale` desktop
/// pixels per point; edges are rounded as monitors' are, so a full-screen window fills its monitor.
pub(super) fn edges(window: &Window, scale: f64) -> (i32, i32, i32, i32) {
  let (x, y, width, height) = window.frame;
  let edge = |points: f64| (points * scale).round() as i32;
  (edge(x), edge(y), edge(x + width), edge(y + height))
}

/// The part of `desktop` inside `edges` (in the desktop space), or `None` when they do not meet.
pub(super) fn crop(desktop: &Desktop, edges: (i32, i32, i32, i32)) -> Option<(u32, u32, Vec<u8>)> {
  let (x, y, width, height, rgba) = desktop;
  let (left, top, right, bottom) = edges;
  let (left, top) = (i64::from(left.max(*x)), i64::from(top.max(*y)));
  let right = i64::from(right).min(i64::from(*x) + i64::from(*width));
  let bottom = i64::from(bottom).min(i64::from(*y) + i64::from(*height));
  if right <= left || bottom <= top {
    return None;
  }
  let (columns, rows) = ((right - left) as usize, (bottom - top) as usize);
  let (column, row) = (
    (left - i64::from(*x)) as usize,
    (top - i64::from(*y)) as usize,
  );
  let line = *width as usize * 4;
  let mut cropped = Vec::with_capacity(columns * rows * 4);
  for source in rgba.chunks_exact(line).skip(row).take(rows) {
    cropped.extend_from_slice(&source[column * 4..(column + columns) * 4]);
  }
  Some((columns as u32, rows as u32, cropped))
}

#[cfg(test)]
mod tests {
  use super::*;

  fn window(pid: i32, layer: i64, frame: (f64, f64, f64, f64)) -> Window {
    Window {
      id: i64::from(pid) * 10,
      pid,
      layer,
      alpha: 1.0,
      owner: Some(format!("App {pid}")),
      frame,
    }
  }

  #[test]
  fn the_frontmost_apps_topmost_normal_window_is_active() {
    let windows = [
      window(5, 25, (0.0, 0.0, 300.0, 30.0)), // A status item above everything.
      window(9, 0, (10.0, 10.0, 400.0, 300.0)), // Flinch's own window.
      window(3, 0, (20.0, 20.0, 500.0, 400.0)),
      window(4, 0, (40.0, 40.0, 600.0, 500.0)),
      window(4, 0, (60.0, 60.0, 700.0, 600.0)),
    ];
    let owner = |picked: Option<&Window>| picked.map(|window| window.frame.2);
    assert_eq!(owner(pick(&windows, Some(4), 9)), Some(600.0));
    // Flinch or nothing frontmost: the topmost window of any other app.
    assert_eq!(owner(pick(&windows, Some(9), 9)), Some(500.0));
    assert_eq!(owner(pick(&windows, None, 9)), Some(500.0));
    // A frontmost app with no window on screen has none.
    assert_eq!(owner(pick(&windows, Some(7), 9)), None);
    let hidden = [Window {
      alpha: 0.0,
      ..window(4, 0, (0.0, 0.0, 10.0, 10.0))
    }];
    assert_eq!(pick(&hidden, Some(4), 9), None);
  }

  #[test]
  fn a_window_is_cut_from_the_desktop_where_it_lies() {
    // A 4x3 desktop starting at (-2, 0), each pixel's red value its index.
    let rgba: Vec<u8> = (0..12u8).flat_map(|index| [index, 0, 0, 255]).collect();
    let desktop: Desktop = (-2, 0, 4, 3, rgba);
    let (width, height, cropped) = crop(&desktop, (-1, 1, 1, 3)).unwrap();
    assert_eq!((width, height), (2, 2));
    let reds: Vec<u8> = cropped.chunks(4).map(|pixel| pixel[0]).collect();
    assert_eq!(reds, [5, 6, 9, 10]);
    // A window partly off the desktop keeps the part on it; one entirely off has none.
    assert_eq!(
      crop(&desktop, (-10, -10, -1, 1)).map(|(w, h, _)| (w, h)),
      Some((1, 1))
    );
    assert!(crop(&desktop, (5, 0, 9, 3)).is_none());
  }

  #[test]
  fn normal_windows_become_snap_targets_in_the_desktop_space() {
    let windows = [
      window(5, 25, (0.0, 0.0, 300.0, 30.0)),
      window(3, 0, (10.5, 20.0, 400.0, 300.0)),
      Window {
        alpha: 0.0,
        ..window(4, 0, (0.0, 0.0, 50.0, 50.0))
      },
      window(6, 0, (-100.0, 0.0, 200.0, 100.0)),
    ];
    let targets: Vec<_> = targets(&windows, 2.0)
      .into_iter()
      .map(|target| {
        let Rect { x, y, w, h } = target.bounds;
        (target.hwnd, (x, y, w, h), target.source_app)
      })
      .collect();
    assert_eq!(
      targets,
      [
        (30, (21.0, 40.0, 800.0, 600.0), Some("App 3".to_owned())),
        (60, (-200.0, 0.0, 400.0, 200.0), Some("App 6".to_owned())),
      ]
    );
  }

  #[test]
  fn a_windows_frame_becomes_desktop_edges() {
    let retina = window(1, 0, (100.5, 20.0, 800.0, 600.0));
    assert_eq!(edges(&retina, 2.0), (201, 40, 1801, 1240));
  }

  #[test]
  fn the_app_under_a_point_is_the_topmost_other_normal_window() {
    let windows = [
      window(5, 25, (0.0, 0.0, 1000.0, 30.0)),
      window(9, 0, (0.0, 0.0, 1000.0, 1000.0)),
      window(3, 0, (100.0, 100.0, 400.0, 300.0)),
      window(4, 0, (0.0, 0.0, 1000.0, 1000.0)),
    ];
    let app = |point| under(&windows, point, 9).map(|window| window.pid);
    assert_eq!(app((10.0, 10.0)), Some(4));
    assert_eq!(app((200.0, 200.0)), Some(3));
    assert_eq!(app((500.0, 400.0)), Some(4));
    assert_eq!(app((1000.0, 10.0)), None);
  }
}
