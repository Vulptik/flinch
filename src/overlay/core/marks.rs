//! Selection corner brackets and midpoint marks, as rectangles: the shared geometry every
//! renderer fills.

#[cfg(not(windows))]
use crate::screenshot::annotations::RECT;
#[cfg(windows)]
use windows::Win32::Foundation::RECT;

/// Pixel-aligned corner brackets and optional midpoint marks, inside capture bounds.
/// Visual dimensions do not change the selection interaction's hit areas.
pub fn selection_mark_rects(sel: RECT, handles: bool) -> Vec<RECT> {
  let width = sel.right - sel.left;
  let height = sel.bottom - sel.top;
  if width <= 0 || height <= 0 {
    return Vec::new();
  }
  let thickness = 3.min(width).min(height);
  let corner_x = 14.min((width / 3).max(thickness));
  let corner_y = 14.min((height / 3).max(thickness));
  let mut marks = Vec::with_capacity(12);
  for x in [sel.left, sel.right - corner_x] {
    for y in [sel.top, sel.bottom - thickness] {
      marks.push(RECT {
        left: x,
        top: y,
        right: x + corner_x,
        bottom: y + thickness,
      });
    }
  }
  for x in [sel.left, sel.right - thickness] {
    for y in [sel.top, sel.bottom - corner_y] {
      marks.push(RECT {
        left: x,
        top: y,
        right: x + thickness,
        bottom: y + corner_y,
      });
    }
  }
  if handles && width >= 48 {
    let cx = sel.left + width / 2;
    for y in [sel.top, sel.bottom - thickness] {
      marks.push(RECT {
        left: cx - 8,
        top: y,
        right: cx + 8,
        bottom: y + thickness,
      });
    }
  }
  if handles && height >= 48 {
    let cy = sel.top + height / 2;
    for x in [sel.left, sel.right - thickness] {
      marks.push(RECT {
        left: x,
        top: cy - 8,
        right: x + thickness,
        bottom: cy + 8,
      });
    }
  }
  marks
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn selection_midpoints_hide_during_gestures_and_on_small_axes() {
    let sel = RECT {
      left: 0,
      top: 0,
      right: 100,
      bottom: 100,
    };
    assert_eq!(selection_mark_rects(sel, false).len(), 8);
    assert_eq!(selection_mark_rects(sel, true).len(), 12);
    assert_eq!(
      selection_mark_rects(RECT { right: 20, ..sel }, true).len(),
      10
    );
    assert!(selection_mark_rects(RECT { right: 0, ..sel }, true).is_empty());
  }
}
