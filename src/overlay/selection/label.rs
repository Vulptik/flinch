//! The selection dimensions panel: its text and where it sits around a selection. Platform-free;
//! each renderer converts `PanelRect` to its own rectangle type.

/// Left, top, right and bottom edges in overlay pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PanelRect {
  pub left: i32,
  pub top: i32,
  pub right: i32,
  pub bottom: i32,
}

/// Maximum width in pixels for the X/Y/W/H selection label.
pub const LABEL_MAX_WIDTH: i32 = 300;

pub const SELECTION_LABEL_HEIGHT: i32 = 56;
pub const SELECTION_LABEL_GAP: i32 = 10;

/// Compact dimensions, independent of desktop origin.
pub fn format_selection_label(_x: i32, _y: i32, w: i32, h: i32) -> String {
  format!("{w} × {h}")
}

pub fn format_selection_coordinates(x: i32, y: i32) -> String {
  format!("X: {x}   Y: {y}")
}

pub fn selection_label_rect(
  sel: PanelRect,
  text_width: i32,
  win_width: i32,
  win_height: i32,
) -> PanelRect {
  let panel_width = (text_width + 28)
    .clamp(148, LABEL_MAX_WIDTH + 28)
    .min(win_width);
  let panel_height = SELECTION_LABEL_HEIGHT.min(win_height);
  let left = (sel.left + (sel.right - sel.left - panel_width) / 2)
    .clamp(0, (win_width - panel_width).max(0));
  let top = if sel.top >= panel_height + SELECTION_LABEL_GAP {
    sel.top - panel_height - SELECTION_LABEL_GAP
  } else if sel.bottom + SELECTION_LABEL_GAP + panel_height <= win_height {
    sel.bottom + SELECTION_LABEL_GAP
  } else {
    sel.top + SELECTION_LABEL_GAP
  }
  .clamp(0, (win_height - panel_height).max(0));
  PanelRect {
    left,
    top,
    right: left + panel_width,
    bottom: top + panel_height,
  }
}
