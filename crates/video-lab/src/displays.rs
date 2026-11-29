//! The connected displays as `WIDTHxHEIGHT@X,Y` in physical pixels, sorted by position, for
//! gates whose timings depend on how much desktop a capture covers.
use flinch_video_engine::{EngineError, Result};
use windows::Win32::{
  Foundation::{LPARAM, RECT},
  Graphics::Gdi::{EnumDisplayMonitors, HDC, HMONITOR},
  UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
};
use windows_core::BOOL;

pub fn layout() -> Result<Vec<String>> {
  // SAFETY: process-wide setting before any window; a failure only means it was already set.
  let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
  let mut rects: Vec<RECT> = Vec::new();
  // SAFETY: the callback runs synchronously inside this call and only pushes into `rects`,
  // which outlives it.
  let listed =
    unsafe { EnumDisplayMonitors(None, None, Some(collect), LPARAM(&raw mut rects as isize)) };
  if !listed.as_bool() || rects.is_empty() {
    return Err(EngineError::protocol("No displays found"));
  }
  Ok(describe(rects))
}

unsafe extern "system" fn collect(_: HMONITOR, _: HDC, rect: *mut RECT, data: LPARAM) -> BOOL {
  // SAFETY: `data` is the `Vec<RECT>` `layout` passed, and `rect` is the monitor's bounds,
  // both valid for this callback.
  unsafe {
    if let (Some(rects), Some(rect)) = ((data.0 as *mut Vec<RECT>).as_mut(), rect.as_ref()) {
      rects.push(*rect);
    }
  }
  BOOL::from(true)
}

fn describe(mut rects: Vec<RECT>) -> Vec<String> {
  rects.sort_by_key(|rect| (rect.left, rect.top));
  rects
    .iter()
    .map(|rect| {
      format!(
        "{}x{}@{},{}",
        rect.right - rect.left,
        rect.bottom - rect.top,
        rect.left,
        rect.top
      )
    })
    .collect()
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn displays_read_left_to_right_with_size_and_position() {
    let rect = |left, top, right, bottom| RECT {
      left,
      top,
      right,
      bottom,
    };
    assert_eq!(
      describe(vec![rect(0, 0, 2560, 1440), rect(-2556, 148, 0, 1327)]),
      ["2556x1179@-2556,148", "2560x1440@0,0"]
    );
  }
}
