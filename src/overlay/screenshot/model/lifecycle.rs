//! A new editor, a crop started again from inside it, and clearing it.

use super::EditorModel;
use crate::overlay::screenshot::history::History;
use crate::screenshot::annotations::{TextAppearance, Tool};

impl EditorModel {
  pub(in crate::overlay::screenshot) fn new() -> Self {
    Self {
      crop_anchor: None,
      group_selection: Vec::new(),
      group_move: Vec::new(),
      text_size: 24,
      text_appearance: TextAppearance::Plain,
      resizing_text: false,
      last_text_click: None,
      text_error: false,
      #[cfg(windows)]
      hover_key: None,
      #[cfg(windows)]
      error_frame_pending: false,
      error_details_pinned: false,
      error_button: None,
      object_mode: false,
      selected: None,
      moving: None,
      geometry_handle: None,
      node_mode: None,
      node_indices: Vec::new(),
      selected_node: None,
      last_path_click: None,
      annotations: Vec::new(),
      history: History::default(),
      next_id: 1,
      document_revision: 0,
      draft: None,
      tool: Tool::Select,
      color: 0,
      width: 3,
      toolbar_press: false,
      toolbar_position: None,
      width_open: false,
      text_style_open: false,
      color_open: false,
      limited: None,
      redact_notice: None,
      pen_compactions: 0,
      render_failed: false,
    }
  }

  /// A new crop started from inside the editor. Gestures, selection and popovers end, while the
  /// drawings, undo history, tool and crop anchor stay, so the new crop is one undoable step.
  pub(in crate::overlay::screenshot) fn reselect(&mut self) {
    self.group_selection.clear();
    self.group_move.clear();
    self.text_style_open = false;
    self.resizing_text = false;
    self.geometry_handle = None;
    self.last_text_click = None;
    self.node_mode = None;
    self.node_indices.clear();
    self.selected_node = None;
    self.last_path_click = None;
    self.selected = None;
    self.moving = None;
    self.draft = None;
    self.width_open = false;
    self.color_open = false;
    self.toolbar_press = false;
    self.error_details_pinned = false;
  }

  pub(in crate::overlay::screenshot) fn clear(&mut self) {
    self.clear_toolbar_error();
    self.crop_anchor = None;
    self.group_selection.clear();
    self.group_move.clear();
    self.text_style_open = false;
    self.resizing_text = false;
    self.geometry_handle = None;
    self.last_text_click = None;
    self.node_mode = None;
    self.node_indices.clear();
    self.selected_node = None;
    self.last_path_click = None;
    self.text_error = false;
    self.object_mode = false;
    self.selected = None;
    self.moving = None;
    self.group_move.clear();
    self.annotations.clear();
    self.history = History::default();
    self.next_id = 1;
    self.document_changed();
    self.draft = None;
    self.tool = Tool::Select;
    self.width_open = false;
    self.color_open = false;
    self.toolbar_press = false;
    self.toolbar_position = None;
    self.limited = None;
  }
}
