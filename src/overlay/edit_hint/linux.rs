//! The Alt-to-edit pill published to the Linux overlay window, drawn in Slint like the too-small
//! message (`selection_hint::linux`).

use flinch_settings::ui::SelectionOverlay;

use super::*;
use crate::overlay::selection_hint::linux::pill;

impl EditHint {
  /// Sizes the pill from its text, which the overlay window measures.
  pub(crate) fn set_width(&mut self, width: i32) {
    self.width = Some(width);
  }

  /// The pill's text, for the window to measure; empty when this overlay offers no editor.
  pub(crate) fn text(&self) -> &'static str {
    self.text
  }

  /// Frame pixels per logical pixel on the pointer's output, for the next placement.
  pub(crate) fn set_zoom(&mut self, zoom: f32) {
    self.zoom = zoom;
  }

  /// Shows the pill as it stands, or hides it. `scale` is the frame pixels per window pixel.
  pub(crate) fn publish(&self, window: &SelectionOverlay, scale: f32) {
    let frame = self
      .frame
      .filter(|_| !self.failed)
      .map(|frame| (frame.rect, frame.alpha));
    window.set_edit_hint(pill(frame, self.text, scale, self.placed_zoom));
  }
}
