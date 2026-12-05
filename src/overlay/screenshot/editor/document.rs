//! Gesture cancellation and crop synchronization for the native toolbar and text field; the
//! document side lives in the shared `model`.

use super::AnnotationEditor;
use crate::overlay::selection_core::SelectionControllerState;

impl AnnotationEditor {
  pub fn cancel_gesture(&mut self) {
    if let Some((start, _)) = self.toolbar_drag.take() {
      self.model.toolbar_position = Some((start.left, start.top));
    }
    if let Some(edit) = &mut self.text_edit
      && let Some((_, point)) = edit.moving.take()
    {
      edit.point = point;
    }
    if let Some(edit) = &mut self.text_edit
      && let Some((_, width)) = edit.resizing.take()
    {
      edit.wrap_width = width;
    }
    self.model.cancel_gesture();
  }

  pub fn sync_crop(&mut self, controller: &mut SelectionControllerState) {
    if !controller.interaction.is_confirmed_idle() {
      self
        .motion
        .update(false, 0, None, std::time::Instant::now());
    }
    self.model.sync_crop(controller);
  }
}
