//! The text field's part in object editing: handle hits and restyling wait while it is open.

use super::AnnotationEditor;

impl AnnotationEditor {
  pub(super) fn geometry_handle_hit(&self, position: (f64, f64)) -> Option<(usize, usize)> {
    self
      .model
      .geometry_handle_hit(position, self.text_edit.is_some())
  }

  pub(super) fn edit_selected_style(&mut self) {
    self.model.restyle_selected(false, self.text_edit.is_some());
  }
}
