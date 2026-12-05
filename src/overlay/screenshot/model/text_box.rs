//! A text drawing's box on screen, shared by every platform's text field: its frame, the width
//! handle on its right edge, the border that moves it, and where the field sits while typing.

#[cfg(not(windows))]
use crate::screenshot::annotations::RECT;
use crate::screenshot::annotations::{Annotation, Label};
#[cfg(windows)]
use windows::Win32::Foundation::RECT;

/// The narrowest a text wraps when its width is dragged, at least twice its font size.
const MIN_WRAP_WIDTH: i32 = 64;
/// The widest a text wraps.
const MAX_WRAP_WIDTH: i32 = 8192;

pub(in crate::overlay::screenshot) fn text_box_bounds(annotation: &Annotation) -> Option<RECT> {
  let Label::Text(data) = annotation.label.as_ref()? else {
    return None;
  };
  let &(x, y) = annotation.points.first()?;
  Some(RECT {
    left: x - 7,
    top: y - 7,
    right: x + data.wrap_width + 7,
    bottom: y + data.extent.1.max(data.size) + 7,
  })
}

/// The frame around the open text field.
pub(in crate::overlay::screenshot) fn editing_bounds(input_rect: RECT) -> RECT {
  RECT {
    left: input_rect.left - 6,
    top: input_rect.top - 6,
    right: input_rect.right + 6,
    bottom: input_rect.bottom + 6,
  }
}

pub(in crate::overlay::screenshot) fn text_width_handle(bounds: RECT) -> RECT {
  let center = (bounds.top + bounds.bottom) / 2;
  RECT {
    left: bounds.right - 6,
    right: bounds.right + 7,
    top: center - 6,
    bottom: center + 7,
  }
}

/// The width handle takes presses within 9 pixels of the frame's right-edge midpoint.
pub(in crate::overlay::screenshot) fn width_handle_hit(bounds: RECT, pos: (f64, f64)) -> bool {
  (pos.0 - bounds.right as f64).hypot(pos.1 - (bounds.top as f64 + bounds.bottom as f64) / 2.0)
    <= 9.0
}

/// The wrap width while the handle is dragged from `start_x`, where the width was `start_width`.
pub(in crate::overlay::screenshot) fn dragged_wrap_width(
  start_width: i32,
  start_x: i32,
  x: f64,
  size: i32,
) -> i32 {
  (start_width + x.round() as i32 - start_x).clamp(MIN_WRAP_WIDTH.max(size * 2), MAX_WRAP_WIDTH)
}

pub(in crate::overlay::screenshot) fn text_border_hit(bounds: RECT, pos: (f64, f64)) -> bool {
  contains(bounds, pos) && !contains(inset(bounds, 5), pos)
}

pub(in crate::overlay::screenshot) fn text_input_rect(
  point: (i32, i32),
  wrap_width: i32,
  extent: (i32, i32),
  bounds: RECT,
  _toolbar: RECT,
) -> RECT {
  let left = point.0.clamp(bounds.left, bounds.right - 1);
  let top = point.1.clamp(bounds.top, bounds.bottom - 1);
  // Keep the input at the text anchor; clipping does not move the saved annotation.
  let width = wrap_width.min((bounds.right - left).max(1));
  let height = (extent.1 + 8)
    .clamp(32, 320)
    .min((bounds.bottom - top).max(1));
  RECT {
    left,
    top,
    right: left + width,
    bottom: top + height,
  }
}

pub(in crate::overlay::screenshot) fn inset(rect: RECT, amount: i32) -> RECT {
  RECT {
    left: rect.left + amount,
    top: rect.top + amount,
    right: rect.right - amount,
    bottom: rect.bottom - amount,
  }
}

pub(in crate::overlay::screenshot) fn contains(rect: RECT, pos: (f64, f64)) -> bool {
  pos.0 >= rect.left as f64
    && pos.0 < rect.right as f64
    && pos.1 >= rect.top as f64
    && pos.1 < rect.bottom as f64
}
