//! The selection label's placement in the overlays' `RECT`, from the platform-free panel math.

#[cfg(windows)]
use windows::Win32::Foundation::RECT;

use super::label::{LABEL_MAX_WIDTH, PanelRect};
#[cfg(not(windows))]
use crate::screenshot::annotations::RECT;

/// The shared label placement, in GDI rectangles.
pub(crate) fn selection_label_rect(
  sel: RECT,
  text_width: i32,
  win_width: i32,
  win_height: i32,
) -> RECT {
  let panel = crate::overlay::selection::label::selection_label_rect(
    PanelRect {
      left: sel.left,
      top: sel.top,
      right: sel.right,
      bottom: sel.bottom,
    },
    text_width,
    win_width,
    win_height,
  );
  RECT {
    left: panel.left,
    top: panel.top,
    right: panel.right,
    bottom: panel.bottom,
  }
}

/// Widest area the dimensions panel can take for this selection.
pub fn selection_label_bounds(sel: RECT, win_width: i32, win_height: i32) -> RECT {
  selection_label_rect(sel, LABEL_MAX_WIDTH, win_width, win_height)
}
