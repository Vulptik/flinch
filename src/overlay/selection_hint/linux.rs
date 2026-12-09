//! The too-small message published to the Linux overlay window, which draws it in Slint. It keeps
//! one screen size, as the Windows painter lays it out unscaled: laid out in frame pixels at the
//! zoom of the output it shows on, then divided by the window's display scale.

use flinch_settings::slint::SharedString;
use flinch_settings::ui::{HintPill, SelectionOverlay};

use super::*;

/// The Windows pill's text size and corner, in pixels at 100% scaling.
const FONT_SIZE: f32 = crate::overlay::constants::LABEL_SIZE;
const RADIUS: f32 = crate::overlay::constants::PANEL_RADIUS;

impl SelectionHint {
  /// Sizes the pill from its text, which the overlay window measures (`measure_width`).
  pub(crate) fn set_width(&mut self, width: i32) {
    self.width = Some(width);
  }

  /// The message text, for the window to measure.
  pub(crate) fn text(&self) -> &'static str {
    self.text
  }

  /// Frame pixels per logical pixel on the pointer's output, for the next time the message shows.
  pub(crate) fn set_zoom(&mut self, zoom: f32) {
    self.zoom = zoom;
  }

  /// Shows the message as it stands, or hides it. `scale` is the frame pixels per window pixel.
  pub(crate) fn publish(&self, window: &SelectionOverlay, scale: f32) {
    let frame = self
      .frame
      .filter(|_| !self.failed)
      .map(|frame| (frame.rect, frame.alpha));
    window.set_hint(pill(frame, self.text, scale, self.placed_zoom));
  }
}

/// A hint pill for the window: `frame` is its place in frame pixels and its opacity, `scale` the
/// frame pixels per window pixel, and `zoom` the frame pixels per logical pixel where it shows.
pub(crate) fn pill(frame: Option<(RECT, u8)>, text: &str, scale: f32, zoom: f32) -> HintPill {
  let Some((rect, alpha)) = frame else {
    return HintPill::default();
  };
  let logical = |value: i32| value as f32 / scale;
  // The pill's own metrics are logical pixels.
  let metric = |value: f32| value * zoom / scale;
  HintPill {
    visible: true,
    x: logical(rect.left),
    y: logical(rect.top),
    width: logical(rect.right - rect.left),
    height: logical(rect.bottom - rect.top),
    opacity: f32::from(alpha) / 255.0,
    text: SharedString::from(text),
    radius: metric(RADIUS),
    padding: metric(PADDING_X as f32),
    font_size: metric(FONT_SIZE),
  }
}

/// The screen width of a pill holding `text`, measured by the window at the pill's font size.
pub(crate) fn measure_width(window: &SelectionOverlay, text: &str, scale: f32) -> i32 {
  window.set_hint_measure(SharedString::from(text));
  window.set_hint_measure_size(FONT_SIZE / scale);
  pill_width_around(window.get_hint_measure_width() * scale)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_pill_is_laid_out_in_window_pixels() {
    let rect = RECT {
      left: 100,
      top: 40,
      right: 300,
      bottom: 78,
    };
    let shown = pill(Some((rect, 255)), "Too small", 2.0, 1.0);
    assert!(shown.visible);
    assert_eq!(
      (shown.x, shown.y, shown.width, shown.height),
      (50.0, 20.0, 100.0, 19.0)
    );
    assert_eq!((shown.padding, shown.font_size), (8.0, FONT_SIZE / 2.0));
    assert!(!pill(None, "Too small", 1.0, 1.0).visible);
  }

  #[test]
  fn on_a_lower_scale_output_the_text_grows_with_the_pill() {
    // A 100% output in a 200% desktop space: two frame pixels per screen pixel.
    let rect = RECT {
      left: 0,
      top: 0,
      right: 400,
      bottom: 76,
    };
    let shown = pill(Some((rect, 255)), "Too small", 2.0, 2.0);
    assert_eq!((shown.width, shown.height), (200.0, 38.0));
    assert_eq!((shown.padding, shown.font_size), (16.0, FONT_SIZE));
  }
}
