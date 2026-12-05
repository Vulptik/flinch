//! Editor keyboard shortcuts on a confirmed crop: tools, Delete, undo/redo, popover dismissal.
//! Keys are Windows virtual-key codes on every platform; the shell owns text editing, text
//! detection and repainting.

use super::EditorModel;
use crate::overlay::selection::controller::SelectionControllerState;
use crate::screenshot::annotations::{Annotation, Tool};

/// What the shell does after a key.
#[derive(Debug, PartialEq)]
pub(in crate::overlay::screenshot) enum KeyEffect {
  /// Not a shortcut here; `true` when the key is still consumed (arrows during a gesture).
  Pass(bool),
  /// Handled: repaint, after starting text detection when `prefetch` is set.
  Repaint { prefetch: bool },
  /// Shift+B (`sensitive`: Ctrl+Shift+B): redact the crop's text, then repaint.
  Redact { sensitive: bool },
  /// T on a selected text drawing: reopen it in the text field.
  ReopenText(Annotation),
}

pub(in crate::overlay::screenshot) fn shortcut_tool(vk: u32) -> Option<Tool> {
  match vk {
    0x56 => Some(Tool::Select),
    0x50 => Some(Tool::Pen),
    0x48 => Some(Tool::Highlighter),
    0x41 => Some(Tool::Arrow),
    0x52 => Some(Tool::Rectangle),
    0x45 => Some(Tool::Ellipse),
    0x42 => Some(Tool::Blur),
    0x54 => Some(Tool::Text),
    0x4e => Some(Tool::Marker),
    _ => None,
  }
}

impl EditorModel {
  /// Esc leaves path-node editing. Returns false when it was not active.
  pub(in crate::overlay::screenshot) fn leave_node_mode(&mut self) -> bool {
    if self.node_mode.is_none() {
      return false;
    }
    self.node_mode = None;
    self.node_indices.clear();
    self.selected_node = None;
    self.last_path_click = None;
    true
  }

  /// Ctrl+Z / Ctrl+Y and the side buttons: one history step, never during a gesture.
  pub(in crate::overlay::screenshot) fn history_shortcut(
    &mut self,
    controller: &SelectionControllerState,
    redo: bool,
  ) {
    if self.draft.is_none() && self.moving.is_none() && Self::confirmed(controller).is_some() {
      if redo {
        self.redo();
      } else {
        self.undo();
      }
    }
  }

  /// A key on a confirmed crop with no text field open.
  pub(in crate::overlay::screenshot) fn key_shortcut(
    &mut self,
    controller: &SelectionControllerState,
    vk: u32,
    ctrl: bool,
    alt: bool,
  ) -> KeyEffect {
    if vk == 0x1B && (self.width_open || self.color_open) {
      self.color_open = false;
      self.width_open = false;
      return KeyEffect::Repaint { prefetch: false };
    }
    if vk == 0x2E
      && self.moving.is_none()
      && self.draft.is_none()
      && (self.object_mode
        || self.tool == Tool::Text
        || self.edits_own_drawings() && self.selected.is_some())
    {
      if self.selected_node.is_some() && self.delete_path_node() {
        return KeyEffect::Repaint { prefetch: false };
      }
      self.delete_selected();
      return KeyEffect::Repaint { prefetch: false };
    }
    if !ctrl && !alt && self.draft.is_none() && self.moving.is_none() && vk == 0x53 {
      self.clear_toolbar_error();
      self.color_open = false;
      self.object_mode = true;
      self.tool = Tool::Select;
      self.width_open = false;
      return KeyEffect::Repaint { prefetch: false };
    }
    // Shift+B redacts all text; Ctrl+Shift+B only sensitive text.
    if !alt
      && controller.modifiers.shift
      && vk == 0x42
      && self.draft.is_none()
      && self.moving.is_none()
    {
      self.color_open = false;
      self.width_open = false;
      self.tool = Tool::Blur;
      self.group_selection.clear();
      self.object_mode = false;
      self.selected = None;
      return KeyEffect::Redact { sensitive: ctrl };
    }
    if !ctrl
      && !alt
      && self.draft.is_none()
      && self.moving.is_none()
      && let Some(tool) = shortcut_tool(vk)
    {
      if tool == Tool::Text
        && let Some(before) = self
          .annotations
          .iter()
          .find(|a| Some(a.id) == self.selected && a.tool == Tool::Text)
          .cloned()
      {
        return KeyEffect::ReopenText(before);
      }
      if self.tool != tool || self.object_mode {
        self.clear_toolbar_error();
      }
      self.color_open = false;
      self.tool = tool;
      self.group_selection.clear();
      self.object_mode = false;
      self.selected = None;
      self.width_open = false;
      // Blur covers the crop's lines and the Highlighter snaps to them; finding them starts now.
      return KeyEffect::Repaint {
        prefetch: matches!(tool, Tool::Blur | Tool::Highlighter),
      };
    }
    if ctrl && matches!(vk, 0x5A | 0x59) {
      self.history_shortcut(controller, vk == 0x59 || controller.modifiers.shift);
      return KeyEffect::Repaint { prefetch: false };
    }
    if vk == 0x0D {
      self.finish_gesture();
    }
    // Keep the crop stable during a stroke, but still allow modifiers and cancellation.
    KeyEffect::Pass(
      (self.draft.is_some()
        || self.moving.is_some()
        || self.object_mode
        || self.tool != Tool::Select)
        && matches!(vk, 0x25..=0x28),
    )
  }
}
