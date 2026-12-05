//! The toolbar's error state and active tool button.

use super::{DrawingLimit, EditorModel, TOOLS};
use crate::screenshot::annotations::Tool;

impl EditorModel {
  /// The thickness in capture pixels that a chosen width paints with the current tool.
  pub(in crate::overlay::screenshot) fn painted_width(&self, width: i32) -> i32 {
    if self.highlighter_mode() {
      width.saturating_mul(crate::screenshot::annotations::HIGHLIGHTER_SCALE)
    } else {
      width
    }
  }

  pub(in crate::overlay::screenshot) fn toolbar_disabled(&self, index: i32) -> bool {
    (index == 5 && !self.history.can_undo())
      || (self.group_selection.len() > 1 && matches!(index, 7 | 11))
      || (index == 6 && !self.history.can_redo())
      || (index == 11 && self.marker_mode() && !self.blur_mode())
      || (index == 7 && self.blur_mode())
  }

  pub(in crate::overlay::screenshot) fn toolbar_selected(&self, index: i32) -> bool {
    let drawing = !self.object_mode;
    (index < 5 && drawing && self.tool == TOOLS[index as usize])
      || (index == 12 && self.object_mode)
      || (index == 8 && drawing && self.tool == Tool::Highlighter)
      || (index == 13 && self.tool == Tool::Text)
      || (index == 14 && self.tool == Tool::Marker)
      || (index == 16 && drawing && self.tool == Tool::Blur)
  }

  pub(in crate::overlay::screenshot) fn active_tool_button(&self) -> i32 {
    if self.object_mode {
      12
    } else {
      match self.tool {
        Tool::Text => 13,
        Tool::Marker => 14,
        Tool::Highlighter => 8,
        Tool::Blur => 16,
        _ => TOOLS
          .iter()
          .position(|tool| *tool == self.tool)
          .map_or(0, |i| i as i32),
      }
    }
  }

  pub(in crate::overlay::screenshot) fn clear_toolbar_error(&mut self) {
    self.text_error = false;
    self.render_failed = false;
    self.limited = None;
    self.redact_notice = None;
    self.error_button = None;
    self.error_details_pinned = false;
  }

  pub(in crate::overlay::screenshot) fn report_render_failure(&mut self) {
    self.render_failed = true;
    self.error_button = Some(self.active_tool_button());
  }

  /// The error the toolbar shows, as its catalog copy, and the button its badge sits on.
  pub(in crate::overlay::screenshot) fn toolbar_error(&self) -> Option<(&'static str, i32)> {
    if self.text_error {
      Some(("annotation_error_text", 13))
    } else if self.render_failed {
      let button = self
        .error_button
        .unwrap_or_else(|| self.active_tool_button());
      Some((
        match button {
          5 => "annotation_error_undo",
          6 => "annotation_error_redo",
          _ => "annotation_error_render",
        },
        button,
      ))
    } else if let Some(key) = self.redact_notice {
      Some((key, 11))
    } else if let Some(limit) = self.limited {
      Some((
        match limit {
          DrawingLimit::Drawings => "annotation_error_drawings",
          DrawingLimit::Stroke => "annotation_error_stroke",
          DrawingLimit::Marker => "annotation_error_marker",
          DrawingLimit::Identifier => "annotation_error_identifier",
        },
        match limit {
          DrawingLimit::Stroke => self.active_tool_button(),
          DrawingLimit::Marker => 14,
          _ => self.active_tool_button(),
        },
      ))
    } else {
      None
    }
  }
}
