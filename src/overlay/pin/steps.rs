//! A pin's zoom and opacity steps and how long its zoom or opacity label shows, shared by the
//! Windows and Linux pin windows.

use std::time::Duration;

/// Zoom steps; `ORIGINAL` is 1:1, one capture pixel per screen pixel.
pub(crate) const ZOOMS: [f32; 12] = [
  0.25, 0.33, 0.5, 0.67, 0.75, 0.9, 1.0, 1.25, 1.5, 2.0, 3.0, 4.0,
];
pub(crate) const ORIGINAL: usize = 6;
/// Opacity steps in percent; Ctrl+wheel moves between them.
pub(crate) const OPACITIES: [u8; 9] = [20, 30, 40, 50, 60, 70, 80, 90, 100];
/// A zoomed pin's window stays within these, so 400% of a large screenshot cannot ask for
/// gigabytes of window bitmap.
const MAX_SIDE: u64 = 16_384;
const MAX_PIXELS: u64 = 64_000_000;

pub(crate) fn scaled_size(width: u32, height: u32, zoom: f32) -> (u32, u32) {
  let side = |value: u32| ((value as f32 * zoom).round() as u32).max(1);
  (side(width), side(height))
}

fn fits(width: u32, height: u32, zoom: f32, margin: i32) -> bool {
  let (w, h) = scaled_size(width, height, zoom);
  let (w, h) = (
    u64::from(w) + 2 * margin.max(0) as u64,
    u64::from(h) + 2 * margin.max(0) as u64,
  );
  w <= MAX_SIDE && h <= MAX_SIDE && w * h <= MAX_PIXELS
}

/// The zoom step after `notches` wheel notches (positive zooms in), never past what fits.
pub(crate) fn zoom_after(
  current: usize,
  notches: i32,
  width: u32,
  height: u32,
  margin: i32,
) -> usize {
  let target = (current as i32 + notches).clamp(0, ZOOMS.len() as i32 - 1) as usize;
  if target <= current {
    return target;
  }
  (current..=target)
    .rev()
    .find(|step| fits(width, height, ZOOMS[*step], margin))
    .unwrap_or(current)
}

/// The largest step at or below 1:1 that fits, for a pin first shown.
pub(crate) fn opening_zoom(width: u32, height: u32, margin: i32) -> usize {
  (0..=ORIGINAL)
    .rev()
    .find(|step| fits(width, height, ZOOMS[*step], margin))
    .unwrap_or(0)
}

pub(crate) fn opacity_after(current: usize, notches: i32) -> usize {
  (current as i32 + notches).clamp(0, OPACITIES.len() as i32 - 1) as usize
}

/// The zoom or opacity label: in quickly, a moment to read it, then out.
const LABEL_IN: Duration = Duration::from_millis(60);
const LABEL_HOLD: Duration = Duration::from_millis(650);
const LABEL_OUT: Duration = Duration::from_millis(250);

/// The label's opacity `elapsed` after it was shown, `None` once it has faded out.
pub(crate) fn label_alpha(elapsed: Duration) -> Option<f32> {
  if elapsed < LABEL_IN {
    return Some(elapsed.as_secs_f32() / LABEL_IN.as_secs_f32());
  }
  let shown = elapsed - LABEL_IN;
  if shown < LABEL_HOLD {
    return Some(1.0);
  }
  let out = shown - LABEL_HOLD;
  (out < LABEL_OUT).then(|| 1.0 - out.as_secs_f32() / LABEL_OUT.as_secs_f32())
}
