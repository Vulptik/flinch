//! The lens published to the Linux overlay window, which draws it in Slint from these lengths.
//! Everything is laid out here in physical pixels, as the Windows painter lays it out, then
//! divided by the window's display scale.

use flinch_settings::slint::{Color, ModelRc, SharedString, VecModel};
use flinch_settings::ui::SelectionOverlay;

use super::*;

/// The grid's dark lines, as the Windows lens blends them over the image.
const GRID_ALPHA: u8 = 34;
/// The swatch corner at 100% display scaling, as the Windows lens rounds it.
const SWATCH_RADIUS: f32 = 3.5;

impl Magnifier {
  /// Shows the current lens over `frame` (RGBA, `width` × `height`), or hides it. `scale` is the
  /// frame's physical pixels per window pixel.
  pub(crate) fn publish(
    &self,
    window: &SelectionOverlay,
    frame: &[u8],
    width: i32,
    height: i32,
    scale: f32,
  ) {
    let Some(lens) = self.lens() else {
      window.set_lens_visible(false);
      return;
    };
    let metrics = Metrics::new(lens.scale);
    let logical = |value: i32| value as f32 / scale;
    let lens_width = lens.rect.right - lens.rect.left;
    let lens_height = lens.rect.bottom - lens.rect.top;
    window.set_lens_x(logical(lens.rect.left));
    window.set_lens_y(logical(lens.rect.top));
    window.set_lens_width(logical(lens_width));
    window.set_lens_height(logical(lens_height));
    window.set_lens_opacity(f32::from(lens.alpha) / 255.0);
    window.set_lens_inset(logical(metrics.inset));
    window.set_lens_image(logical(metrics.image));
    window.set_lens_radius(metrics.radius / scale);
    window.set_lens_panel_radius((metrics.radius + metrics.inset as f32) / scale);
    let zoom = lens.zoom;
    match source_clip(lens.focus, width, height, zoom, metrics.image) {
      Some(clip) => {
        let clip_width = clip.source.right - clip.source.left;
        let clip_height = clip.source.bottom - clip.source.top;
        window.set_lens_clip_x(clip.source.left);
        window.set_lens_clip_y(clip.source.top);
        window.set_lens_clip_width(clip_width);
        window.set_lens_clip_height(clip_height);
        window.set_lens_source_x(logical(clip.image_x));
        window.set_lens_source_y(logical(clip.image_y));
        window.set_lens_source_width(logical(clip_width * zoom));
        window.set_lens_source_height(logical(clip_height * zoom));
      },
      None => {
        window.set_lens_source_width(0.0);
        window.set_lens_source_height(0.0);
      },
    }
    let center = center_cell(zoom, metrics.image);
    let grid: Vec<f32> = if metrics.grid(zoom) {
      // A line starting before the image still shows its part inside it, as on Windows.
      let first = center.rem_euclid(zoom);
      let first = if first - zoom + metrics.line > 0 {
        first - zoom
      } else {
        first
      };
      (first..metrics.image)
        .step_by(zoom.max(1) as usize)
        .map(logical)
        .collect()
    } else {
      Vec::new()
    };
    window.set_lens_grid(ModelRc::new(VecModel::from(grid)));
    window.set_lens_grid_color(Color::from_argb_u8(GRID_ALPHA, 0, 0, 0));
    let line = metrics.line;
    window.set_lens_cell_x(logical(center));
    window.set_lens_cell_y(logical(center));
    window.set_lens_zoom(logical(zoom));
    window.set_lens_line(logical(line));
    window.set_lens_tick(logical(metrics.tick));
    window.set_lens_tick_x(logical(center + (zoom - line) / 2));
    window.set_lens_tick_y(logical(center + (zoom - line) / 2));
    window.set_lens_swatch_visible(self.swatch);
    if self.swatch {
      let color = pixel(frame, width, lens.focus);
      window.set_lens_swatch(Color::from_rgb_u8(color[0], color[1], color[2]));
      window.set_lens_hex(SharedString::from(hex(color)));
      window.set_lens_swatch_size(logical(metrics.swatch_size));
      window.set_lens_swatch_radius(SWATCH_RADIUS * metrics.scale / scale);
      window.set_lens_swatch_gap(logical(metrics.swatch_gap));
      let image_bottom = metrics.inset + metrics.image;
      let middle = image_bottom + (lens_height - image_bottom) / 2;
      window.set_lens_row_y(logical(middle - metrics.swatch_row / 2));
      window.set_lens_row_height(logical(metrics.swatch_row));
    }
    window.set_lens_visible(true);
  }
}

/// The frame's color at `focus`; black outside it, which the lens never marks.
fn pixel(frame: &[u8], width: i32, focus: (i32, i32)) -> [u8; 3] {
  let index = (focus.1 as usize * width as usize + focus.0 as usize) * 4;
  match frame.get(index..index + 3) {
    Some([red, green, blue]) => [*red, *green, *blue],
    _ => [0, 0, 0],
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_swatch_reads_the_marked_rgba_pixel() {
    let frame = [
      1, 2, 3, 255, 4, 5, 6, 255, //
      7, 8, 9, 255, 10, 11, 12, 255,
    ];
    assert_eq!(pixel(&frame, 2, (1, 1)), [10, 11, 12]);
    assert_eq!(pixel(&frame, 2, (0, 1)), [7, 8, 9]);
    assert_eq!(pixel(&frame, 2, (5, 5)), [0, 0, 0]);
  }
}
